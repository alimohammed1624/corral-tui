//! Exercise the UI/adapter contract without sockets or a real TTY.
use corral::{backend::*, ui::App};
use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyModifiers as Mod};
use ratatui::{Terminal, backend::TestBackend};

fn tree(name: &str) -> Event {
    Event::Tree(vec![Session {
        id: Id::new(name, "session"),
        title: "session".into(),
        tabs: (0..40)
            .map(|i| Tab {
                id: Id::new(name, format!("tab{i}")),
                title: i.to_string(),
                root: Layout::Leaf(Pane {
                    id: Id::new(name, i),
                    title: "shell".into(),
                    cwd: None,
                    status: Agent::Unknown,
                    attention: false,
                }),
                focused: None,
            })
            .collect(),
    }])
}

#[test]
fn only_visible_panes_attach_and_queries_are_never_keystrokes() {
    let mut app = App::new(
        ["a", "b"]
            .map(|name| Host {
                id: name.into(),
                title: name.into(),
                capabilities: Capabilities::all(),
            })
            .to_vec(),
        'b',
        0,
    );
    for (i, name) in ["a", "b"].iter().enumerate() {
        app.event(i, Event::Connection(Connection::Connected));
        app.event(i, tree(name));
    }
    let mut term = Terminal::new(TestBackend::new(60, 15)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    let first = Id::new("a", 0);
    assert!(matches!(&app.outbox[..],[(0,Request::Attach(id,_))] if *id==first));
    app.outbox.clear();
    app.event(
        0,
        Event::Terminal(first.clone(), Output::Reset(Size::new(110, 35))),
    );
    app.event(
        0,
        Event::Terminal(
            first.clone(),
            Output::Replay(b"\x1b[35;90H\x1b[6n".to_vec()),
        ),
    );
    assert!(app.outbox.is_empty());
    app.event(
        0,
        Event::Terminal(first.clone(), Output::Live(b"\x1b[6n".to_vec())),
    );
    assert!(
        matches!(&app.outbox[..],[(0,Request::AutomaticInput(_,reply))] if reply==b"\x1b[35;90R")
    );
    app.outbox.clear();
    for (c, m) in [('b', Mod::CONTROL), ('n', Mod::NONE)] {
        app.input(Input::Key(KeyEvent::new(KeyCode::Char(c), m)));
    }
    term.draw(|f| app.draw(f)).unwrap();
    let second = Id::new("a", 1);
    assert!(matches!(&app.outbox[..],
        [(0,Request::Visibility(old,None)),(0,Request::Attach(new,_)),(0,Request::Focus(id))]
        if old==&first && new==&second && id==&second));
}

#[test]
fn only_presented_live_turns_are_seen_once() {
    let mut app = App::new(
        vec![Host {
            id: "h".into(),
            title: "core".into(),
            capabilities: Capabilities::all(),
        }],
        'b',
        0,
    );
    let mut terminal = Terminal::new(TestBackend::new(60, 15)).unwrap();
    let mut draw = |app: &mut App| {
        terminal.draw(|f| app.draw(f)).unwrap();
        std::mem::take(&mut app.outbox)
            .into_iter()
            .filter_map(|(_, request)| match request {
                Request::Seen(id, turn) => Some((id, turn)),
                Request::Attach(..) | Request::Detach(..) => None,
                other => panic!("unexpected action {other:?}"),
            })
            .collect::<Vec<_>>()
    };
    let mut id = Id::new("h", 0);
    id.incarnation = Some((1, Some(2)));
    let tree_with = |id: &Id| {
        let Event::Tree(mut sessions) = tree("h") else {
            unreachable!()
        };
        let Layout::Leaf(ref mut pane) = sessions[0].tabs[0].root else {
            unreachable!()
        };
        pane.id = id.clone();
        pane.status = Agent::Done;
        Event::Tree(sessions)
    };
    let turns = |n| Event::AgentTurns([(id.clone(), n), (Id::new("h", 1), n)].into());
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, tree_with(&id));
    app.event(0, turns(1));
    assert!(draw(&mut app).is_empty());
    app.event(
        0,
        Event::Terminal(id.clone(), Output::Live(b"\x1b[?2026hfirst".to_vec())),
    );
    app.event(0, Event::Attached(id.clone(), Ok(())));
    assert!(draw(&mut app).is_empty());
    app.event(
        0,
        Event::Terminal(id.clone(), Output::Live(b"last\x1b[?2026l".to_vec())),
    );
    assert_eq!(draw(&mut app), [(id.clone(), 1)]);
    app.event(0, tree_with(&id));
    app.event(0, turns(1));
    assert!(draw(&mut app).is_empty());
    app.event(0, Event::Stale(id.clone(), Some("interrupted".into())));
    app.event(0, turns(2));
    assert!(draw(&mut app).is_empty());
    app.input(Input::FocusLost);
    app.event(0, Event::Stale(id.clone(), None));
    assert!(draw(&mut app).is_empty());
    app.input(Input::FocusGained);
    assert_eq!(draw(&mut app), [(id.clone(), 2)]);
    let mut replacement = id.clone();
    replacement.incarnation = Some((1, Some(3)));
    app.event(0, tree_with(&replacement));
    app.event(0, turns(3));
    assert!(draw(&mut app).is_empty());
    app.event(0, Event::Attached(replacement.clone(), Ok(())));
    assert!(draw(&mut app).is_empty());
    replacement.exited = true;
    replacement.incarnation = None;
    app.event(0, tree_with(&replacement));
    app.event(0, Event::AgentTurns([(replacement, 4)].into()));
    assert!(draw(&mut app).is_empty());
    app.event(0, Event::Connection(Connection::Reconnecting));
    app.event(0, turns(5));
    assert!(draw(&mut app).is_empty());
}
