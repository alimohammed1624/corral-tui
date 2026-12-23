//! No inherited environment or external core endpoints. Each test owns its
//! runtime, state, config, home, server and holder processes.
use corral_herdr::*;
use serde_json::json;
use std::{
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
    time::Duration,
};
use tempfile::TempDir;
use tokio::time::{sleep, timeout};

fn find_core() -> Option<&'static Path> {
    static CORE: OnceLock<Option<PathBuf>> = OnceLock::new();
    CORE.get_or_init(|| {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join("herdr-core"))
            .find(|path| path.is_absolute() && path.is_file())
    })
    .as_deref()
}
fn hc() -> &'static Path {
    find_core().expect("checked by Private::new")
}
struct Private {
    root: TempDir,
    env: Vec<OsString>,
}

impl Private {
    fn new() -> Option<Self> {
        if find_core().is_none() {
            eprintln!("SKIP private core integration test, herdr-core not on PATH");
            return None;
        }
        let root = tempfile::Builder::new()
            .prefix("corral-")
            .tempdir_in("/tmp")
            .unwrap();
        let mut env = vec![
            "PATH=/usr/bin:/bin".into(),
            "SHELL=/bin/sh".into(),
            "TERM=xterm-256color".into(),
            "HC_SESSION=private".into(),
        ];
        for (key, name) in [
            ("HOME", "home"),
            ("XDG_RUNTIME_DIR", "run"),
            ("XDG_STATE_HOME", "state"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            let path = root.path().join(name);
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
            env.push(format!("{key}={}", path.display()).into());
        }
        let core = Self { root, env };
        core.server("start");
        Some(core)
    }
    fn endpoint(&self) -> Endpoint {
        Endpoint::Unix(self.root.path().join("run/herdr-core/private.sock"))
    }
    fn command(&self) -> Command {
        let mut cmd = Command::new("/usr/bin/env");
        cmd.env_clear()
            .current_dir(self.root.path())
            .arg("-i")
            .args(&self.env)
            .arg(hc());
        cmd
    }
    fn server(&self, action: &str) {
        let out = self.command().args(["server", action]).output().unwrap();
        assert!(out.status.success(), "{action}: {out:?}");
    }
    fn pipe(&self) -> Endpoint {
        let mut args = vec!["-i".into()];
        args.extend(self.env.clone());
        args.extend([hc().into(), "connect".into()]);
        Endpoint::Spawn {
            program: "/usr/bin/env".into(),
            args,
        }
    }
}
impl Drop for Private {
    fn drop(&mut self) {
        match self.command().args(["server", "stop"]).output() {
            Ok(out) if out.status.success() => (),
            other if std::thread::panicking() => eprintln!("private server cleanup: {other:?}"),
            other => panic!("private server cleanup: {other:?}"),
        }
    }
}
fn program(script: &str) -> Run {
    Run {
        argv: vec!["/bin/sh".into(), "-c".into(), script.into()],
        size: Some(Size { cols: 80, rows: 24 }),
        ..Default::default()
    }
}
async fn until(a: &mut Attachment, needle: &str) -> Vec<u8> {
    let mut bytes = vec![];
    loop {
        match a.recv().await.unwrap() {
            Output::Data(chunk) => {
                let pos = bytes.len().saturating_sub(needle.len());
                bytes.extend(chunk);
                if bytes[pos..]
                    .windows(needle.len())
                    .any(|w| w == needle.as_bytes())
                {
                    return bytes;
                }
            }
            Output::Closed(exit) => panic!("closed before {needle}: {exit:?}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn streams() {
    let Some(core) = Private::new() else { return };
    let exercise = async {
        let c = core.endpoint().connect().await.unwrap();
        eprintln!("{} {:?}", c.hello().version, c.hello().features);
        let other = core.pipe().connect().await.unwrap();
        assert!(other.list(false).await.unwrap().terminals.is_empty());
        assert!(other.machines().await.unwrap().is_empty());
        let (snapshot, mut events) = c.subscribe().await.unwrap();
        assert!(snapshot.terminals.is_empty());
        let script = "stty -echo; echo REPAINT; read line; echo input=$line; read line; stty size; read line; exit 7";
        let t = c.run(&program(script)).await.unwrap().address;
        loop {
            if let Event::Change(e) = events.recv().await.unwrap()
                && e.kind == "created"
            {
                assert_eq!(e.terminal.as_deref(), Some(t.as_str()));
                break;
            }
        }
        sleep(Duration::from_millis(150)).await;
        let mut a = c.attach(&Attach::new(&t, 80, 24)).await.unwrap();
        until(&mut a, "REPAINT").await;
        let mut b = other
            .attach(&Attach {
                resumed: true,
                ..Attach::new(&t, 60, 18)
            })
            .await
            .unwrap();
        until(&mut b, "REPAINT").await;
        assert_eq!(other.list(false).await.unwrap().terminals[0].cols, 80);
        if b.size_control() {
            b.prefer_size(Size { cols: 76, rows: 22 }).await.unwrap();
            assert_eq!(other.list(false).await.unwrap().terminals[0].cols, 80);
        }
        b.focus(true).await.unwrap();
        a.input(b"hello\r").await.unwrap();
        until(&mut b, "input=hello").await;
        until(&mut a, "input=hello").await;
        a.resize(92, 31).await.unwrap();
        loop {
            if let Event::Change(e) = events.recv().await.unwrap()
                && e.kind == "size"
                && e.data["cols"] == 92
            {
                assert_eq!(e.data["rows"], 31);
                break;
            }
        }
        a.automatic_input(b"check\r").await.unwrap();
        until(&mut a, "31 92").await;
        b.detach().await.unwrap();
        let mut observer = other
            .attach(&Attach {
                observe: true,
                ..Attach::new(&t, 60, 18)
            })
            .await
            .unwrap();
        if observer.resize_notifications() {
            assert!(matches!(
                observer.recv().await.unwrap(),
                Output::Resize(Size { cols: 92, rows: 31 })
            ));
        }
        assert!(observer.input(b"no").await.is_err());
        assert!(observer.resize(1, 1).await.is_err());
        observer.detach().await.unwrap();
        a.input(b"exit\r").await.unwrap();
        loop {
            if let Output::Closed(exit) = a.recv().await.unwrap() {
                assert_eq!(exit.unwrap().exit_code, Some(7));
                break;
            }
        }
        loop {
            if let Event::Change(e) = events.recv().await.unwrap()
                && e.kind == "finished"
            {
                assert_eq!(e.data["exit_code"], 7);
                break;
            }
        }
        events.detach().await.unwrap();
    };
    timeout(Duration::from_secs(20), exercise).await.unwrap();
}

#[tokio::test]
async fn document_cas() {
    let Some(core) = Private::new() else { return };
    let c = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let s = c
        .edit()
        .await
        .unwrap()
        .create_space("work", "/tmp")
        .await
        .unwrap();
    let first = c
        .edit()
        .await
        .unwrap()
        .create_tab(&s, "old", program("cat"))
        .await
        .unwrap();
    let mut doc = c.doc_get(LAYOUT).await.unwrap();
    doc.value["future"] = json!([false,12,{"more":true}]);
    let space = &mut doc.value["spaces"][0];
    space["accent"] = json!("#ffffff");
    let tab = &mut space["tabs"][0];
    tab["floating"] = json!([{"rect":[1,2,3,4]}]);
    tab["root"]["future"] = json!({"options":[]});
    let pane = &mut tab["root"]["children"][0];
    pane["content"]["settings"] = json!({"style":"bold"});
    pane["size"] = json!({"weight":2.5,"extra":true});
    pane["unknown"] = json!(["xyz"]);
    let mut expected = doc.value.clone();
    let version = c.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    let stale = c.edit().await.unwrap();
    assert_eq!(stale.base().version, version);
    b.edit()
        .await
        .unwrap()
        .rename(Target::Space(&s), "renamed")
        .await
        .unwrap();
    assert!(
        c.doc_set(LAYOUT, &doc.value, version)
            .await
            .unwrap_err()
            .is_conflict()
    );
    assert_eq!(
        stale
            .rename(Target::Tab(&first.tab), "updated")
            .await
            .unwrap(),
        version + 2
    );
    expected["spaces"][0]["name"] = "renamed".into();
    expected["spaces"][0]["tabs"][0]["name"] = "updated".into();
    assert_eq!(c.doc_get(LAYOUT).await.unwrap().value, expected);
    let stale = c.edit().await.unwrap();
    b.edit()
        .await
        .unwrap()
        .rename(Target::Pane(&first.pane), "caption")
        .await
        .unwrap();
    let second = stale
        .split(&first.pane, Axis::Column, program("cat"))
        .await
        .unwrap();
    let old = &mut expected["spaces"][0]["tabs"][0]["root"]["children"][0];
    old["title"] = "caption".into();
    let after = c.doc_get(LAYOUT).await.unwrap();
    let container = &after.value["spaces"][0]["tabs"][0]["root"]["children"][0];
    assert_eq!(container["type"], "column");
    let mut inner = old.clone();
    assert_eq!(
        container["size"],
        inner.as_object_mut().unwrap().remove("size").unwrap()
    );
    assert_eq!(container["children"][0], inner);
    assert_eq!(
        container["children"][1]["content"]["terminal"],
        second.terminal
    );
    assert_eq!(c.list(false).await.unwrap().terminals.len(), 2);
    let stale = c.edit().await.unwrap();
    b.edit().await.unwrap().close(&second.pane).await.unwrap();
    let failure = stale
        .split(&second.pane, Axis::Row, program("cat"))
        .await
        .unwrap_err();
    assert!(matches!(failure, Error::Layout(_)));
    assert_eq!(c.list(false).await.unwrap().terminals.len(), 1);
    let after = c.doc_get(LAYOUT).await.unwrap();
    assert_eq!(
        after.value["spaces"][0]["tabs"][0]["root"]["children"][0],
        *old
    );
    c.edit().await.unwrap().close(&first.pane).await.unwrap();
    assert!(
        c.list(true)
            .await
            .unwrap()
            .terminals
            .iter()
            .all(|t| t.state == "finished")
    );
}

#[tokio::test]
async fn live_reconnect() {
    let Some(core) = Private::new() else { return };
    let exercise = async {
        let ep = core.endpoint();
        let mut live = ep.watch();
        live.wait_for(|m| m.connection == ConnectionState::Connected)
            .await
            .unwrap();
        let c = ep.connect().await.unwrap();
        let s = c
            .edit()
            .await
            .unwrap()
            .create_space("session", "")
            .await
            .unwrap();
        let a = c
            .edit()
            .await
            .unwrap()
            .create_tab(&s, "term", program("cat"))
            .await
            .unwrap();
        let script =
            r#"stty -echo; while read line; do printf '\033]7501;state=%s\033\\' "$line"; done"#;
        let t = c.run(&program(script)).await.unwrap().address;
        live.wait_for(|m| {
            m.version == a.version
                && m.unplaced == [t.as_str()]
                && m.terminals.contains_key(&a.terminal)
        })
        .await
        .unwrap();
        c.labels(&t, &Labels::from([("herdr.seen".into(), "0".into())]))
            .await
            .unwrap();
        let handle = c.attach(&Attach::new(&t, 73, 19)).await.unwrap();
        handle.input(b"working\r").await.unwrap();
        live.wait_for(|m| {
            m.terminals
                .get(&t)
                .is_some_and(|r| r.agent() == Some(AgentState::Working) && r.cols == 73)
        })
        .await
        .unwrap();
        handle.input(b"done\r").await.unwrap();
        live.wait_for(|m| {
            m.terminals
                .get(&t)
                .is_some_and(|r| r.agent() == Some(AgentState::Done) && r.state == "live")
        })
        .await
        .unwrap();
        c.labels(&t, &Labels::from([("herdr.seen".into(), "1".into())]))
            .await
            .unwrap();
        live.wait_for(|m| {
            m.terminals
                .get(&t)
                .is_some_and(|r| r.agent() == Some(AgentState::Idle))
        })
        .await
        .unwrap();
        core.server("restart");
        live.wait_for(|m| {
            m.epoch > 1 && m.connection == ConnectionState::Connected && m.version == a.version
        })
        .await
        .unwrap();
        let b = ep.connect().await.unwrap();
        b.edit()
            .await
            .unwrap()
            .rename(Target::Tab(&a.tab), "restored")
            .await
            .unwrap();
        live.wait_for(|m| {
            m.layout
                .spaces
                .first()
                .and_then(|s| s.tabs.first())
                .is_some_and(|tab| tab.name == "restored")
        })
        .await
        .unwrap();
        b.kill(&a.terminal).await.unwrap();
        live.wait_for(|m| {
            m.terminals
                .get(&a.terminal)
                .is_some_and(|r| r.state == "finished")
        })
        .await
        .unwrap();
        b.kill(&t).await.unwrap();
    };
    timeout(Duration::from_secs(25), exercise).await.unwrap();
}

#[tokio::test]
async fn heavy_output() {
    let Some(core) = Private::new() else { return };
    timeout(Duration::from_secs(30), async {
        let c = core.endpoint().connect().await.unwrap();
        let t = c
            .run(&program(
                "read line; head -c 2097152 /dev/zero | tr '\\000' x; echo END; read line",
            ))
            .await
            .unwrap();
        let stalled = c.attach(&Attach::new(&t.address, 80, 24)).await.unwrap();
        let mut fast = c.attach(&Attach::new(&t.address, 80, 24)).await.unwrap();
        fast.input(b"start\r").await.unwrap();
        let bytes = until(&mut fast, "END").await;
        assert!(bytes.iter().filter(|&&b| b == b'x').count() >= 2097152);
        assert_eq!(c.list(false).await.unwrap().terminals.len(), 1);
        stalled.detach().await.unwrap();
        fast.detach().await.unwrap();
        c.kill(&t.address).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn missed_recovers_terminal_and_layout() {
    let Some(core) = Private::new() else { return };
    timeout(Duration::from_secs(20), async {
        let c = core.endpoint().connect().await.unwrap();
        let (mut model, mut events) = c.model().await.unwrap();
        let t = c.run(&program("cat")).await.unwrap().address;
        // Stall subscription credit until the core discards its 4 MiB
        // backlog. Put the doc event in the discarded part of the queue.
        for i in 0..40 {
            if i == 8 {
                c.edit()
                    .await
                    .unwrap()
                    .create_space("during gap", "")
                    .await
                    .unwrap();
            }
            let labels = Labels::from([("load".into(), format!("{i}{}", "a".repeat(128 * 1024)))]);
            c.labels(&t, &labels).await.unwrap();
        }
        let mut missed = false;
        loop {
            let event = events.recv().await.unwrap();
            missed |= matches!(event, Event::Missed(_));
            model.apply_event(&c, event).await.unwrap();
            if missed && model.terminals[&t].labels["load"].starts_with("39a") {
                break;
            }
        }
        assert_eq!(model.layout.spaces[0].name, "during gap");
        let stale = Change {
            seq: model.seq,
            kind: "removed".into(),
            terminal: Some(t.clone()),
            data: json!({}),
            machine: None,
        };
        assert!(!model.apply_event(&c, Event::Change(stale)).await.unwrap());
        assert_eq!(model.unplaced, [t.as_str()]);
        c.kill(&t).await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn group_close_and_dividers_preserve_concurrent_edits() {
    let Some(core) = Private::new() else { return };
    let c = core.endpoint().connect().await.unwrap();
    let s = c
        .edit()
        .await
        .unwrap()
        .create_space("work", "")
        .await
        .unwrap();
    let first = c
        .edit()
        .await
        .unwrap()
        .create_tab(&s, "one", program("cat"))
        .await
        .unwrap();
    let second = c
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let mut doc = c.doc_get(LAYOUT).await.unwrap();
    let tab = &mut doc.value["spaces"][0]["tabs"][0];
    let split = &mut tab["root"];
    let id = split["id"].as_str().unwrap().to_owned();
    split["children"][0]["size"] = json!({"weight":1.0,"future":42});
    split["children"][1]["size"] = json!({"weight":1.0});
    let shared = split["children"][1]["content"].clone();
    doc.value["spaces"][0]["tabs"]
        .as_array_mut()
        .unwrap()
        .push(json!({
            "id":"shared","root":{"id":"shared","type":"block","content":shared}
        }));
    c.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    let stale = c.edit().await.unwrap();
    c.edit()
        .await
        .unwrap()
        .resize(&id, &[first.pane], &[second.pane], 700)
        .await
        .unwrap();
    let after = c.doc_get(LAYOUT).await.unwrap();
    let size = &after.value["spaces"][0]["tabs"][0]["root"]["children"][0]["size"];
    assert_eq!(size, &json!({"future":42,"weight":1.4}));
    let mut modified = after.clone();
    modified.value["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap()
        .push(json!({"type":"block","id":"desktop","content":{"mod":"editor"}}));
    c.doc_set(LAYOUT, &modified.value, after.version)
        .await
        .unwrap();
    assert!(stale.close_group(Target::Tab(&first.tab)).await.is_err());
    assert_eq!(c.list(false).await.unwrap().terminals.len(), 2);
    let stale = c.edit().await.unwrap();
    c.edit()
        .await
        .unwrap()
        .rename(Target::Space(&s), "updated")
        .await
        .unwrap();
    // Renames and edits in a different space must survive the retry.
    let other = core.endpoint().connect().await.unwrap();
    other
        .edit()
        .await
        .unwrap()
        .rename(Target::Tab(&first.tab), "new name")
        .await
        .unwrap();
    let extra = other
        .edit()
        .await
        .unwrap()
        .create_space("unrelated", "")
        .await
        .unwrap();
    other
        .edit()
        .await
        .unwrap()
        .verify(stale.base(), Target::Tab(&first.tab))
        .unwrap();
    stale.close_group(Target::Tab(&first.tab)).await.unwrap();
    let after = c.doc_get(LAYOUT).await.unwrap();
    assert_eq!(after.value["spaces"][1]["id"], extra);
    other
        .edit()
        .await
        .unwrap()
        .close_group(Target::Space(&extra))
        .await
        .unwrap();
    assert_eq!(after.value["spaces"][0]["name"], "updated");
    assert_eq!(after.value["spaces"][0]["tabs"][0]["id"], "shared");
    let live = c.list(false).await.unwrap().terminals;
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].address, second.terminal);
    c.edit()
        .await
        .unwrap()
        .close_group(Target::Space(&s))
        .await
        .unwrap();
    assert_eq!(c.doc_get(LAYOUT).await.unwrap().value["spaces"], json!([]));
    assert!(c.list(false).await.unwrap().terminals.is_empty());
}

#[tokio::test]
async fn split_cycles_depth_limit_and_stale_close() {
    let Some(core) = Private::new() else { return };
    let client = core.endpoint().connect().await.unwrap();
    let other = core.endpoint().connect().await.unwrap();
    let first = client
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("project", program("cat"))
        .await
        .unwrap();
    for i in 0..52 {
        let axis = if i % 2 == 0 { Axis::Column } else { Axis::Row };
        let next = client
            .edit()
            .await
            .unwrap()
            .split(&first.pane, axis, program("cat"))
            .await
            .unwrap();
        client
            .edit()
            .await
            .unwrap()
            .close(&next.pane)
            .await
            .unwrap();
        let doc = client.doc_get(LAYOUT).await.unwrap();
        assert_eq!(
            doc.value["spaces"][0]["tabs"][0]["root"]["children"][0]["id"],
            first.pane
        );
    }
    let stale = client.edit().await.unwrap();
    let mut doc = other.doc_get(LAYOUT).await.unwrap();
    let root = &mut doc.value["spaces"][0]["tabs"][0]["root"];
    let mut block = root["children"][0].take();
    block["content"]["terminal"] = "t99999".into();
    for i in 0..48 {
        block = json!({"id":format!("desktop{i}"),"type":"row","children":[block]});
    }
    *root = block;
    other
        .doc_set(LAYOUT, &doc.value, doc.version)
        .await
        .unwrap();
    assert!(stale.close(&first.pane).await.is_err());
    let live = client.list(false).await.unwrap();
    assert_eq!(live.terminals[0].address, first.terminal);
    let count = client.list(true).await.unwrap().terminals.len();
    assert!(
        client
            .edit()
            .await
            .unwrap()
            .split(&first.pane, Axis::Column, program("cat"))
            .await
            .is_err()
    );
    assert_eq!(client.list(true).await.unwrap().terminals.len(), count);
    client.kill(&first.terminal).await.unwrap();
}

#[tokio::test]
async fn verified_selection_and_mixed_divider() {
    let Some(core) = Private::new() else { return };
    let client = core.endpoint().connect().await.unwrap();
    let first = client
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("proj", program("cat"))
        .await
        .unwrap();
    let second = client
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let mut doc = client.doc_get(LAYOUT).await.unwrap();
    let children = &mut doc.value["spaces"][0]["tabs"][0]["root"]["children"];
    children[0]["size"] = json!({"px":400,"future":true});
    children[1]["size"] = json!({"weight":2});
    client
        .doc_set(LAYOUT, &doc.value, doc.version)
        .await
        .unwrap();
    let shown = client.doc_get(LAYOUT).await.unwrap();
    let target = Target::Tab(&first.tab);
    client
        .edit()
        .await
        .unwrap()
        .resize_pixels(&first.tab, &[first.pane], &[second.pane], 600, 1000.)
        .await
        .unwrap();
    client
        .edit()
        .await
        .unwrap()
        .rename(target, "renamed")
        .await
        .unwrap();
    client
        .edit()
        .await
        .unwrap()
        .create_space("other", "")
        .await
        .unwrap();
    let editor = client.edit().await.unwrap();
    let children = &editor.base().value["spaces"][0]["tabs"][0]["root"]["children"];
    assert_eq!(children[0]["size"], json!({"px":600.0,"future":true}));
    assert_eq!(children[1]["size"]["weight"], 2);
    editor.verify(&shown, target).unwrap();
    let mut doc = editor.base().clone();
    doc.value["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"desktop","type":"block","content":{"mod":"editor"}}));
    client
        .doc_set(LAYOUT, &doc.value, doc.version)
        .await
        .unwrap();
    assert!(client.edit().await.unwrap().verify(&shown, target).is_err());
    assert!(editor.close_group(target).await.is_err());
    assert_eq!(client.list(false).await.unwrap().terminals.len(), 2);
    client
        .edit()
        .await
        .unwrap()
        .close_group(target)
        .await
        .unwrap();
}

#[tokio::test]
async fn rebound_block_is_never_a_retry_target() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("work", program("cat"))
        .await
        .unwrap();
    let second = a
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let third = b.run(&program("cat")).await.unwrap();
    let shown = a.doc_get(LAYOUT).await.unwrap();
    let rename = a.edit().await.unwrap();
    let split = a.edit().await.unwrap();
    let divider = a.edit().await.unwrap();
    let close = a.edit().await.unwrap();
    let tab = a.edit().await.unwrap();
    let space = a.edit().await.unwrap();
    let mut changed = shown.value.clone();
    changed["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]["terminal"] =
        third.address.into();
    b.doc_set(LAYOUT, &changed, shown.version).await.unwrap();
    let target = Target::Pane(&first.pane);
    assert!(a.edit().await.unwrap().verify(&shown, target).is_err());
    let (r, s, d, c, t, g) = tokio::join!(
        rename.rename(target, "wrong"),
        split.split(&first.pane, Axis::Row, program("cat")),
        divider.resize(
            &first.tab,
            std::slice::from_ref(&first.pane),
            std::slice::from_ref(&second.pane),
            400
        ),
        close.close(&first.pane),
        tab.rename(Target::Tab(&first.tab), "wrong"),
        space.close_group(Target::Space(&first.space))
    );
    assert!(r.is_err() && s.is_err() && d.is_err() && c.is_err() && t.is_err() && g.is_err());
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, changed);
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 3);
}

#[tokio::test]
async fn concurrent_editors_preserve_opaque_content_and_focus_history() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let c = core.endpoint().connect().await.unwrap();
    let d = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("work", program("cat"))
        .await
        .unwrap();
    let second = a
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let future = json!({"id":"opaque","type":"block","content":{"future_browser":{"tabs":[1,2,3],"title":"x"}},"size":{"weight":42},"annotations":{"a":1}});
    let mut doc = a.doc_get(LAYOUT).await.unwrap();
    let tab = &mut doc.value["spaces"][0]["tabs"][0];
    tab["root"]["children"]
        .as_array_mut()
        .unwrap()
        .insert(1, future.clone());
    tab["focused"] = json!(second.pane);
    tab["before"] = json!(["opaque", first.pane, "gone"]);
    tab["zoomed"] = json!(second.pane);
    doc.value["spaces"][0]["active"] = json!(first.tab);
    doc.value["active"] = json!(first.space);
    a.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    for i in 0..8 {
        let ea = a.edit().await.unwrap();
        let eb = b.edit().await.unwrap();
        let ec = c.edit().await.unwrap();
        let ed = d.edit().await.unwrap();
        let labels = [format!("A{i}"), format!("B{i}"), format!("C{i}")];
        let (r1, r2, r3, r4) = tokio::join!(
            ea.rename(Target::Space(&first.space), &labels[0]),
            eb.rename(Target::Tab(&first.tab), &labels[1]),
            ec.rename(Target::Pane(&first.pane), &labels[2]),
            ed.resize(
                &first.tab,
                std::slice::from_ref(&first.pane),
                std::slice::from_ref(&second.pane),
                530 + i
            )
        );
        r1.unwrap();
        r2.unwrap();
        r3.unwrap();
        r4.unwrap();
        let doc = a.doc_get(LAYOUT).await.unwrap();
        let sp = &doc.value["spaces"][0];
        assert_eq!(sp["name"], labels[0]);
        assert_eq!(sp["tabs"][0]["name"], labels[1]);
        assert_eq!(sp["tabs"][0]["root"]["children"][0]["title"], labels[2]);
        assert_eq!(sp["tabs"][0]["root"]["children"][1], future);
    }
    let tab = Target::Tab(&first.tab);
    let err = a
        .edit()
        .await
        .unwrap()
        .close_group(tab)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("future_browser") && err.contains("opaque"),
        "{err}"
    );
    assert!(
        b.edit()
            .await
            .unwrap()
            .rename(Target::Pane("opaque"), "bad")
            .await
            .is_err()
    );
    let split = a
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Column, program("cat"))
        .await
        .unwrap();
    b.edit().await.unwrap().close(&split.pane).await.unwrap();
    c.edit().await.unwrap().close(&second.pane).await.unwrap();
    let doc = a.doc_get(LAYOUT).await.unwrap();
    let tab = &doc.value["spaces"][0]["tabs"][0];
    assert_eq!(tab["root"]["children"][1], future);
    assert_eq!(tab["focused"], first.pane);
    assert_eq!(tab["before"], json!(["opaque"]));
    assert!(tab["zoomed"].is_null());
    let extra = d
        .edit()
        .await
        .unwrap()
        .create_tab(&first.space, "more", program("cat"))
        .await
        .unwrap();
    d.edit()
        .await
        .unwrap()
        .close_group(Target::Tab(&extra.tab))
        .await
        .unwrap();
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 1);
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, doc.value);
}

#[tokio::test]
async fn stack_wrap_unwrap_and_active_successors() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let spaces = json!({"active":"b","spaces":[
        {"id":"a","tabs":[]},
        {"id":"b","active":"two","tabs":[
            {"id":"one","root":{"id":"one","type":"row","children":[]}},
            {"id":"two","focused":"y","zoomed":"x","before":["x"],"root":{"id":"two","type":"stack","active":"y","children":[
                {"id":"x","type":"block","content":{"terminal":"t199"}},
                {"id":"y","type":"block","content":{"terminal":"t200"}}
            ]}},
            {"id":"three","root":{"id":"three","type":"row","children":[]}}]},
        {"id":"c","tabs":[]}
    ]});
    a.doc_set(LAYOUT, &spaces, 0).await.unwrap();
    let created = a
        .edit()
        .await
        .unwrap()
        .split("y", Axis::Column, program("cat"))
        .await
        .unwrap();
    let doc = a.doc_get(LAYOUT).await.unwrap();
    let root = &doc.value["spaces"][1]["tabs"][1]["root"];
    assert_eq!(root["active"], root["children"][1]["id"]);
    a.edit().await.unwrap().close(&created.pane).await.unwrap();
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, spaces);
    a.edit().await.unwrap().close("y").await.unwrap();
    let doc = a.doc_get(LAYOUT).await.unwrap();
    let tab = &doc.value["spaces"][1]["tabs"][1];
    assert_eq!(tab["root"]["active"], "x");
    assert_eq!(tab["focused"], "x");
    assert!(tab["zoomed"].is_null());
    a.edit()
        .await
        .unwrap()
        .close_group(Target::Tab("two"))
        .await
        .unwrap();
    assert_eq!(
        a.doc_get(LAYOUT).await.unwrap().value["spaces"][1]["active"],
        "three"
    );
    a.edit()
        .await
        .unwrap()
        .close_group(Target::Space("b"))
        .await
        .unwrap();
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value["active"], "c");
    for id in ["c", "a"] {
        a.edit()
            .await
            .unwrap()
            .close_group(Target::Space(id))
            .await
            .unwrap();
    }
    assert!(a.doc_get(LAYOUT).await.unwrap().value["active"].is_null());
}

#[tokio::test]
async fn additive_split_follows_the_same_child_through_desktop_edits() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("work", program("cat"))
        .await
        .unwrap();
    let mut add = a.edit().await.unwrap();
    add.expect_terminal(&first.terminal, first.incarnation);
    let strict = a.edit().await.unwrap();
    let other = b
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Column, program("cat"))
        .await
        .unwrap();
    let mut doc = b.doc_get(LAYOUT).await.unwrap();
    let space = &mut doc.value["spaces"][0];
    space["name"] = "renamed".into();
    let children = &mut space["tabs"][0]["root"]["children"][0]["children"];
    children[0]["extra"] = json!({"desktop":"keep"});
    children[1]["size"] = json!({"weight":2});
    b.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    assert!(
        strict
            .rename(Target::Pane(&first.pane), "wrong")
            .await
            .is_err()
    );
    let created = add
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let doc = b.doc_get(LAYOUT).await.unwrap();
    let children = &doc.value["spaces"][0]["tabs"][0]["root"]["children"][0]["children"];
    assert_eq!(children[0]["children"][0]["extra"]["desktop"], "keep");
    assert_eq!(
        children[0]["children"][1]["content"]["terminal"],
        created.terminal
    );
    assert_eq!(children[1]["content"]["terminal"], other.terminal);
    assert_eq!(children[1]["size"]["weight"], 2);
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 3);
}

#[tokio::test]
async fn racing_splits_and_closes_keep_the_survivor_and_refuse_a_moved_pane() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let c = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("work", program("cat"))
        .await
        .unwrap();
    for _ in 0..4 {
        let ea = a.edit().await.unwrap();
        let eb = b.edit().await.unwrap();
        let ec = c.edit().await.unwrap();
        let (left, middle, right) = tokio::join!(
            ea.split(&first.pane, Axis::Row, program("cat")),
            eb.split(&first.pane, Axis::Column, program("cat")),
            ec.split(&first.pane, Axis::Row, program("cat"))
        );
        let (left, middle, right) = (left.unwrap(), middle.unwrap(), right.unwrap());
        let ea = a.edit().await.unwrap();
        let eb = b.edit().await.unwrap();
        let ec = c.edit().await.unwrap();
        let (l, m, r) = tokio::join!(
            ea.close(&left.pane),
            eb.close(&middle.pane),
            ec.close(&right.pane)
        );
        l.unwrap();
        m.unwrap();
        r.unwrap();
        let doc = b.doc_get(LAYOUT).await.unwrap();
        let mut addresses = vec![];
        Layout::parse(&doc.value).unwrap().visit(|n| {
            if let Some(addr) = n.terminal() {
                addresses.push(addr.to_owned())
            }
        });
        assert_eq!(addresses, [first.terminal.as_str()]);
        assert_eq!(c.list(false).await.unwrap().terminals.len(), 1);
    }

    let held = a.edit().await.unwrap();
    let moved = b.edit().await.unwrap();
    let moved_split = a.edit().await.unwrap();
    let mut doc = c.doc_get(LAYOUT).await.unwrap();
    doc.value["spaces"][0]["folder"] = "/tmp".into();
    doc.value["spaces"][0]["tabs"][0]["id"] = "new-tab".into();
    c.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    assert!(
        moved_split
            .split(&first.pane, Axis::Column, program("cat"))
            .await
            .is_err()
    );
    assert!(
        moved
            .rename(Target::Pane(&first.pane), "wrong")
            .await
            .is_err()
    );
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, doc.value);
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 1);
    let appended = held
        .create_tab(&first.space, "append", program("cat"))
        .await
        .unwrap();
    let new = a.doc_get(LAYOUT).await.unwrap();
    assert_eq!(new.value["spaces"][0]["folder"], "/tmp");
    assert_eq!(
        new.value["spaces"][0]["tabs"][0],
        doc.value["spaces"][0]["tabs"][0]
    );
    assert_eq!(new.value["spaces"][0]["tabs"][1]["id"], appended.tab);
}

#[tokio::test]
async fn last_pane_race_and_reuse_during_removal() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("work", program("cat"))
        .await
        .unwrap();
    let second = b
        .edit()
        .await
        .unwrap()
        .split(&first.pane, Axis::Row, program("cat"))
        .await
        .unwrap();
    let stale = a.edit().await.unwrap();
    let removal = b.edit().await.unwrap().remove(&second.pane).await.unwrap();
    assert!(stale.close(&first.pane).await.is_err());
    let mut doc = a.doc_get(LAYOUT).await.unwrap();
    let children = doc.value["spaces"][0]["tabs"][0]["root"]["children"]
        .as_array_mut()
        .unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0]["content"]["terminal"], first.terminal);
    children.push(json!({"id":"back","type":"block","content":{"terminal":second.terminal}}));
    a.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    assert!(matches!(removal.finish().await, Err(Error::Kept(_))));
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 2);
}

#[tokio::test]
async fn reviewed_child_guards_edits_and_delayed_shutdown() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let doc = json!({"spaces":[{"id":"s","tabs":[{"id":"tab","root":{"id":"leaf","type":"block","content":{"terminal":"t1"}}}]}]});
    a.doc_set(LAYOUT, &doc, 0).await.unwrap();
    let mut stale = a.edit().await.unwrap();
    stale.expect_terminal("t1", None);
    let child = b.run(&program("exec cat")).await.unwrap();
    assert_eq!(child.address, "t1");
    assert!(stale.remove_group(Target::Tab("tab")).await.is_err());
    let mut old = child.incarnation().unwrap();
    old.0 += 1;
    for action in ["rename", "split", "remove"] {
        let mut edit = a.edit().await.unwrap();
        edit.expect_terminal(&child.address, Some(old));
        match action {
            "rename" => assert!(edit.rename(Target::Pane("leaf"), "leak").await.is_err()),
            "split" => assert!(
                edit.split("leaf", Axis::Row, program("exec cat"))
                    .await
                    .is_err()
            ),
            _ => assert!(edit.remove_group(Target::Space("s")).await.is_err()),
        }
    }
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, doc);
    assert_eq!(a.list(false).await.unwrap().terminals.len(), 1);

    // An absent reference is removed safely. Another client then creates
    // the matching address before the deferred stop worker gets CPU time.
    let mut doc = a.doc_get(LAYOUT).await.unwrap();
    doc.value["spaces"][0]["tabs"][0]["root"]["content"]["terminal"] = "t2".into();
    a.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
    let mut edit = a.edit().await.unwrap();
    edit.expect_terminal("t2", None);
    let removal = edit.remove_group(Target::Tab("tab")).await.unwrap();
    let new_child = b.run(&program("exec cat")).await.unwrap();
    assert_eq!(new_child.address, "t2");
    assert!(removal.finish().await.is_err());
    assert_eq!(
        a.get("t2").await.unwrap().incarnation(),
        new_child.incarnation()
    );
}

#[tokio::test]
async fn initial_read_never_scrolls_a_full_screen_program_or_holds_typing() {
    let Some(core) = Private::new() else { return };
    let writer = core.endpoint().connect().await.unwrap();
    let reader = core.endpoint().connect().await.unwrap();
    let log = core.root.path().join("pty-input");
    let script = r#"import os,sys,tty
tty.setraw(0)
with open(sys.argv[1],"wb",buffering=0) as f:
    os.write(1,b"PRIMARY-READY")
    while True:
        data=os.read(0,65536)
        f.write(data)
        if data==b"!":
            os.write(1,b"\x1b[?1049h\x1b[?1000h\x1b[?1006h\x1b[HALTERNATE-READY")
        else:
            os.write(1,b"GOT-KEY")
"#;
    let rec = writer
        .run(&Run {
            argv: vec![
                "/usr/bin/python3".into(),
                "-c".into(),
                script.into(),
                log.to_string_lossy().into_owned(),
            ],
            ..program("")
        })
        .await
        .unwrap();
    let mut params = Attach::new(&rec.address, 80, 24);
    let mut typing = writer.attach(&params).await.unwrap();
    timeout(Duration::from_secs(3), until(&mut typing, "PRIMARY-READY"))
        .await
        .unwrap();
    params.resumed = true;
    let mut expected = vec![];
    // First switch after the attach response but before the read. All
    // subsequent reads start with the alternate screen already active.
    for i in 0..8 {
        let mut viewer = reader.attach(&params).await.unwrap();
        if i == 0 {
            typing.input(b"!").await.unwrap();
            timeout(
                Duration::from_secs(2),
                until(&mut typing, "ALTERNATE-READY"),
            )
            .await
            .unwrap();
            expected.push(b'!');
        }
        let now = tokio::time::Instant::now();
        let send = async {
            typing.input(b"z").await.unwrap();
            until(&mut typing, "GOT-KEY").await;
            now.elapsed()
        };
        let (batch, elapsed) = timeout(Duration::from_secs(2), async {
            tokio::join!(viewer.initial_batch(), send)
        })
        .await
        .unwrap();
        batch.unwrap();
        expected.push(b'z');
        eprintln!("typing during attach {i}: {elapsed:?}");
        assert!(elapsed < Duration::from_millis(500));
        assert_eq!(fs::read(&log).unwrap(), expected);
    }
    sleep(Duration::from_millis(120)).await;
    assert_eq!(fs::read(&log).unwrap(), expected);
}

#[tokio::test]
async fn unknown_containers_are_local_and_protect_shared_terminals() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("one", program("cat"))
        .await
        .unwrap();
    let other = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("two", program("cat"))
        .await
        .unwrap();
    let hidden = a.run(&program("cat")).await.unwrap();
    for filled in [false, true] {
        let mut doc = a.doc_get(LAYOUT).await.unwrap();
        let children = if filled {
            json!([{"type":"block","id":"hid","content":{"terminal":hidden.address}}])
        } else {
            json!([])
        };
        let node = |id| json!({"type":"carousel","id":id,"children":children,"extra":{"v":123}});
        let tabs = &mut doc.value["spaces"][0]["tabs"];
        tabs[0]["root"]["children"] = json!([tabs[0]["root"]["children"][0], node("zz"),
            {"type":"column","id":"depth","children":[{"type":"stack","id":"nested","children":[node("deep")]}]}]);
        tabs.as_array_mut().unwrap().truncate(1);
        tabs.as_array_mut()
            .unwrap()
            .push(json!({"id":"opaque-root","name":"root","root":node("root")}));
        a.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
        let (model, _) = b.model().await.unwrap();
        assert!(model.layout_error.is_none() && model.unplaced.contains(&hidden.address));
        assert_eq!(
            b.edit().await.unwrap().unplaced(&hidden.address).is_err(),
            filled
        );
        let stale = a.edit().await.unwrap();
        b.create_tab(&other.space, "elsewhere", program("cat"))
            .await
            .unwrap();
        stale
            .rename(Target::Pane(&first.pane), "new")
            .await
            .unwrap();
        let split = a
            .edit()
            .await
            .unwrap()
            .split(&first.pane, Axis::Row, program("cat"))
            .await
            .unwrap();
        b.edit().await.unwrap().close(&split.pane).await.unwrap();
        for tab in [&*first.tab, "opaque-root"] {
            let err = a
                .edit()
                .await
                .unwrap()
                .close_group(Target::Tab(tab))
                .await
                .unwrap_err();
            assert!(err.to_string().contains("carousel"), "{err}");
        }
        let after = a.doc_get(LAYOUT).await.unwrap();
        let saved = &after.value["spaces"][0]["tabs"];
        assert_eq!(saved[0]["root"]["children"][1], node("zz"));
        assert_eq!(
            saved[0]["root"]["children"][2]["children"][0]["children"][0],
            node("deep")
        );
        assert_eq!(saved[1]["root"], node("root"));
    }
    // A desktop client can re-place an address after our successful CAS,
    // including inside an extension we cannot interpret or edit.
    for opaque in [false, true] {
        let live = b
            .create_tab(&other.space, "move", program("cat"))
            .await
            .unwrap();
        let removal = a
            .edit()
            .await
            .unwrap()
            .remove_group(Target::Tab(&live.tab))
            .await
            .unwrap();
        let mut doc = b.doc_get(LAYOUT).await.unwrap();
        let block = json!({"type":"block","id":"moved","content":{"terminal": live.terminal}});
        let root = if opaque {
            json!({"type":"carousel","id":"car","children":[block]})
        } else {
            block
        };
        doc.value["spaces"][0]["tabs"][1]["root"] = root;
        b.doc_set(LAYOUT, &doc.value, doc.version).await.unwrap();
        assert!(matches!(removal.finish().await, Err(Error::Kept(_))));
        assert_eq!(
            a.get(&live.terminal).await.unwrap().incarnation(),
            live.incarnation
        );
    }
}

#[tokio::test]
async fn non_kept_attachment_ends_on_exit_and_on_core_restart() {
    let Some(core) = Private::new() else { return };
    timeout(Duration::from_secs(15), async {
        let client = core.endpoint().connect().await.unwrap();
        let shell = program("stty -echo; echo READY; while read line; do echo GOT:$line; done");
        let old = client.run(&shell).await.unwrap();
        assert!(!old.keep);
        let mut exited = client
            .attach(&Attach::new(&old.address, 80, 24))
            .await
            .unwrap();
        until(&mut exited, "READY").await;
        client.kill(&old.address).await.unwrap();
        while !exited.is_closed() {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(exited.input(b"old-exit\r").await.is_err());

        let live = client.run(&shell).await.unwrap();
        assert!(!live.keep);
        let opts = Attach::new(&live.address, 80, 24);
        let mut prior = client.attach(&opts).await.unwrap();
        until(&mut prior, "READY").await;
        core.server("restart");
        while !prior.is_closed() {
            sleep(Duration::from_millis(10)).await;
        }
        assert!(prior.input(b"old-restart\r").await.is_err());
        let new_client = core.endpoint().connect().await.unwrap();
        let mut current = new_client.attach(&opts).await.unwrap();
        assert!(prior.input(b"old-reconnect\r").await.is_err());
        current.input(b"new\r").await.unwrap();
        let bytes = until(&mut current, "GOT:new").await;
        assert!(!String::from_utf8_lossy(&bytes).contains("old-"));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn prune_checks_binding_and_child_then_repairs_stack_exactly_once() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let mut run = program("exit 23");
    run.keep = true;
    let shell = a.run(&run).await.unwrap();
    let alive = b.run(&program("cat")).await.unwrap();
    timeout(Duration::from_secs(5), async {
        while a.get(&shell.address).await.unwrap().state == "live" {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let spaces = json!({"spaces":[{"id":"s","tabs":[
        {"id":"t","focused":"p","zoomed":"p","before":["p","gone","q"],
         "root":{"type":"stack","id":"t","active":"p","children":[
            {"id":"p","type":"block","content":{"terminal":shell.address}},
            {"id":"q","type":"block","extra":17,"content":{"terminal":alive.address}}
         ]}}
    ]}]});
    let version = a.doc_set(LAYOUT, &spaces, 0).await.unwrap();
    let ended = || EndedPane {
        tab: "t".into(),
        pane: "p".into(),
        address: shell.address.clone(),
        child: Some((shell.created_ms, shell.pid)),
        exit_code: None,
    };
    for stale in [
        EndedPane {
            child: Some((shell.created_ms, Some(0))),
            ..ended()
        },
        EndedPane {
            tab: "other".into(),
            ..ended()
        },
        EndedPane {
            pane: "q".into(),
            ..ended()
        },
        EndedPane {
            address: alive.address.clone(),
            ..ended()
        },
        EndedPane {
            pane: "q".into(),
            address: alive.address.clone(),
            child: None,
            ..ended()
        },
    ] {
        assert!(a.prune_ended(stale).await.unwrap().is_none());
    }
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().version, version);
    let (first, second) = tokio::join!(a.prune_ended(ended()), b.prune_ended(ended()));
    let commits: Vec<_> = [first.unwrap(), second.unwrap()]
        .into_iter()
        .flatten()
        .collect();
    assert_eq!(commits, [(version + 1, Some(23))]);
    let doc = a.doc_get(LAYOUT).await.unwrap();
    let tab = &doc.value["spaces"][0]["tabs"][0];
    assert_eq!(tab["focused"], "q");
    assert_eq!(tab["before"], json!([]));
    assert!(tab["zoomed"].is_null());
    assert_eq!(tab["root"]["active"], "q");
    assert_eq!(tab["root"]["children"][0]["extra"], 17);
    assert_eq!(
        b.get(&alive.address).await.unwrap().incarnation(),
        alive.incarnation()
    );
}

#[tokio::test]
async fn missing_requires_previous_child_and_unknown_space_content_survives() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let spaces = json!({"active":"s","spaces":[{"id":"s","active":"t","future":{"ids":[1,2]},"tabs":[
        {"id":"t","root":{"id":"p","type":"block","content":{"terminal":"t9999"}}}
    ]}]});
    let version = a.doc_set(LAYOUT, &spaces, 0).await.unwrap();
    let ended = |child| EndedPane {
        tab: "t".into(),
        pane: "p".into(),
        address: "t9999".into(),
        child,
        exit_code: None,
    };
    assert!(a.prune_ended(ended(None)).await.unwrap().is_none());
    assert_eq!(a.doc_get(LAYOUT).await.unwrap().value, spaces);
    assert_eq!(
        a.prune_ended(ended(Some((1, Some(2))))).await.unwrap(),
        Some((version + 1, None))
    );
    assert_eq!(
        a.doc_get(LAYOUT).await.unwrap().value,
        json!({
            "active":"s","spaces":[{"id":"s","active":null,"future":{"ids":[1,2]},"tabs":[]}]
        })
    );
}

#[tokio::test]
async fn resized_since_edit_stays_alive_even_if_the_subscription_is_unread() {
    let Some(core) = Private::new() else { return };
    let a = core.endpoint().connect().await.unwrap();
    let b = core.endpoint().connect().await.unwrap();
    let first = a
        .edit()
        .await
        .unwrap()
        .create_space_with_tab("test", program("exec cat"))
        .await
        .unwrap();
    let (_, _events) = a.subscribe().await.unwrap();
    let removal = a
        .edit()
        .await
        .unwrap()
        .remove_group(Target::Tab(&first.tab))
        .await
        .unwrap();
    let viewer = b
        .attach(&Attach::new(&first.terminal, 99, 34))
        .await
        .unwrap();
    viewer.resize(99, 34).await.unwrap();
    viewer.input(b"x").await.unwrap();
    timeout(Duration::from_secs(5), async {
        while b.get(&first.terminal).await.unwrap().cols != 99 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(matches!(removal.finish().await, Err(Error::Kept(_))));
    assert_eq!(a.get(&first.terminal).await.unwrap().state, "live");
}
