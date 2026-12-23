use corral_rex::*;
use std::{
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use tokio::time::{sleep, timeout};

struct Server {
    dir: tempfile::TempDir,
    path: PathBuf,
    child: Option<Child>,
}
impl Server {
    fn command(&self) -> Command {
        let p = self.dir.path();
        let mut cmd = Command::new("rex");
        cmd.env_clear()
            .env("HOME", p.join("home"))
            .env("XDG_STATE_HOME", p.join("state"))
            .env("XDG_CONFIG_HOME", p.join("config"))
            .env("XDG_CACHE_HOME", p.join("cache"))
            .env("XDG_DATA_HOME", p.join("data"))
            .env("XDG_RUNTIME_DIR", p.join("xdg"))
            .env("REX_RUNTIME_DIR", p.join("rt"))
            .env("REX_AUTOSTART", "0")
            .env("SHELL", "/bin/sh")
            .env("PATH", "/usr/bin:/bin")
            .current_dir(p)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    }
    fn uri(&self) -> String {
        format!("unix://{}", self.path.display())
    }
    async fn start() -> Option<Self> {
        let dir = tempfile::Builder::new()
            .prefix("corral-test-")
            .tempdir_in("/tmp")
            .unwrap();
        for name in ["home", "state", "config", "cache", "data", "xdg", "rt"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        let path = dir.path().join("rt/server.sock");
        let mut s = Self {
            dir,
            path,
            child: None,
        };
        let child = s
            .command()
            .args(["server", "run", "--listen", &s.uri(), "--state-dir"])
            .arg(s.dir.path().join("state"))
            .arg("--restore=false")
            .spawn();
        match child {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("SKIP private Rex test: rex not installed");
                return None;
            }
            r => s.child = Some(r.unwrap()),
        }
        timeout(Duration::from_secs(10), async {
            while !s.path.exists() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        Some(s)
    }
    async fn client(&self) -> Client {
        Client::connect(Transport::unix(&self.path)).await.unwrap()
    }
    fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = self
                .command()
                .args(["-S", &self.uri(), "server", "stop"])
                .status();
            let start = Instant::now();
            while matches!(child.try_wait(), Ok(None)) && start.elapsed() < Duration::from_secs(3) {
                std::thread::sleep(Duration::from_millis(25));
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn shell(client: &Client) -> (String, String) {
    let layout = serde_json::json!({"block":{
        "flavor":"com.superlogical.terminal.shell",
        "options":{"shell":"none","command":["/bin/sh"]}
    }});
    let result = client.create_with_layout("test", layout).await.unwrap();
    let sid = result.session_id;
    let bid = result.initial_windows[0].block_ids[0].clone();
    client.attach(&sid).await.unwrap();
    (sid, bid)
}

async fn wait_model(c: &Client, pred: impl Fn(&Model) -> bool) {
    timeout(Duration::from_secs(6), async {
        let mut m = c.model();
        m.wait_for(|m| pred(m)).await.unwrap();
    })
    .await
    .expect("model timeout");
}

#[tokio::test]
async fn layout_and_status() {
    let Some(mut server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    assert!(a.list().await.unwrap().is_empty());
    let mut events = a.events();
    let (s, b) = shell(&a).await;
    let sid = s.as_str();
    let bid = b.as_str();
    assert_eq!(a.list().await.unwrap()[0].session_id, s);
    wait_model(&a, |m| m.find_block(bid).is_some()).await;
    assert!(events.try_recv().is_ok());
    a.write(sid,bid,"printf '\\033]2;demo\\007\\033]7501;state=blocked:kind=permission:app=demo\\033\\\\'; sleep 15\r").await.unwrap();
    wait_model(&a, |m| {
        m.find_block(bid).is_some_and(|(_, b)| {
            b.title == "demo" && b.programs.iter().any(|p| p.state == ProgramState::Blocked)
        })
    })
    .await;
    let other = server.client().await;
    assert_eq!(
        other.model().borrow().find_block(bid).unwrap().1.programs[0]
            .app
            .as_deref(),
        Some("demo")
    );
    other.attach(sid).await.unwrap();
    let owner = a
        .own_block(sid, bid, Ownership::Take)
        .await
        .unwrap()
        .unwrap();
    a.resize(sid, bid, 90, 32, Some((8, 16))).await.unwrap();
    assert_eq!(
        other
            .own_block(sid, bid, Ownership::Request)
            .await
            .unwrap()
            .unwrap(),
        owner
    );
    other.resize(sid, bid, 60, 20, None).await.unwrap();
    assert_eq!(other.size(sid, bid).await.unwrap().columns, 90);
    a.disown_block(sid, bid).await.unwrap();
    assert_eq!(a.size(sid, bid).await.unwrap().columns, 60);
    let split = a
        .new_split(sid, bid, Direction::Horizontal, Side::After, true)
        .await
        .unwrap();
    let right = &split.block_ids[0];
    a.focus_block(sid, bid).await.unwrap();
    a.set_block_label(sid, right, "right").await.unwrap();
    a.resize_pane(sid, bid, right, Direction::Horizontal, 0.7)
        .await
        .unwrap();
    a.zoom_block(sid, bid, true).await.unwrap();
    a.zoom_block(sid, bid, false).await.unwrap();
    wait_model(&other, |m| {
        m.find_block(right).is_some_and(|(s, b)| {
            b.label == "right"
                && s.windows[0].layers[0]
                    .layout
                    .as_ref()
                    .unwrap()
                    .split
                    .as_ref()
                    .unwrap()
                    .ratio
                    > 0.65
        })
    })
    .await;
    let w = a.new_window(sid, "second", false).await.unwrap();
    a.focus_window(sid, &w.window_id).await.unwrap();
    a.set_window_label(sid, &w.window_id, "renamed")
        .await
        .unwrap();
    a.set_label(sid, "updated").await.unwrap();
    wait_model(&other, |m| {
        m.sessions[0].label == "updated" && m.sessions[0].windows.last().unwrap().label == "renamed"
    })
    .await;
    a.close_window(sid, &w.window_id).await.unwrap();
    a.close_block(sid, right).await.unwrap();
    a.destroy(sid).await.unwrap();
    wait_model(&other, |m| m.sessions.is_empty()).await;
    server.stop();
    timeout(Duration::from_secs(4), async {
        a.connection()
            .wait_for(|s| matches!(s, Connection::Reconnecting { .. }))
            .await
            .unwrap();
    })
    .await
    .unwrap();
}

async fn next(t: &mut Terminal) -> TerminalEvent {
    timeout(Duration::from_secs(10), t.recv())
        .await
        .expect("data timeout")
        .expect("early EOF")
        .unwrap()
}
async fn picture(t: &mut Terminal) -> Snapshot {
    let TerminalEvent::Snapshot(s) = next(t).await else {
        panic!("missing snapshot")
    };
    assert!(matches!(next(t).await, TerminalEvent::Resize(_)));
    s
}
async fn until(t: &mut Terminal, needle: &str) -> Vec<u8> {
    let mut output = Vec::new();
    loop {
        if let TerminalEvent::Output(b) = next(t).await {
            output.extend(b);
            if memchr::memmem::find(&output, needle.as_bytes()).is_some() {
                return output;
            }
        }
    }
}

#[tokio::test]
async fn history_and_alternate() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let (s, b) = shell(&a).await;
    a.resize(&s, &b, 64, 12, None).await.unwrap();
    let mut live = a.terminal(&s, &b).await.unwrap();
    picture(&mut live).await;
    a.write(&s, &b, "stty -echo; printf 'READ%s\\n' Y\r")
        .await
        .unwrap();
    until(&mut live, "READY").await;
    a.write(
        &s,
        &b,
        "seq 1 1200; printf '\\033[1;38;2;40;50;60mCOLOR界é\\033[0m\\nPRIMARY\\n'\r",
    )
    .await
    .unwrap();
    until(&mut live, "PRIMARY").await;
    let other = server.client().await;
    let mut t = other.terminal(&s, &b).await.unwrap();
    let snap = picture(&mut t).await;
    assert!(snap.history_rows > 1000);
    assert!(other.format_vt(&s, &b).await.unwrap().contains("PRIMARY"));
    let vt = String::from_utf8_lossy(&snap.vt);
    assert!(vt.contains("COLOR界é") && vt.contains("38;2;40;50;60"));
    let mut parser = vt100::Parser::new(12.try_into().unwrap(), 64.try_into().unwrap(), 1500);
    parser.process(&snap.vt);
    assert!(parser.screen().contents().contains("PRIMARY"));
    parser.screen_mut().set_scrollback(1100);
    assert!(parser.screen().contents().contains("100"));
    a.write(
        &s,
        &b,
        "printf '\\033[?1049h\\033[?25l\\033[?2004h\\033[4;7HOTHER'\r",
    )
    .await
    .unwrap();
    until(&mut live, "OTHER").await;
    let third = server.client().await;
    let mut t3 = third.terminal(&s, &b).await.unwrap();
    let alt = picture(&mut t3).await;
    assert!(alt.alternate);
    let mut parser = vt100::Parser::new(12.try_into().unwrap(), 64.try_into().unwrap(), 1500);
    parser.process(&alt.vt);
    assert!(parser.screen().alternate_screen());
    assert!(parser.screen().hide_cursor());
    assert!(parser.screen().bracketed_paste());
    assert_eq!(parser.screen().cell(3, 6).unwrap().contents(), "O");
    a.write(&s, &b, "printf '\\033[?1049lRESTORED'\r")
        .await
        .unwrap();
    parser.process(&until(&mut t3, "RESTORED").await);
    assert!(parser.screen().contents().contains("PRIMARY"));
    assert!(!parser.screen().alternate_screen());
}

#[tokio::test]
async fn input_resume_output_exit() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let (s, b) = shell(&a).await;
    let mut t = a.terminal(&s, &b).await.unwrap();
    picture(&mut t).await;
    a.resize(&s, &b, 88, 25, None).await.unwrap();
    loop {
        if let TerminalEvent::Resize(size) = next(&mut t).await {
            assert_eq!(size.columns, 88);
            break;
        }
    }
    a.write(&s, &b, "stty -echo; printf 'READ%s\\n' Y\r")
        .await
        .unwrap();
    until(&mut t, "READY").await;
    a.write(&s, &b, "printf '").await.unwrap();
    a.key(
        &s,
        &b,
        &Key {
            key: "key_a".into(),
            text: "a".into(),
            unshifted_codepoint: 97,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    a.input(&s, &b, Input::Paste { text: "bc" }).await.unwrap();
    a.input(&s, &b, Input::Focus { action: Focus::In })
        .await
        .unwrap();
    a.input(
        &s,
        &b,
        Input::Mouse {
            action: MouseAction::Press,
            button: Some(Button::Left),
            x: 3,
            y: 4,
            mods: "",
        },
    )
    .await
    .unwrap();
    a.input(
        &s,
        &b,
        Input::Wheel {
            x: 3,
            y: 4,
            delta_x: 0,
            delta_y: -1,
        },
    )
    .await
    .unwrap();
    a.write(&s, &b, "d\\n'\r").await.unwrap();
    until(&mut t, "abcd").await;
    // Resumed reports the offset *before* the interruption. Do not
    // depend on the compressed initial snapshot being larger than 1 KiB.
    a.write(&s, &b, "seq 1 500; printf 'BOUNDARY\\n'\r")
        .await
        .unwrap();
    let before = until(&mut t, "BOUNDARY").await;
    assert!(before.len() > 1000);
    assert!(!t.interrupted());
    t.reconnect().await.unwrap();
    // The shell prompt can arrive in its own frame after "BOUNDARY". It
    // belongs to the old stream and must precede the reconnect boundary.
    loop {
        match next(&mut t).await {
            TerminalEvent::Output(_) => continue,
            TerminalEvent::Reconnecting => break,
            other => panic!("expected reconnect, got {other:?}"),
        }
    }
    assert!(t.interrupted());
    a.write(
        &s,
        &b,
        "printf 'ONLY-ONCE\\n'; seq 1 2000; printf 'END\\n'\r",
    )
    .await
    .unwrap();
    assert!(matches!(next(&mut t).await,TerminalEvent::Resumed{offset} if offset>1000));
    assert!(!t.interrupted());
    let out = until(&mut t, "END").await;
    let out = String::from_utf8(out).unwrap().replace('\r', "");
    let expected = (1..=2000).map(|i| format!("{i}\n")).collect::<String>();
    assert!(out.contains(&format!("ONLY-ONCE\n{expected}END")));
    assert_eq!(out.matches("ONLY-ONCE").count(), 1);
    a.write(
        &s,
        &b,
        "head -c 2097152 /dev/zero | tr '\\000' x; printf 'DONE\\n'\r",
    )
    .await
    .unwrap();
    let out = until(&mut t, "DONE").await;
    assert_eq!(out.iter().filter(|&&c| c == b'x').count(), 2097152);
    a.write(&s, &b, "exit 7\r").await.unwrap();
    loop {
        if let TerminalEvent::ChildExited(code) = next(&mut t).await {
            assert_eq!(code, 7);
            break;
        }
    }
}

#[tokio::test]
async fn kitty_image() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let (s, b) = shell(&a).await;
    a.resize(&s, &b, 80, 24, Some((9, 18))).await.unwrap();
    let mut live = a.terminal(&s, &b).await.unwrap();
    picture(&mut live).await;
    a.write(
        &s,
        &b,
        "printf '\\033_Ga=T,i=7,f=24,s=1,v=1,q=2;/wAA\\033\\\\'\r",
    )
    .await
    .unwrap();
    let bytes = until(&mut live, "/wAA\x1b\\").await;
    assert!(memchr::memmem::find(&bytes, b"\x1b_Ga=T").is_some());
    let other = server.client().await;
    let mut t = other.terminal(&s, &b).await.unwrap();
    let snap = picture(&mut t).await;
    assert!(snap.has_graphics);
    let vt = String::from_utf8_lossy(&snap.vt);
    assert!(
        vt.contains("\x1b_Ga=t,t=d,i=7") && vt.contains("\x1b_Ga=p,i=7"),
        "{vt:?}"
    );
}

// Terminate only the first control socket without a Close frame. The same
// proxy address accepts a second connection, so the client must use its token.
#[tokio::test]
async fn control_resume() {
    use tokio::{
        io::copy_bidirectional,
        net::{UnixListener, UnixStream},
        sync::oneshot,
    };
    let Some(server) = Server::start().await else {
        return;
    };
    let path = server.dir.path().join("proxy.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let (cut, mut trigger) = oneshot::channel();
    let upstream = server.path.clone();
    let proxy = tokio::spawn(async move {
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut dest = UnixStream::connect(&upstream).await.unwrap();
            tokio::select! {
                _=&mut trigger,if attempt==0=>(),
                _=copy_bidirectional(&mut socket,&mut dest)=>(),
            }
        }
    });
    let a = Client::connect(Transport::unix(&path)).await.unwrap();
    let (s, b) = shell(&a).await;
    let other = server.client().await;
    let mut state = a.connection();
    let Connection::Connected { client_id: id, .. } = state.borrow().clone() else {
        panic!()
    };
    cut.send(()).unwrap();
    timeout(Duration::from_secs(5),async{
        state.wait_for(|s|matches!(s,Connection::Reconnecting{..})).await.unwrap();
        assert!(matches!(a.write(&s,&b,"never replay").await,Err(Error::Disconnected)));
        other.set_label(&s,"during-loss").await.unwrap();
        state.wait_for(|s|matches!(s,Connection::Connected{client_id,resumed:true,generation:2,..} if *client_id==id)).await.unwrap();
    }).await.unwrap();
    wait_model(&a, |m| m.sessions.iter().any(|s| s.label == "during-loss")).await;
    assert_eq!(a.list().await.unwrap().len(), 1);
    drop(a);
    timeout(Duration::from_secs(3), proxy)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn pending_wrap() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let (s, b) = shell(&a).await;
    a.resize(&s, &b, 20, 10, None).await.unwrap();
    let mut live = a.terminal(&s, &b).await.unwrap();
    picture(&mut live).await;
    a.write(
        &s,
        &b,
        "stty -echo; printf '\\033[2J\\033[H1234567890123456789%s' Z; read v; printf Q\r",
    )
    .await
    .unwrap();
    until(&mut live, "89Z").await;
    let other = server.client().await;
    let mut t = other.terminal(&s, &b).await.unwrap();
    let snap = picture(&mut t).await;
    let mut parser = vt100::Parser::new(10.try_into().unwrap(), 20.try_into().unwrap(), 0);
    parser.process(&snap.vt);
    a.write(&s, &b, "\r").await.unwrap();
    parser.process(&until(&mut t, "Q").await);
    assert_eq!(parser.screen().cell(0, 19).unwrap().contents(), "Z");
    assert_eq!(parser.screen().cell(1, 0).unwrap().contents(), "Q");
}

#[tokio::test]
async fn attach_during_output() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let (s, b) = shell(&a).await;
    a.resize(&s, &b, 60, 10, None).await.unwrap();
    let mut live = a.terminal(&s, &b).await.unwrap();
    picture(&mut live).await;
    let other = server.client().await;
    a.write(&s, &b, "stty -echo; printf 'READ%s\\n' Y\r")
        .await
        .unwrap();
    until(&mut live, "READY").await;
    a.write(
        &s,
        &b,
        concat!(
            "i=1; while [ \"$i\" -le 500 ]; do printf 'row%04d!\\n' \"$i\"; ",
            "if [ $((i % 10)) = 0 ]; then sleep 0.01; fi; i=$((i+1)); done; printf 'FINISHED\\n'\r"
        ),
    )
    .await
    .unwrap();
    until(&mut live, "row0100!").await;
    let mut t = other.terminal(&s, &b).await.unwrap();
    let mut combined = picture(&mut t).await.vt;
    assert!(memchr::memmem::find(&combined, b"row0001!").is_some());
    let output = until(&mut t, "FINISHED").await;
    assert!(memchr::memmem::find(&output, b"row0500!").is_some());
    combined.extend_from_slice(&output);
    let rows: Vec<_> = memchr::memmem::find_iter(&combined, b"row")
        .map(|i| {
            std::str::from_utf8(&combined[i + 3..i + 7])
                .unwrap()
                .parse::<u32>()
                .unwrap()
        })
        .collect();
    assert_eq!(rows, (1..=500).collect::<Vec<_>>());
}

#[tokio::test]
async fn snapshot_keyboard_cursor_tabs_and_background_erase() {
    let Some(server) = Server::start().await else {
        return;
    };
    let c = server.client().await;
    let (s, b) = shell(&c).await;
    c.resize(&s, &b, 80, 12, None).await.unwrap();
    let mut live = c.terminal(&s, &b).await.unwrap();
    picture(&mut live).await;
    c.write(
        &s,
        &b,
        concat!(
            "stty -echo; seq 1 50; printf '",
            r"\033[2J\033[H\033[48;5;231mWHITE\033[0m\r\n",
            r"\033[48;5;123mINDEX\033[K\033[0m\r\n",
            r"\033[48;2;30;40;50mRGB\033[K\033[0m\r\n",
            r"\033[3g\033[6G\033H\033[7;9H\0337\033[4;1H",
            r"\033[?1003h\033[?1006h\033[?1004h\033[?2004h\033[?1h",
            r"\033[>1u\033[>13uREAD%s' Y; read x",
            "\r"
        ),
    )
    .await
    .unwrap();
    until(&mut live, "READY").await;
    let other = server.client().await;
    let mut stream = other.terminal(&s, &b).await.unwrap();
    let shot = picture(&mut stream).await;
    let vt = String::from_utf8_lossy(&shot.vt);
    for code in [
        "\x1b[>1u\x1b[>13u",
        "\x1b[7;9H",
        "\x1b7",
        "\x1b[3g\x1b[6G\x1bH",
        "\x1b[?1003h",
        "\x1b[?1006h",
        "\x1b[?1004h",
        "\x1b[?2004h",
        "\x1b[?1h",
    ] {
        assert!(vt.contains(code), "missing {code:?} in {vt:?}");
    }
    let mut parser = vt100::Parser::new(12.try_into().unwrap(), 80.try_into().unwrap(), 100);
    parser.process(&shot.vt);
    let bg = |row, col| parser.screen().cell(row, col).unwrap().bgcolor();
    assert_eq!(bg(0, 4), vt100::Color::Idx(231));
    assert_eq!(bg(0, 5), vt100::Color::Default);
    assert_eq!(bg(1, 79), vt100::Color::Idx(123));
    assert_eq!(bg(2, 79), vt100::Color::Rgb(30, 40, 50));
    assert_eq!(bg(3, 79), vt100::Color::Default);
    c.write(&s, &b, "\r").await.unwrap();
}

#[tokio::test]
async fn checked_close_refuses_concurrent_split_and_missing_block() {
    let Some(server) = Server::start().await else {
        return;
    };
    let c = server.client().await;
    let (s, b) = shell(&c).await;
    let view = c.view(&s).await.unwrap();
    let window = &view.windows[0].window_id;
    let shown = std::collections::HashSet::from([b.as_str()]);
    let other = server.client().await;
    let split = other
        .new_split(&s, &b, Direction::Vertical, Side::After, true)
        .await
        .unwrap();
    for target in [
        CloseTarget::Session,
        CloseTarget::Window(window),
        CloseTarget::Block(&split.block_ids[0]),
    ] {
        assert!(matches!(
            c.close_checked(&s, target, &shown).await,
            Err(Error::SelectionChanged)
        ));
        assert_eq!(other.view(&s).await.unwrap().blocks().count(), 2);
    }
    c.close_checked(&s, CloseTarget::Block(&b), &shown)
        .await
        .unwrap();
    assert!(matches!(
        c.close_checked(&s, CloseTarget::Block(&b), &shown).await,
        Err(Error::SelectionChanged)
    ));
    let expected = std::collections::HashSet::from([split.block_ids[0].as_str()]);
    c.close_checked(&s, CloseTarget::Session, &expected)
        .await
        .unwrap();
}

#[tokio::test]
async fn last_close_keeps_other_clients_sessions_even_after_detach() {
    let Some(server) = Server::start().await else {
        return;
    };
    let a = server.client().await;
    let b = server.client().await;
    for mode in ["present", "recent", "alone"] {
        let (sid, bid) = shell(&a).await;
        if mode != "alone" {
            b.attach(&sid).await.unwrap();
            if mode == "recent" {
                b.detach(&sid).await.unwrap();
            }
        }
        let result = a
            .close_last(
                &sid,
                CloseTarget::Block(&bid),
                &std::collections::HashSet::from([bid.as_str()]),
            )
            .await;
        if mode == "alone" {
            result.unwrap();
            assert!(a.list().await.unwrap().iter().all(|s| s.session_id != sid));
        } else {
            assert!(
                matches!(result, Err(Error::SessionShared)),
                "{mode}: {result:?}"
            );
            assert!(a.view(&sid).await.unwrap().windows.is_empty());
        }
    }
}
