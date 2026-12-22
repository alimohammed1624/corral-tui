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
