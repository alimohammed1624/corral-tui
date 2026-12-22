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
