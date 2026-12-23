use base64::{Engine, engine::general_purpose::STANDARD};
use corral::{
    backend::*,
    clean,
    graphics::{Graphics, Painter},
    input,
    layout::Tiles,
    terminal::Screen,
    ui::App,
};
use crossterm::event::{
    Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers as Mod, MouseButton, MouseEvent,
    MouseEventKind,
};
use ratatui::{
    Terminal,
    backend::TestBackend,
    layout::Rect,
    style::{Color, Style},
};
use std::io::Write;

fn live(s: &mut Screen, data: &str) -> Vec<u8> {
    s.apply(Output::Live(data.as_bytes().to_vec()))
}
fn size() -> Size {
    Size::new(30, 6)
}
#[test]
fn emulator_colors_width_and_modes() {
    let mut s = Screen::new(size());
    live(
        &mut s,
        "\x1b[38;2;10;20;30m界e\u{301}\x1b[6 q\x1b[?1002h\x1b[?1006h\x1b[?1004h\x1b[?2004h\x1b[>3u",
    );
    assert_eq!(s.cell(0, 0, false).style.fg, Some(Color::Rgb(10, 20, 30)));
    assert_eq!(s.cell(2, 0, false).text, "e\u{301}");
    assert_eq!(s.cursor().unwrap().x, 3);
    assert!(matches!(s.cursor().unwrap().shape, Shape::Bar));
    let m = s.modes();
    assert_eq!(m.mouse, Mouse::Drag);
    assert!(m.focus && m.bracketed_paste && m.sgr_mouse);
    assert_eq!(m.keyboard, 3);
    live(&mut s, "\x1b[?1049h\x1b[Halt");
    assert!(s.modes().alternate);
    assert_eq!(s.line(0), "alt");
    live(&mut s, "\x1b[?1049l");
    assert_eq!(s.line(0), "界e\u{301}");
}
#[test]
fn replay_sync_and_queries() {
    let mut s = Screen::new(size());
    assert!(s.apply(Output::Replay(b"abc\x1b[6n".to_vec())).is_empty());
    assert_eq!(live(&mut s, "\x1b[6n"), b"\x1b[1;4R");
    live(&mut s, "\x1b[?2026hdef");
    assert_eq!(s.line(0), "abc");
    live(&mut s, "\x1b[?2026l");
    assert_eq!(s.line(0), "abcdef");
    assert!(live(&mut s, "\x1b]52;c;?\x07").is_empty());
    live(&mut s, "\r\n1\r\n2\r\n3\r\n4\r\n5\r\n6");
    s.scroll(2);
    assert_eq!(s.line(0), "abcdef");
    s.bottom();
    assert_eq!(s.line(5), "6");
    s.apply(Output::Reset(size()));
    assert_eq!(s.line(0), "");
}
#[test]
fn sanitize_snapshots_and_metadata() {
    assert_eq!(clean("a\x1b\x07b\n\u{9b}\u{202e}c"), "abc");
    let mut s = Screen::new(size());
    let grid = |full, x, text: &str| {
        Output::Grid(Grid {
            size: size(),
            full,
            runs: vec![Run {
                x,
                y: 0,
                cells: vec![Cell {
                    text: text.into(),
                    style: Style::default(),
                }],
            }],
            cursor: None,
            modes: Modes {
                focus: true,
                ..Modes::default()
            },
        })
    };
    s.apply(grid(true, 0, "a"));
    s.apply(grid(false, 1, "\x1b\nb"));
    assert_eq!(s.cell(0, 0, false).text, "a");
    assert_eq!(s.cell(1, 0, false).text, "b");
    assert!(s.modes().focus);
    assert!(s.cursor().is_none());
    s.apply(grid(true, 1, "\x1b[31m"));
    assert_eq!(s.cell(0, 0, false).text, "");
    assert_eq!(s.cell(1, 0, false).text, "�");
    s.apply(grid(false, u16::MAX, "x"));
}
#[test]
fn image_namespace_chunking_crop_and_delete() {
    let mut result = vec![];
    for _ in 0..2 {
        let mut s = Screen::new(size());
        let data=b"\x1b[2;3H\x1b_Ga=T,i=77,p=21,c=4,r=2,s=4,v=2,f=24,C=1,m=1;AAAAAAAAAAAAAAAA\x1b\\\x1b_Gm=0;AAAAAAAAAAAAAAAA\x1b\\";
        let mut reply = vec![];
        for &b in data {
            reply.extend(s.apply(Output::Live(vec![b])))
        }
        assert_eq!(reply, b"\x1b_Gi=77,p=21;OK\x1b\\");
        assert_eq!(s.line(1), "");
        let rect = Rect::new(10, 4, 4, 2);
        let draws = s.graphics.visible(rect, 0, false);
        assert_eq!(draws[0].area, Rect::new(12, 5, 2, 1));
        assert_eq!(draws[0].source, [0, 0, 2, 1]);
        result.extend(draws);
        s.graphics.scroll(2, false);
        assert_eq!(s.graphics.visible(rect, 0, false)[0].source, [0, 1, 2, 1]);
        assert_eq!(s.graphics.visible(rect, 2, false)[0].source, [0, 0, 2, 1]);
        live(&mut s, "\x1b_Ga=d,d=I,i=77\x1b\\");
        assert!(s.graphics.visible(rect, 0, false).is_empty());
    }
    assert_ne!(result[0].image_id(), result[1].image_id());
    assert_ne!(result[0].placement, result[1].placement);
    let mut painter = Painter::default();
    let mut buf = vec![];
    painter.update(&mut buf, result.clone()).unwrap();
    let n = buf.len();
    painter.update(&mut buf, result).unwrap();
    assert_eq!(buf.len(), n);
    painter.update(&mut buf, vec![]).unwrap();
    let out = String::from_utf8(buf).unwrap();
    assert!(!out.contains("i=77,"));
    assert_eq!(out.matches("d=I").count(), 2);
}
#[test]
fn image_direct_only_and_bounds() {
    let mut g = Graphics::default();
    for medium in ["f", "t", "s"] {
        let cmd = format!("a=T,i=9,t={medium};L2V0Yy9wYXNzd2Q=");
        let result = g.command(cmd.as_bytes(), (0, 0), size(), false);
        assert!(String::from_utf8(result.reply).unwrap().contains("EACCES"))
    }
    for command in [
        "a=T,i=9,f=32,s=4294967295,v=2;AAAA",
        "a=T,i=9,f=100;AAAA",
        "a=T,i=9,f=24,s=1,v=1;!",
    ] {
        let result = g.command(command.as_bytes(), (0, 0), size(), false);
        assert!(String::from_utf8(result.reply).unwrap().contains("EINVAL"))
    }
    assert!(g.visible(Rect::new(0, 0, 10, 10), 0, false).is_empty())
}
#[test]
fn image_zlib_png_and_virtual_placement() {
    let mut g = Graphics::default();
    let mut buf = vec![];
    {
        let mut encoder = png::Encoder::new(&mut buf, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder
            .write_header()
            .unwrap()
            .write_image_data(&[0, 1, 2, 255])
            .unwrap()
    }
    let mut z = flate2::write::ZlibEncoder::new(vec![], flate2::Compression::fast());
    z.write_all(&buf).unwrap();
    let cmd = format!(
        "a=T,i=5,p=2,U=1,f=100,o=z,c=2,r=2;{}",
        STANDARD.encode(z.finish().unwrap())
    );
    assert_eq!(
        g.command(cmd.as_bytes(), (0, 0), size(), false).reply,
        b"\x1b_Gi=5,p=2;OK\x1b\\"
    );
    let (id, p) = g.virtual_ids(5, 2).unwrap();
    assert_ne!(id, 5);
    assert_ne!(p, 2);
}
#[test]
fn input_encoding() {
    let mut m = Modes::default();
    let encode = |c, mods, m| input::key(KeyEvent::new(c, mods), m);
    assert_eq!(encode(KeyCode::Char('c'), Mod::CONTROL, m), [3]);
    assert_eq!(encode(KeyCode::Char('é'), Mod::ALT, m), "\x1bé".as_bytes());
    assert_eq!(encode(KeyCode::Left, Mod::CONTROL, m), b"\x1b[1;5D");
    m.application_cursor = true;
    assert_eq!(encode(KeyCode::Up, Mod::NONE, m), b"\x1bOA");
    m.keyboard = 3;
    assert_eq!(encode(KeyCode::Char('c'), Mod::CONTROL, m), b"\x1b[99;5u");
    let release = KeyEvent::new_with_kind(KeyCode::Char('c'), Mod::CONTROL, KeyEventKind::Release);
    assert_eq!(input::key(release, m), b"\x1b[99;5:3u");
    m.bracketed_paste = true;
    assert_eq!(input::paste("a\nb", m), b"\x1b[200~a\nb\x1b[201~");
    m.mouse = Mouse::Click;
    m.sgr_mouse = true;
    let event = MouseEvent {
        column: 21,
        row: 5,
        kind: MouseEventKind::Up(MouseButton::Left),
        modifiers: Mod::CONTROL,
    };
    assert_eq!(input::mouse(event, 3, 4, m), b"\x1b[<16;3;4m");
}
fn pane(i: u8) -> Layout {
    Layout::Leaf(Pane {
        id: Id::new("demo", i),
        title: "shell".into(),
        cwd: None,
        status: Agent::Blocked,
        attention: true,
    })
}
fn split() -> Layout {
    Layout::Split {
        id: Id::new("demo", 3),
        axis: Axis::Columns,
        ratio: 500,
        first: Box::new(pane(1)),
        second: Box::new(pane(2)),
    }
}
#[test]
fn tiles_are_bounded_and_zoomable() {
    let root = split();
    let focus = Id::new("demo", 2);
    for width in 0..150 {
        let area = Rect::new(2, 4, width, 23);
        let t = Tiles::new(&root, area, &focus, false);
        assert_eq!(t.panes.iter().map(|(_, r)| r.width).sum::<u16>(), width);
        assert!(t.panes.iter().any(|(p, _)| p == &focus));
        if width >= 12 {
            assert_eq!(t.dividers.len(), 1);
            assert_eq!(t.panes[0].1.right(), t.panes[1].1.x)
        }
        assert_eq!(
            Tiles::new(&root, area, &focus, true).panes,
            vec![(focus.clone(), area)]
        );
    }
}
#[test]
fn app_capabilities_namespace_and_tiny_sizes() {
    let mut app = App::new(
        vec![Host {
            id: "demo".into(),
            title: "host\x1b[H".into(),
            capabilities: Capabilities::INPUT,
        }],
        'b',
        24,
    );
    app.event(0, Event::Connection(Connection::Connected));
    app.event(
        0,
        Event::Tree(vec![Session {
            id: Id::new("demo", "s"),
            title: "name".into(),
            tabs: vec![Tab {
                id: Id::new("demo", "t"),
                title: "tab".into(),
                root: split(),
                focused: None,
            }],
        }]),
    );
    for (width, height) in [(1, 1), (8, 3), (12, 5), (55, 15), (80, 24)] {
        let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        assert!(
            term.backend()
                .buffer()
                .content
                .iter()
                .all(|cell| !cell.symbol().contains('\x1b'))
        );
    }
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, r)| matches!(r, Request::Attach(..)))
            .count(),
        2
    );
    app.event(0, Event::Attached(Id::new("demo", 1), Ok(())));
    app.outbox.clear();
    for (c, m) in [('b', Mod::CONTROL), ('%', Mod::NONE), ('a', Mod::NONE)] {
        app.input(Input::Key(KeyEvent::new(KeyCode::Char(c), m)))
    }
    assert!(
        matches!(&app.outbox[..],[(0,Request::Input(id,bytes))] if id.backend=="demo"&&bytes==b"a")
    );
}

#[test]
fn history_selection_survives_page_scroll() {
    let mut s = Screen::new(Size::new(12, 3));
    live(&mut s, "one\r\ntwo\r\nthree\r\nfour\r\nfive");
    s.scroll(2);
    assert_eq!(s.selection(-2, 1), "one\ntwo\nthree\nfour");
    s.bottom();
    assert_eq!(s.selection(1, -2), "one\ntwo\nthree\nfour");
}

#[test]
fn click_drag_and_reconnect_are_scoped_to_one_backend() {
    let mut app = App::new(
        vec![Host {
            id: "demo".into(),
            title: "Demo".into(),
            capabilities: Capabilities::all(),
        }],
        'b',
        0,
    );
    let tree = vec![Session {
        id: Id::new("demo", "s"),
        title: "session".into(),
        tabs: vec![Tab {
            id: Id::new("demo", "t"),
            title: "tab".into(),
            root: split(),
            focused: None,
        }],
    }];
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, Event::Tree(tree.clone()));
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    assert!(matches!(app.outbox.first(), Some((0, Request::Attach(..)))));
    app.outbox.clear();
    let mouse = |column, kind| {
        Input::Mouse(MouseEvent {
            column,
            row: 3,
            kind,
            modifiers: Mod::NONE,
        })
    };
    app.input(mouse(61, MouseEventKind::Down(MouseButton::Left)));
    assert!(matches!(&app.outbox[..],[(0,Request::Focus(id))] if id.local=="2"));
    app.outbox.clear();
    app.input(mouse(50, MouseEventKind::Down(MouseButton::Left)));
    app.input(mouse(73, MouseEventKind::Drag(MouseButton::Left)));
    assert!(matches!(&app.outbox[..],[(0,Request::Divider(id,730))] if id.local=="3"));
    app.outbox.clear();
    app.event(0, Event::Connection(Connection::Reconnecting));
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, Event::Tree(tree));
    term.draw(|f| app.draw(f)).unwrap();
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, req)| matches!(req, Request::Attach(..)))
            .count(),
        2
    );
    app.outbox.clear();
    app.detach_all();
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, req)| matches!(req, Request::Detach(..)))
            .count(),
        2
    );
}

#[test]
fn image_region_clips_permanently_and_alternate_ids_are_independent() {
    let mut screen = Screen::new(Size::new(40, 12));
    let rect = Rect::new(10, 4, 40, 12);
    let draw = "\x1b[4;4H\x1b_Ga=T,i=11,p=2,f=24,s=1,v=1,c=8,r=4,C=1;/wAA\x1b\\";
    live(&mut screen, draw);
    let original = screen.graphics.visible(rect, 0, false)[0].image_id();
    for byte in b"\x1b[4;10r\x1b[10;1H\n\n\x1b[4;1H\x1bM" {
        screen.apply(Output::Live(vec![*byte]));
    }
    assert_eq!(
        screen.graphics.visible(rect, 0, false)[0].area,
        Rect::new(13, 8, 8, 2)
    );
    live(&mut screen, "\x1b[?1049h");
    assert!(screen.graphics.visible(rect, 0, true).is_empty());
    live(&mut screen, draw);
    assert_ne!(
        screen.graphics.visible(rect, 0, true)[0].image_id(),
        original
    );
    live(&mut screen, "\x1b[?1049l");
    assert_eq!(
        screen.graphics.visible(rect, 0, false)[0].image_id(),
        original
    );
    live(&mut screen, "\x1b[2J");
    assert!(screen.graphics.visible(rect, 0, false).is_empty());
}

#[test]
fn image_clipping_uses_the_panned_viewport_and_cell_offsets() {
    let size = Size::new(40, 12);
    let mut g = Graphics::default();
    let rgb = STANDARD.encode([0; 8 * 16 * 3]);
    let cmd = format!("a=T,i=1,f=24,s=8,v=16,c=2,r=2,X=2,Y=2,z=-4;{rgb}");
    g.command(cmd.as_bytes(), (2, 3), size, false);
    let rect = Rect::new(12, 4, 10, 6);
    let full = g.visible(rect, 0, false);
    assert_eq!(full[0].offset, [2, 2]);
    assert_eq!(full[0].z, -4);
    let crop = g.viewport(rect, 0, false, (3, 4), Some((8, 16)));
    assert_eq!(crop[0].area, Rect::new(12, 4, 1, 1));
    assert_eq!(crop[0].source, [3, 7, 5, 9]);
    assert_eq!(crop[0].offset, [0, 0]);
    g.command(b"a=d,d=q,x=3,y=4,z=-3", (0, 0), size, false);
    assert_eq!(g.visible(rect, 0, false).len(), 1);
    g.command(b"a=d,d=q,x=3,y=4,z=-4", (0, 0), size, false);
    assert!(g.visible(rect, 0, false).is_empty());
}

#[test]
fn padded_and_raw_graphics_and_size_queries() {
    let mut screen = Screen::new(size());
    for payload in ["AAECAw==", "AAECAw"] {
        let query = format!("\x1b_Ga=q,i=7,s=1,v=1;{payload}\x1b\\");
        assert_eq!(live(&mut screen, &query), b"\x1b_Gi=7;OK\x1b\\");
    }
    assert_eq!(
        live(&mut screen, "\x1b[14t\x1b[16t\x1b[18t\x1b[c"),
        b"\x1b[4;96;240t\x1b[6;16;8t\x1b[8;6;30t\x1b[?62;22c"
    );
    assert_eq!(
        live(
            &mut screen,
            "\x1b_Ga=T,f=32,i=1,s=1,v=1,c=3,r=2,m=1;AAE\x1b\\\x1b_Gm=0;AgM=\x1b\\\x1b[6n"
        ),
        b"\x1b_Gi=1;OK\x1b\\\x1b[2;4R"
    );
    let payload = STANDARD.encode(vec![0; 98304]);
    assert_eq!(payload.len(), 131072);
    assert_eq!(
        live(
            &mut screen,
            &format!("\x1b_Ga=t,f=24,i=2,s=256,v=128;{payload}\x1b\\")
        ),
        b"\x1b_Gi=2;OK\x1b\\"
    );
}
#[test]
fn grapheme_clusters_and_sgr_across_chunk_boundaries() {
    use ratatui::style::Modifier;
    for cluster in ["👩‍💻", "👨‍👩‍👧‍👦", "🇩🇪", "❤️", "👋🏿", "1️⃣"]
    {
        let mut screen = Screen::new(size());
        for b in format!("A{cluster}B").bytes() {
            screen.apply(Output::Live(vec![b]));
        }
        assert_eq!(screen.cell(1, 0, false).text, cluster);
        assert_eq!(screen.cell(3, 0, false).text, "B");
        assert_eq!(screen.cursor().unwrap().x, 4);
        assert_eq!(screen.line(0), format!("A{cluster}B"));
        live(&mut screen, "\x1b[2J\x1b[H");
        assert_eq!(screen.line(0), "");
    }
    let mut s = Screen::new(size());
    live(
        &mut s,
        "\x1b[1;2;38;2;221;222;1mA\x1b[221mB\x1b[1;222mC\x1b[22mD",
    );
    for (x, m) in [
        Modifier::BOLD | Modifier::DIM,
        Modifier::DIM,
        Modifier::BOLD,
        Modifier::empty(),
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(s.cell(x as u16, 0, false).style.add_modifier, m);
    }
    live(
        &mut s,
        "\r\x1b[58:2::10:20:30;4:2mA\x1b[4:3mB\x1b[4:4mC\x1b[4:5mD",
    );
    for x in 0..4 {
        assert_eq!(s.underline(x, 0), x as u8 + 2);
        assert_eq!(
            s.cell(x, 0, false).style.underline_color,
            Some(Color::Rgb(10, 20, 30))
        );
    }
}

fn sessions(n: u8) -> Vec<Session> {
    vec![Session {
        id: Id::new("demo", "session"),
        title: "work".into(),
        tabs: (1..=n)
            .map(|i| Tab {
                id: Id::new("demo", format!("tab{i}")),
                title: format!("shell{i}"),
                root: pane(i),
                focused: None,
            })
            .collect(),
    }]
}
fn key(app: &mut App, c: char) {
    app.input(Input::Key(KeyEvent::new(KeyCode::Char(c), Mod::NONE)))
}
fn prefix(app: &mut App) {
    app.input(Input::Key(KeyEvent::new(KeyCode::Char('b'), Mod::CONTROL)))
}
fn tree_app(n: u8) -> App {
    let mut app = App::new(
        vec![Host {
            id: "demo".into(),
            title: "Demo".into(),
            capabilities: Capabilities::all(),
        }],
        'b',
        24,
    );
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, Event::TreeVersion(5));
    app.event(0, Event::Tree(sessions(n)));
    render(&mut app);
    app
}
fn render(app: &mut App) -> String {
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    let opened = app
        .outbox
        .iter()
        .filter_map(|(i, r)| match r {
            Request::Attach(id, _) | Request::Visibility(id, Some(_)) => Some((*i, id.clone())),
            _ => None,
        })
        .collect::<Vec<_>>();
    for (i, id) in opened {
        app.event(i, Event::Attached(id, Ok(())));
    }
    term.backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect()
}
#[test]
fn prompt_tracks_contents_and_original_version() {
    for hotkey in ['&', 'X', 'x', ',', 'r', '$'] {
        let mut app = tree_app(1);
        prefix(&mut app);
        key(&mut app, hotkey);
        let mut changed = sessions(1);
        changed[0].tabs[0].root = if matches!(hotkey, 'x' | 'r') {
            pane(2)
        } else {
            split()
        };
        if hotkey == ',' {
            changed[0].tabs[0].id = Id::new("demo", "different-tab");
        }
        if hotkey == '$' {
            changed[0].id = Id::new("demo", "different-session");
        }
        app.event(0, Event::Tree(changed));
        assert!(render(&mut app).contains("Cancelled"));
        key(&mut app, 'y');
        app.input(Input::Key(KeyEvent::new(KeyCode::Enter, Mod::NONE)));
        assert!(!app.outbox.iter().any(|(_, r)| matches!(
            r,
            Request::Close { .. } | Request::Rename(..) | Request::RenameTab(..)
        )));
    }
    let mut app = tree_app(1);
    prefix(&mut app);
    key(&mut app, '&');
    render(&mut app);
    app.event(0, Event::TreeVersion(6));
    app.event(0, Event::Tree(sessions(2)));
    key(&mut app, 'y');
    assert!(
        matches!(app.outbox.last(),Some((0,Request::Close{version:Some(5),expected,..})) if expected.len()==1 && expected.contains(&Id::new("demo",1)))
    );
    prefix(&mut app);
    key(&mut app, 'X');
    app.event(
        0,
        Event::Connection(Connection::Disconnected("gone".into())),
    );
    key(&mut app, 'y');
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, r)| matches!(r, Request::Close { .. }))
            .count(),
        1
    );
}
#[test]
fn hidden_streams_are_bounded_and_never_claimed_implicitly() {
    let mut app = tree_app(12);
    assert!(matches!(&app.outbox[..],[(0,Request::Attach(id,_))] if id.local=="1"));
    app.outbox.clear();
    prefix(&mut app);
    key(&mut app, 'n');
    render(&mut app);
    assert!(
        matches!(&app.outbox[..],[(0,Request::Visibility(id,None)),(0,Request::Attach(..)),(0,Request::Focus(_))] if id.local=="1")
    );
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"still alive".to_vec())),
    );
    app.outbox.clear();
    prefix(&mut app);
    key(&mut app, 'p');
    assert!(render(&mut app).contains("still alive"));
    assert!(
        matches!(&app.outbox[..],[(0,Request::Visibility(_,None)),(0,Request::Visibility(id,Some(_))),(0,Request::Focus(_))] if id.local=="1")
    );
    app.outbox.clear();
    for _ in 0..9 {
        prefix(&mut app);
        key(&mut app, 'n');
        render(&mut app);
    }
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, r)| matches!(r, Request::Detach(_)))
            .count(),
        1
    );
    assert!(
        !app.outbox
            .iter()
            .any(|(_, r)| matches!(r, Request::Resize(..)))
    );
}
#[test]
fn empty_session_quit_tree_problem_and_prefix_encoding() {
    let mut app = tree_app(0);
    app.event(0, Event::TreeProblem(Some("layout invalid\x1b\n".into())));
    assert!(render(&mut app).contains("layout invalid"));
    app.event(0, Event::TreeProblem(None));
    assert!(!render(&mut app).contains("layout invalid"));
    key(&mut app, 'q');
    assert!(!app.quit);
    app.event(
        0,
        Event::Connection(Connection::Disconnected("gone".into())),
    );
    assert!(render(&mut app).contains("q to quit"));
    app.input(Input::Key(KeyEvent::new(KeyCode::Esc, Mod::NONE)));
    assert!(!app.quit);
    key(&mut app, 'q');
    assert!(app.quit);
    let mut app = tree_app(1);
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"\x1b[>3u".to_vec())),
    );
    prefix(&mut app);
    prefix(&mut app);
    assert!(matches!(app.outbox.last(),Some((0,Request::Input(_, data))) if data==b"\x1b[98;5u"));
    use crossterm::event::KeyEventState;
    let kp = KeyEvent::new_with_kind_and_state(
        KeyCode::Char('5'),
        Mod::NONE,
        KeyEventKind::Press,
        KeyEventState::KEYPAD | KeyEventState::NUM_LOCK,
    );
    assert_eq!(input::key(kp, Modes::default()), b"5");
    assert_eq!(
        input::key(
            kp,
            Modes {
                keyboard: 9,
                ..Default::default()
            }
        ),
        b"\x1b[57404;129u"
    );
}
#[test]
fn alternate_scroll_and_pointer_capture() {
    use MouseButton::Left;
    use MouseEventKind::*;
    let mut app = tree_app(2);
    let send = |app: &mut App, bytes: &[u8]| {
        app.event(
            0,
            Event::Terminal(Id::new("demo", 1), Output::Live(bytes.to_vec())),
        )
    };
    let mouse = |app: &mut App, column, row, kind| {
        app.input(Input::Mouse(MouseEvent {
            column,
            row,
            kind,
            modifiers: Mod::NONE,
        }))
    };
    send(&mut app, b"\x1b[?1049h\x1b[?1h");
    app.outbox.clear();
    mouse(&mut app, 30, 5, ScrollDown);
    assert!(
        matches!(app.outbox.last(),Some((0,Request::Input(_, data))) if data==b"\x1bOB\x1bOB\x1bOB")
    );
    send(&mut app, b"\x1b[?1007l");
    mouse(&mut app, 30, 5, ScrollUp);
    assert_eq!(app.outbox.len(), 1);
    send(&mut app, b"\x1b[?1002h\x1b[?1006h");
    mouse(&mut app, 30, 5, Down(Left));
    mouse(&mut app, 2, 0, Drag(Left));
    assert!(
        matches!(app.outbox.last(),Some((0,Request::Pointer(_,data))) if data==b"\x1b[<32;1;1M")
    );
    prefix(&mut app);
    key(&mut app, '?');
    // The overlay releases the drag at its last known coordinates.
    let count = app.outbox.len();
    mouse(&mut app, 1, 19, Up(Left));
    assert_eq!(app.outbox.len(), count);
    assert!(
        matches!(app.outbox.last(),Some((0,Request::Pointer(id,data))) if id.local=="1" && data==b"\x1b[<0;1;1m")
    );
    key(&mut app, 'q');
    mouse(&mut app, 30, 5, Down(Left));
    prefix(&mut app);
    key(&mut app, 'n');
    assert!(
        matches!(app.outbox.last(),Some((0,Request::Pointer(id,data))) if id.local=="1" && data.ends_with(b"m"))
    );
}

#[test]
fn prompt_ignores_automatic_titles_focus_order_and_rename_edits() {
    for hotkey in ['r', ',', '$', 'x', '&', 'X'] {
        let rename = matches!(hotkey, 'r' | ',' | '$');
        let mut app = tree_app(2);
        prefix(&mut app);
        key(&mut app, hotkey);
        let mut tree = sessions(2);
        for (n, c) in "continuous".chars().enumerate() {
            if rename {
                key(&mut app, c);
            }
            if n == 3 {
                tree[0].title = "renamed session".into();
                let tab = &mut tree[0].tabs[0];
                tab.title = "renamed".into();
                if let Layout::Leaf(p) = &mut tab.root {
                    p.cwd = Some("/tmp".into());
                    p.status = Agent::Working;
                    p.title = "sh".into();
                }
                tab.focused = Some(Id::new("demo", 1));
                if rename {
                    tab.root = split();
                }
                tree[0].tabs.reverse();
                app.event(0, Event::TreeVersion(99));
                app.event(0, Event::Tree(tree.clone()));
            }
        }
        assert!(!render(&mut app).contains("Cancelled"));
        if rename {
            app.input(Input::Key(KeyEvent::new(KeyCode::Enter, Mod::NONE)));
            assert!(
                matches!(app.outbox.last(),Some((0,Request::Rename(_,text) | Request::RenameTab(_,text,_))) if text=="continuous")
            );
        } else {
            key(&mut app, 'y');
            assert!(matches!(
                app.outbox.last(),
                Some((
                    0,
                    Request::Close {
                        version: Some(5),
                        ..
                    }
                ))
            ));
        }
        assert!(
            !app.outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Input(..)))
        );
    }
}

#[test]
fn cancellation_is_modal_until_explicitly_dismissed() {
    for disconnect in [false, true] {
        for hotkey in ['r', ',', '$', 'x', '&', 'X', '?', '['] {
            let mut app = tree_app(1);
            prefix(&mut app);
            key(&mut app, hotkey);
            if hotkey == 'r' {
                key(&mut app, 'a');
            }
            if disconnect {
                app.event(
                    0,
                    Event::Connection(Connection::Disconnected("offline".into())),
                );
                app.event(0, Event::Connection(Connection::Connected));
                app.event(0, Event::Tree(sessions(1)));
            } else {
                let mut changed = sessions(2);
                changed[0].id = Id::new("demo", "replacement");
                changed[0].tabs.remove(0);
                app.event(0, Event::Tree(changed));
            }
            assert!(
                render(&mut app).contains("Esc or Enter to dismiss"),
                "{hotkey}"
            );
            app.outbox.clear();
            for c in "ycontinues".chars() {
                key(&mut app, c);
            }
            app.input(Input::Paste("leak".into()));
            app.input(Input::Mouse(MouseEvent {
                column: 40,
                row: 7,
                kind: MouseEventKind::Down(MouseButton::Left),
                modifiers: Mod::NONE,
            }));
            prefix(&mut app);
            key(&mut app, 'd');
            assert!(!app.quit);
            assert!(app.outbox.is_empty(), "{hotkey}: {:?}", app.outbox);
            assert!(render(&mut app).contains("Cancelled"));
            app.input(Input::Key(KeyEvent::new(
                if disconnect {
                    KeyCode::Enter
                } else {
                    KeyCode::Esc
                },
                Mod::NONE,
            )));
            key(&mut app, 'q');
            assert!(matches!(&app.outbox[..],[(0,Request::Input(_,data))] if data==b"q"));
        }
    }
}

#[test]
fn synchronized_clusters_and_images_share_the_pending_cursor() {
    let mut s = Screen::new(size());
    live(&mut s, "abc\x1b[?20");
    live(
        &mut s,
        "26h👩‍💻x\x1b_Ga=T,q=2,f=24,s=1,v=1,c=4,r=2;/wAA\x1b\\\x1b[6n",
    );
    assert_eq!(s.line(0), "abc");
    assert_eq!(live(&mut s, "\x1b[?2026l"), b"\x1b[2;11R");
    assert_eq!(s.line(0), "abc👩‍💻x");
    let draws = s
        .graphics
        .viewport(Rect::new(0, 0, 30, 6), 0, false, (0, 0), None);
    assert_eq!(draws[0].area, Rect::new(6, 0, 4, 2));
}

#[test]
fn disconnected_tree_does_not_cover_the_connection_state() {
    let mut app = tree_app(1);
    app.event(
        0,
        Event::Connection(Connection::Disconnected("offline".into())),
    );
    assert!(render(&mut app).contains("Disconnected · offline"));
    app.event(0, Event::Connection(Connection::Connected));
    assert!(render(&mut app).contains("Loading sessions"));
    app.event(0, Event::Tree(sessions(1)));
    assert!(!render(&mut app).contains("Loading sessions"));
}

fn tty_bytes(app: &mut App, bytes: &[u8]) {
    input::Parser::default().push(bytes, |e| app.outer(e))
}
#[test]
fn incremental_tty_keys_focus_mouse_queries_and_limits() {
    use input::Outer;
    let data = "\x1b[1092:1060:97;194:2;1060:769u\x1b[1092::97;1:3u\x1b[<16;242;5m\x1b[I\x1b[O\x1b_Gi=42;OK\x1b\\\x1b[?31u\x1b[?62;22cß\x1bOA";
    let mut parser = input::Parser::default();
    let mut events = vec![];
    for b in data.bytes() {
        parser.push(&[b], |e| events.push(e))
    }
    assert_eq!(events.len(), 7);
    let Outer::Key(k) = &events[0] else { panic!() };
    assert_eq!(
        (
            k.number,
            k.shifted,
            k.base,
            k.modifiers,
            k.kind,
            k.text.as_str()
        ),
        (
            1092,
            Some('Ф'),
            Some('a'),
            193,
            KeyEventKind::Repeat,
            "Ф\u{301}"
        )
    );
    let mode = Modes {
        keyboard: 31,
        ..Default::default()
    };
    assert_eq!(k.encode(mode), b"\x1b[1092:1060:97;194:2;1060:769u");
    let Outer::Key(up) = &events[1] else { panic!() };
    assert_eq!(up.encode(mode), b"\x1b[1092::97;1:3u");
    assert!(
        matches!(&events[2],Outer::Event(Input::Mouse(m)) if m.column==241 && m.row==4 && m.modifiers==Mod::CONTROL)
    );
    assert_eq!(events[3], Outer::Event(Input::FocusGained));
    assert_eq!(events[4], Outer::Event(Input::FocusLost));
    assert!(matches!(&events[5],Outer::Key(k) if k.text=="ß"));
    assert!(matches!(&events[6],Outer::Key(k) if k.ui(true).code==KeyCode::Up));
    events.clear();
    // A malformed but complete mouse or keyboard report must not inject a
    // command. An overlong prefix or unrecognised OSC is typed text: flush
    // the limited lookahead and resume normal parsing before a terminator.
    let junk = format!("\x1b[{}u\x1b]{}", "1".repeat(100_000), "z".repeat(100_000));
    let mut bytes = Vec::new();
    for part in junk.as_bytes().chunks(113) {
        parser.push(part, |e| {
            let Outer::Key(k) = e else { panic!() };
            bytes.extend(k.encode(Modes::default()));
        });
    }
    assert_eq!(bytes.len(), junk.len());
    assert_eq!(bytes, junk.as_bytes());
    parser.push(b"\x1b[<0;0;2M\x1b[97;999u\x1b[1114112uz", |e| {
        events.push(e)
    });
    assert!(matches!(events.as_slice(),[Outer::Key(k)] if k.text=="z"));
}

#[test]
fn streamed_large_paste_stays_bracketed_and_does_not_execute_shortcuts() {
    let mut app = tree_app(1);
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"\x1b[?2004h".to_vec())),
    );
    app.outbox.clear();
    let payload = "🐈\r\n\x02d\x1b[201-".repeat(220_000);
    let wire = format!("\x1b[200~{payload}\x1b[201~");
    let mut parser = input::Parser::default();
    for chunk in wire.as_bytes().chunks(3) {
        parser.push(chunk, |e| app.outer(e))
    }
    let mut actual = vec![];
    for (_, r) in &app.outbox {
        let Request::Input(_, b) = r else { panic!() };
        assert!(b.len() <= 65536);
        std::str::from_utf8(b).unwrap();
        actual.extend_from_slice(b);
    }
    assert!(!app.quit);
    assert_eq!(
        actual,
        input::paste(
            &payload,
            Modes {
                bracketed_paste: true,
                ..Default::default()
            }
        )
    );
}
#[test]
fn russian_shortcuts_and_overlay_ownership() {
    let mut app = tree_app(1);
    app.enhanced_keyboard = true;
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"\x1b[>31u".to_vec())),
    );
    app.outbox.clear();
    // Russian Ctrl+и, ч on the physical Ctrl+B, X keys.
    tty_bytes(
        &mut app,
        b"\x1b[1080::98;5u\x1b[1080::98;1:3u\x1b[1095::120;;1095u\x1b[1095::120;1:3u",
    );
    assert!(render(&mut app).contains("Close pane?"));
    tty_bytes(
        &mut app,
        b"\x1b[121;5u\x1b[121:89;2;89u\x1b[13u\x1b[97;;97u\x1b[121;1:2;121u",
    );
    assert!(render(&mut app).contains("Close pane?"));
    tty_bytes(
        &mut app,
        b"\x1b[110;;110u\x1b[110;1:2;110u\x1b[110;1:3u\x1b[97;1:2;97u\x1b[97;1:3u",
    );
    assert!(!render(&mut app).contains("Close pane?"));
    assert!(app.outbox.is_empty());
    let press = b"\x1b[97;;97u\x1b[97;1:2;97u\x1b[97;1:3u";
    tty_bytes(&mut app, press);
    assert!(matches!(&app.outbox[..],[(0,Request::Input(_,data))] if data==press));
}
#[test]
fn prompt_counts_and_legacy_repeat_guard() {
    let mut app = tree_app(1);
    app.event(
        0,
        Event::DesktopContent([(Id::new("demo", "tab1"), 2)].into()),
    );
    app.event(0, Event::Tree(sessions(1)));
    tty_bytes(&mut app, b"\x02&");
    assert!(render(&mut app).contains("2 desktop-only"));
    app.event(0, Event::Tree(sessions(1)));
    app.outbox.clear();
    tty_bytes(&mut app, b"yyyyyyy");
    assert!(app.outbox.is_empty());
    assert!(render(&mut app).contains("review and try again"));
    tty_bytes(&mut app, b"\x02xnnnnn");
    assert!(app.outbox.is_empty());
    tty_bytes(&mut app, b"\x02?\r\r\r\r");
    assert!(app.outbox.is_empty());
    tty_bytes(&mut app, b"\x02zzzzz");
    tty_bytes(&mut app, b"a");
    assert!(matches!(&app.outbox[..],[(0,Request::Input(_,data))] if data==b"zzzza"));
}

#[test]
fn disconnected_with_other_healthy_never_quits_on_escape_or_q() {
    let mut app = App::new(
        ["demo", "healthy"]
            .map(|id| Host {
                id: id.into(),
                title: id.into(),
                capabilities: Capabilities::all(),
            })
            .to_vec(),
        'b',
        24,
    );
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, Event::Tree(sessions(1)));
    render(&mut app);
    app.event(1, Event::Connection(Connection::Connected));
    app.event(1, Event::Tree(vec![]));
    app.event(
        0,
        Event::Connection(Connection::Disconnected("gone".into())),
    );
    assert!(!render(&mut app).contains("q to quit"));
    app.input(Input::Key(KeyEvent::new(KeyCode::Esc, Mod::NONE)));
    key(&mut app, 'q');
    assert!(!app.quit);
    prefix(&mut app);
    key(&mut app, 'w');
    assert!(render(&mut app).contains("Switch"));
}

#[test]
fn visibility_restores_current_size_and_single_focus_transition() {
    let mut app = tree_app(2);
    for i in [1, 2] {
        app.event(
            0,
            Event::Terminal(Id::new("demo", i), Output::Live(b"\x1b[?1004h".to_vec())),
        );
        app.outbox.clear();
        prefix(&mut app);
        key(&mut app, 'n');
        let mut term = Terminal::new(TestBackend::new(108, 30)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
    }
    let events = app
        .outbox
        .iter()
        .filter_map(|(_, r)| {
            if let Request::FocusReport(id, on) = r {
                Some((id.local.as_str(), *on))
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    assert_eq!(events, [("2", false), ("1", true)]);
    assert!(app.outbox.iter().any(|(_,r)|matches!(r,Request::Visibility(id,Some(size)) if id.local=="1" && (size.cols,size.rows)==(82,26))));
}
#[test]
fn cluster_advance_matches_kitty_even_for_multiple_spacing_marks() {
    for (text, columns) in [
        ("हिन्दी क्षि", 4),
        ("한글", 4),
        ("😀︎", 1),
        ("🇦", 2),
        ("น้ำ", 1),
        ("ကျေးဇူးတင်ပါတယ်", 7),
        ("বাংলা ক্ষি", 4),
    ] {
        let mut s = Screen::new(size());
        for b in text.bytes() {
            s.apply(Output::Live(vec![b]));
        }
        assert_eq!(s.line(0), text);
        assert_eq!(s.cursor().unwrap().x, columns, "{text}");
    }
}

#[test]
fn legacy_projection_bounds_clusters_without_rewriting_pane_text() {
    // A standalone Hangul trailing jamo is zero width in the VT. Kitty
    // gives it its own column after a Latin letter, even through tmux.
    let text = "A\u{d7e2}\u{301}ZZ e\u{301} क्षि";
    for chunk in [1, 4, text.len()] {
        let mut app = tree_app(1);
        let pane = Id::new("demo", 1);
        for data in text.as_bytes().chunks(chunk) {
            app.event(
                0,
                Event::Terminal(pane.clone(), Output::Live(data.to_vec())),
            );
        }
        for widths in [false, true] {
            let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
            terminal
                .draw(|frame| {
                    app.draw(frame);
                    app.encode_frame(frame, widths);
                })
                .unwrap();
            let grid = terminal.backend().buffer();
            assert_eq!(grid[(26, 2)].symbol(), "Z");
            assert_eq!(grid[(27, 2)].symbol(), "Z");
            assert!(grid[(29, 2)].symbol().contains("e\u{301}"));
            if widths {
                assert!(grid[(25, 2)].symbol().contains("A\u{d7e2}\u{301}"));
                assert!(grid[(31, 2)].symbol().contains("क्षि"));
            } else {
                assert!(grid[(25, 2)].symbol().starts_with('�'));
                assert!(grid[(31, 2)].symbol().starts_with('�'));
            }
        }
        assert!(render(&mut app).contains(text));
        app.event(
            0,
            Event::Terminal(pane, Output::Live(b"\x1bc\x1b[2J\x1b[Hclean".to_vec())),
        );
        assert!(render(&mut app).contains("│clean        "));
    }
}

#[test]
fn confirmation_requires_visible_prompt_even_after_resize() {
    for action in ['x', '&', 'X', ',', 'r', '$'] {
        let mut app = tree_app(1);
        app.enhanced_keyboard = true;
        app.outbox.clear();
        prefix(&mut app);
        key(&mut app, action);
        let rename = matches!(action, ',' | 'r' | '$');
        if rename {
            key(&mut app, 'z');
        }
        let answer = |app: &mut App| {
            app.input(Input::Key(KeyEvent::new(
                if rename {
                    KeyCode::Enter
                } else {
                    KeyCode::Char('y')
                },
                Mod::NONE,
            )))
        };
        answer(&mut app);
        render(&mut app);
        for (w, h) in [(20, 4), (12, 5)] {
            app.input(Input::Resize(w, h));
            answer(&mut app);
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            term.draw(|f| app.draw(f)).unwrap();
            if !rename || h < 5 {
                answer(&mut app);
            }
        }
        assert!(!app.outbox.iter().any(|(_, r)| matches!(
            r,
            Request::Rename(..) | Request::RenameTab(..) | Request::Close { .. }
        )));
        render(&mut app);
        answer(&mut app);
        assert!(matches!(
            app.outbox.last(),
            Some((
                0,
                Request::Close { .. } | Request::Rename(..) | Request::RenameTab(..)
            ))
        ));
    }
}

#[test]
fn creation_follows_only_the_returned_id_and_preserves_input_across_navigation() {
    for action in ['C', 'c', '%'] {
        for navigate in [false, true] {
            let mut app = tree_app(1);
            prefix(&mut app);
            key(&mut app, action);
            let Some((_, Request::Create(token, _))) = app.outbox.last() else {
                panic!()
            };
            let token = *token;
            tty_bytes(&mut app, b"a\x1b[200~pasted\x1b[201~\r");
            assert!(input_bytes(&app, 1).is_empty());
            if navigate {
                tty_bytes(&mut app, b"\x021");
            }
            let mut next = sessions(1);
            match action {
                'C' => {
                    let mut extra = sessions(2).remove(0);
                    extra.id = Id::new("demo", "extra");
                    extra.tabs.remove(0);
                    next.push(extra);
                }
                'c' => next = sessions(2),
                _ => next[0].tabs[0].root = split(),
            }
            app.event(0, Event::Tree(next));
            render(&mut app);
            key(&mut app, 'q');
            assert!(input_bytes(&app, 2).is_empty());
            assert_eq!(app.focused_id(), Some(&Id::new("demo", 1)));
            app.event(0, Event::Created(token, Ok(Id::new("demo", 2))));
            render(&mut app);
            let navigate = navigate && action == 'c';
            assert_eq!(
                input_bytes(&app, 2),
                if navigate {
                    b"apasted\r".as_slice()
                } else {
                    b"apasted\rq"
                }
            );
            key(&mut app, 'b');
            let expected = if navigate { "1" } else { "2" };
            assert!(
                matches!(app.outbox.last(),Some((0,Request::Input(id,_))) if id.local==expected),
                "{action}"
            );
        }
    }
}

#[test]
fn paused_copy_survives_history_reflow_and_live_eviction() {
    let mut app = tree_app(1);
    let emit = |app: &mut App, text: &str| {
        app.event(
            0,
            Event::Terminal(Id::new("demo", 1), Output::Live(text.as_bytes().to_owned())),
        )
    };
    emit(
        &mut app,
        &format!(
            "{}\r\nsecond\r\nthird\r\n{}",
            "x".repeat(60),
            "tail\r\n".repeat(50)
        ),
    );
    prefix(&mut app);
    key(&mut app, '[');
    for k in ['g', 'V', 'j', 'j'] {
        key(&mut app, k)
    }
    emit(&mut app, &"added\r\n".repeat(7));
    app.event(0, Event::Size(Id::new("demo", 1), Size::new(28, 5)));
    assert!(render(&mut app).contains("third"));
    key(&mut app, 'y');
    let copied = STANDARD.decode(app.clipboard.take().unwrap()).unwrap();
    assert_eq!(
        String::from_utf8(copied).unwrap(),
        format!("{}\nsecond\nthird", "x".repeat(60))
    );
    prefix(&mut app);
    key(&mut app, '[');
    for k in ['g', 'V', 'j', 'j', 'j'] {
        key(&mut app, k)
    }
    emit(&mut app, &"new\r\n".repeat(5100));
    assert!(render(&mut app).contains("paused"));
    key(&mut app, 'y');
    let copied = STANDARD.decode(app.clipboard.take().unwrap()).unwrap();
    assert_eq!(
        String::from_utf8(copied).unwrap(),
        format!("{}\nsecond", "x".repeat(60))
    );
}

#[test]
fn palette_is_outer_default_with_ordered_pane_overrides() {
    let mut palette = corral::terminal::Palette::default();
    palette.record(b"4;1;rgb:1234/5678/9abc").unwrap();
    palette.record(b"10;rgb:a/b/c").unwrap();
    assert!(palette.record(b"11;rgb:ff/ff/ff;bad").is_none());
    let mut first = Screen::with_palette(size(), palette.clone());
    let mut other = Screen::with_palette(size(), palette);
    let query = "\x1b]4;1;?\x07";
    let default = b"\x1b]4;1;rgb:1212/5656/9a9a\x07";
    assert_eq!(
        live(&mut first, "\x1b]10;?\x07"),
        b"\x1b]10;rgb:aaaa/bbbb/cccc\x07"
    );
    let combined = live(&mut first, &format!("{query}\x1b]4;1;#aabbcc\x07{query}"));
    assert_eq!(
        combined,
        [&default[..], b"\x1b]4;1;rgb:aaaa/bbbb/cccc\x07"].concat()
    );
    assert_eq!(live(&mut other, query), default);
    first.apply(Output::Reset(size()));
    assert_eq!(live(&mut first, query), default);
}

#[test]
fn dec_screen_reverse_and_soft_reset() {
    use ratatui::style::Modifier;
    let mut s = Screen::new(size());
    let response = live(
        &mut s,
        "A\x1b[31;7mB\x1b[?1;5;1002;1004;1006;2004h\x1b[?7;25l\x1b[?5$p",
    );
    assert_eq!(response, b"\x1b[?5;1$y");
    let inverse = |s: &Screen, x| {
        s.cell(x, 0, false)
            .style
            .add_modifier
            .contains(Modifier::REVERSED)
    };
    assert!(inverse(&s, 0) && !inverse(&s, 1) && inverse(&s, 2));
    assert_eq!(live(&mut s, "\x1b[!pC\x1b[?5$p"), b"\x1b[?5;2$y");
    assert_eq!(s.line(0), "ABC");
    assert!(!inverse(&s, 0) && inverse(&s, 1) && !inverse(&s, 2));
    assert_eq!(s.cell(2, 0, false).style.fg, Some(Color::Reset));
    let m = s.modes();
    assert!(
        !m.application_cursor
            && !m.bracketed_paste
            && !m.focus
            && !m.sgr_mouse
            && m.mouse == Mouse::Off
    );
    assert!(s.cursor().is_some());
}

#[test]
fn hyperlink_is_encoded_per_cell_with_no_untrusted_parameters() {
    let mut app = tree_app(1);
    let good = "https://example.org/docs#section";
    let mut text = String::new();
    for link in [
        good,
        "file:///etc/passwd",
        "javascript:foo",
        "https://u@example.org",
        "https://x/\u{202e}",
        "https://x/ bad",
        &format!("https://x/{}", "a".repeat(2100)),
    ] {
        text.push_str(&format!("\x1b]8;id=untrusted;{link}\x1b\\A\x1b]8;;\x1b\\"));
    }
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(text.into_bytes())),
    );
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| {
        app.draw(f);
        app.encode_frame(f, false);
        assert_eq!(
            f.buffer_mut()[(25, 2)].symbol(),
            format!("\x1b]8;;{good}\x1b\\A\x1b]8;;\x1b\\")
        );
        for x in 26..32 {
            assert_eq!(f.buffer_mut()[(x, 2)].symbol(), "A");
        }
    })
    .unwrap();
}

#[test]
fn reflow_preserves_partial_logical_line() {
    let mut app = tree_app(1);
    let id = Id::new("demo", 1);
    app.event(0, Event::Size(id.clone(), Size::new(6, 5)));
    app.event(
        0,
        Event::Terminal(id.clone(), Output::Live(b"111111222222333333".to_vec())),
    );
    prefix(&mut app);
    key(&mut app, '[');
    for c in ['g', 'j', ' ', '$'] {
        key(&mut app, c);
    }
    for width in [12, 4, 20] {
        app.event(0, Event::Size(id.clone(), Size::new(width, 5)));
        render(&mut app);
    }
    key(&mut app, 'y');
    assert_eq!(
        STANDARD.decode(app.clipboard.take().unwrap()).unwrap(),
        b"222222"
    );
}

#[test]
fn switcher_preserves_query_and_target_when_active_server_drops() {
    let mut app = App::new(
        ["first", "demo"]
            .map(|id| Host {
                id: id.into(),
                title: id.into(),
                capabilities: Capabilities::all(),
            })
            .to_vec(),
        'b',
        24,
    );
    for i in 0..2 {
        app.event(i, Event::Connection(Connection::Connected));
    }
    app.event(0, Event::Tree(vec![]));
    app.event(1, Event::Tree(sessions(2)));
    render(&mut app);
    prefix(&mut app);
    key(&mut app, 'w');
    for c in "demo".chars() {
        key(&mut app, c)
    }
    app.input(Input::Key(KeyEvent::new(KeyCode::Down, Mod::NONE)));
    assert!(render(&mut app).contains("› demo"));
    app.event(
        1,
        Event::Connection(Connection::Disconnected("down".into())),
    );
    assert!(render(&mut app).contains("› demo"));
    assert!(!render(&mut app).contains(" / shell2"));
    app.event(1, Event::Connection(Connection::Connected));
    app.event(1, Event::Tree(sessions(2)));
    assert!(render(&mut app).contains(" / shell2"));
}

#[test]
fn clear_does_not_scroll_and_grow_follows_bottom_cursor() {
    let mut screen = Screen::new(Size::new(24, 3));
    live(
        &mut screen,
        "history\r\nold\r\nold\r\nold\x1b[H\x1b[2Jprompt",
    );
    screen.resize(Size::new(24, 8));
    assert_eq!(screen.cursor().unwrap().y, 0);
    assert_eq!(screen.line(0), "prompt");
    screen.scroll(50);
    assert_eq!(screen.offset(), 1);
    assert_eq!(screen.line(0), "history");
    screen.bottom();
    live(&mut screen, "\x1b[2;1Hnext\x1b[1J");
    assert_eq!(screen.line(0), "");
    live(&mut screen, "\x1b[Hnew\x1b[?1049h\x1b[Halt");
    screen.resize(Size::new(24, 10));
    assert_eq!(screen.line(0), "alt");
    live(&mut screen, "\x1b[?1049l");
    assert_eq!(screen.line(0), "new");
    live(&mut screen, "\x1b[10;1Hbottom");
    screen.resize(Size::new(24, 11));
    assert_eq!(screen.line(0), "history");
    assert_eq!(screen.line(10), "bottom");
    live(&mut screen, "\x1b[H\x1b[2J\x1b[3J");
    screen.scroll(100);
    assert_eq!(screen.offset(), 0);
}

fn input_bytes(app: &App, id: u8) -> Vec<u8> {
    app.outbox
        .iter()
        .filter_map(|(_, req)| match req {
            Request::Input(dest, data) if *dest == Id::new("demo", id) => Some(data.as_slice()),
            _ => None,
        })
        .flatten()
        .copied()
        .collect()
}
fn draw_without_ack(app: &mut App) {
    let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
}
#[test]
fn one_read_switches_wait_for_each_destinations_replayed_modes() {
    let mut app = tree_app(2);
    app.outbox.clear();
    tty_bytes(
        &mut app,
        b"\x02n\x1b[A\x1b[200~test\x1b[201~\x02pfirst\x02nsecond",
    );
    assert!(app.waiting_for_input());
    draw_without_ack(&mut app);
    let dest = Id::new("demo", 2);
    assert_eq!(app.focused_id(), Some(&dest));
    assert_eq!(input_bytes(&app, 1), b"first");
    app.event(0, Event::Terminal(dest.clone(), Output::Reset(size())));
    app.event(
        0,
        Event::Terminal(
            dest.clone(),
            Output::Replay(b"\x1b[?1h\x1b[?2004h".to_vec()),
        ),
    );
    assert!(input_bytes(&app, 2).is_empty());
    app.event(0, Event::Attached(dest, Ok(())));
    assert!(!app.waiting_for_input());
    assert_eq!(input_bytes(&app, 1), b"first");
    assert_eq!(input_bytes(&app, 2), b"\x1bOA\x1b[200~test\x1b[201~second");
}

#[test]
fn failed_or_replaced_attachment_never_retargets_input() {
    for replaced in [false, true] {
        let mut app = tree_app(2);
        app.outbox.clear();
        tty_bytes(&mut app, b"\x02nsecret");
        draw_without_ack(&mut app);
        assert!(app.waiting_for_input());
        let dest = Id::new("demo", 2);
        if replaced {
            let mut tree = sessions(2);
            let Layout::Leaf(p) = &mut tree[0].tabs[1].root else {
                unreachable!()
            };
            p.id.incarnation = Some((3, Some(34)));
            app.event(0, Event::Tree(tree));
            app.event(0, Event::Attached(dest, Ok(())));
        } else {
            app.event(0, Event::Attached(dest, Err("denied".into())));
        }
        assert!(!app.waiting_for_input());
        assert!(render(&mut app).contains("not sent"));
        assert!(
            !app.outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Input(..)))
        );
    }
}

#[test]
fn legacy_guards_preserve_fresh_keys_and_held_pane_press_gets_only_release() {
    let mut app = tree_app(1);
    app.outbox.clear();
    tty_bytes(&mut app, b"\x02lls -d /tmp\r\x02oopen\r\x02?qqquit\r");
    // Two immediate copies of the closing q constitute one held run.
    assert_eq!(input_bytes(&app, 1), b"ls -d /tmp\ropen\ruit\r");
    app.outbox.clear();
    tty_bytes(&mut app, b"\x02?qquit\r\x02xnn");
    std::thread::sleep(std::time::Duration::from_millis(90));
    app.tick();
    assert_eq!(input_bytes(&app, 1), b"quit\rn");
    app.enhanced_keyboard = true;
    app.outbox.clear();
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"\x1b[=31u".to_vec())),
    );
    tty_bytes(
        &mut app,
        b"\x1b[97;;97u\x02,\x1b[97;1:2;97u\x1b[97;1:2;97u\x1b[97;1:3u",
    );
    assert!(render(&mut app).contains("Rename"));
    assert_eq!(input_bytes(&app, 1), b"\x1b[97;;97u\x1b[97;1:3u");
}

#[test]
fn late_palette_replies_update_adapter_and_existing_emulator() {
    let mut app = tree_app(1);
    let (tx, rx) = tokio::sync::watch::channel(Palette::default());
    app.palette_tx = Some(tx);
    app.outbox.clear();
    let mut parser = input::Parser::default();
    for b in b"\x1b]4;7;rgb:1111/2222/3333\x1b\\\x1b]10;rgb:ab/cd/ef\x07" {
        parser.push(&[*b], |e| app.outer(e));
    }
    assert_eq!(rx.borrow().rgb(7), Some([17, 34, 51]));
    assert_eq!(rx.borrow().rgb(256), Some([171, 205, 239]));
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(b"\x1b]10;?\x07".to_vec())),
    );
    assert!(
        matches!(&app.outbox[..],[(0,Request::AutomaticInput(_,data))] if String::from_utf8_lossy(data).contains("abab/cdcd/efef"))
    );
}

fn incarnation(exited: bool, stamp: u64) -> Vec<Session> {
    let mut tree = sessions(2);
    let Layout::Leaf(p) = &mut tree[0].tabs[1].root else {
        unreachable!()
    };
    p.id.exited = exited;
    p.id.incarnation = (!exited).then_some((stamp, None));
    tree
}
#[test]
fn frozen_exit_preserves_zoom_copy_and_cancels_prompts_for_all_targets() {
    let divided = |exited, stamp| {
        let mut tree = incarnation(exited, stamp);
        let tab = &mut tree[0].tabs[1];
        tab.root = Layout::Split {
            id: Id::new("demo", "divider"),
            axis: Axis::Columns,
            ratio: 500,
            first: Box::new(tab.root.clone()),
            second: Box::new(pane(4)),
        };
        tree
    };
    for modal in *b"[x&Xr,$" {
        let mut app = tree_app(2);
        app.event(0, Event::Tree(divided(false, 1)));
        tty_bytes(&mut app, b"\x02n\x02z");
        render(&mut app);
        let live = app.focused_id().unwrap().clone();
        app.event(
            0,
            Event::Terminal(live.clone(), Output::Live(b"last output".to_vec())),
        );
        tty_bytes(&mut app, &[2, modal]);
        render(&mut app);
        app.outbox.clear();
        app.event(0, Event::Tree(divided(true, 1)));
        assert!(app.focused_id().unwrap().exited);
        assert_eq!(app.focused_id().unwrap().local, "2");
        if modal == b'[' {
            assert!(render(&mut app).contains("COPY"));
            tty_bytes(&mut app, b"q");
        } else {
            assert!(render(&mut app).contains("Esc or Enter to dismiss"));
            tty_bytes(&mut app, b"\r");
        }
        let view = render(&mut app);
        assert!(view.contains("last output") && view.contains("ZOOM"));
        assert!(app.cursor.is_none());
        tty_bytes(&mut app, b"a\x1b[200~paste\x1b[201~");
        assert!(render(&mut app).contains("Program has ended"));
        assert!(!app.waiting_for_input());
        tty_bytes(&mut app, &[2, modal]);
        render(&mut app);
        app.event(0, Event::Tree(divided(false, 2)));
        let view = render(&mut app);
        assert!(view.contains("Esc or Enter to dismiss"), "{modal}");
        assert!(!view.contains("last output"));
        assert!(!app.outbox.iter().any(|(_, r)| matches!(
            r,
            Request::Input(..)
                | Request::Close { .. }
                | Request::Rename(..)
                | Request::RenameTab(..)
        )));
    }
}
#[test]
fn empty_protected_session_and_exited_tab_respect_target_limits() {
    for n in [0, 1] {
        let mut app = tree_app(n);
        app.event(
            0,
            Event::Limits(
                [(
                    Id::new("demo", "session"),
                    Capabilities::all() - Capabilities::CLOSE_SESSION,
                )]
                .into(),
            ),
        );
        tty_bytes(&mut app, b"\x02X");
        let view = render(&mut app);
        assert!(view.contains("Cannot close") && !view.contains("Close session?"));
    }
    let mut app = tree_app(2);
    app.event(0, Event::Tree(incarnation(true, 1)));
    tty_bytes(&mut app, b"\x02n\x02&");
    assert!(render(&mut app).contains("Close tab?"));
    app.event(
        0,
        Event::Limits(
            [(
                app.focused_id().unwrap().clone(),
                Capabilities::all() - Capabilities::CLOSE_TAB,
            )]
            .into(),
        ),
    );
    assert!(render(&mut app).contains("Close no longer available"));
    tty_bytes(&mut app, b"y");
    assert!(
        !app.outbox
            .iter()
            .any(|(_, r)| matches!(r, Request::Close { .. }))
    );
}

#[test]
fn placement_refresh_never_deletes_live_images() {
    let mut screen = Screen::new(size());
    live(
        &mut screen,
        "\x1b_Ga=T,i=5,p=1,c=2,r=1,s=1,v=1,f=24,C=1;/wAA\x1b\\",
    );
    let mut painter = Painter::default();
    let mut out = vec![];
    for y in [1, 3] {
        let draws = screen.graphics.visible(Rect::new(0, y, 24, 6), 0, false);
        out.clear();
        painter.update(&mut out, draws).unwrap();
        let commands = String::from_utf8_lossy(&out);
        assert!(commands.contains("a=p,") && !commands.contains("a=d,"));
        assert_eq!(commands.contains("a=t,"), y == 1);
    }
}

#[test]
fn a_space_after_autowrap_preserves_the_following_line() {
    for width in [6, 13] {
        let mut s = Screen::new(Size::new(10, 7));
        live(&mut s, "0123456789 \r\nadj\x1b[H");
        s.resize(Size::new(width, 7));
        assert_eq!(s.line(if width == 6 { 2 } else { 1 }), "adj");
    }
}
#[test]
fn erased_continuations_reflow_as_zero_cells_in_both_directions() {
    for erase in ["\x1b[0J", "\x1b[2K"] {
        for width in [6, 13] {
            let mut s = Screen::new(Size::new(10, 7));
            live(
                &mut s,
                &format!("0123456789tail\x1b[2;1H{erase}\x1b[4;1HMARK\x1b[7;1H#\x1b[H"),
            );
            assert_eq!(s.line(3), "MARK");
            s.resize(Size::new(width, 7));
            assert_eq!(s.line(0), if width == 6 { "012345" } else { "0123456789" });
            assert_eq!(s.line(if width == 6 { 2 } else { 1 }), "MARK");
            s.scroll(7);
            assert_eq!(s.offset(), 0);
        }
        let mut s = Screen::new(Size::new(10, 7));
        live(
            &mut s,
            &format!("0123456789tail\x1b[2;1H{erase}\x1b[3;1Hadj\x1b[H"),
        );
        s.resize(Size::new(16, 7));
        assert_eq!(s.line(0), "0123456789adj");
    }
}
#[test]
fn cursor_can_rejoin_previous_wrapped_history_line() {
    let mut screen = Screen::new(Size::new(10, 4));
    live(&mut screen, "0123456789\r\nMARK\x1b[4;1H#\x1b[H");
    screen.resize(Size::new(6, 4));
    assert_eq!(screen.line(0), "6789");
    screen.resize(Size::new(10, 4));
    assert_eq!(screen.line(0), "0123456789");
    assert_eq!(screen.line(1), "MARK");
    assert_eq!(screen.cursor().unwrap().x, 6);
}

#[test]
fn creation_burst_replies_can_arrive_in_any_order_and_never_select_a_guest() {
    for order in [[1, 2], [2, 1]] {
        let mut app = tree_app(1);
        app.outbox.clear();
        tty_bytes(&mut app, b"old\x02cA\x02cB");
        assert_eq!(input_bytes(&app, 1), b"old");
        app.event(0, Event::Tree(sessions(2)));
        app.event(0, Event::Created(99, Ok(Id::new("demo", 2))));
        assert_eq!(app.focused_id(), Some(&Id::new("demo", 1)));
        app.event(0, Event::Tree(sessions(4)));
        for token in order {
            app.event(0, Event::Created(token, Ok(Id::new("demo", token + 2))));
        }
        assert_eq!(app.focused_id(), Some(&Id::new("demo", 4)));
        draw_without_ack(&mut app);
        assert!(input_bytes(&app, 3).is_empty());
        assert!(input_bytes(&app, 4).is_empty());
        for pane in [4, 3] {
            app.event(0, Event::Attached(Id::new("demo", pane), Ok(())));
        }
        assert_eq!(input_bytes(&app, 2), b"");
        assert_eq!(input_bytes(&app, 3), b"A");
        assert_eq!(input_bytes(&app, 4), b"B");
        tty_bytes(&mut app, b"\x02csecret");
        app.event(0, Event::Created(3, Err("denied".into())));
        assert!(render(&mut app).contains("input not sent"));
        assert_eq!(input_bytes(&app, 4), b"B");
    }
}
#[test]
fn stale_pane_blocks_input_until_recovery_and_does_not_freeze_its_sibling() {
    let mut app = tree_app(1);
    let mut tree = sessions(1);
    tree[0].tabs[0].root = split();
    app.event(0, Event::Tree(tree));
    render(&mut app);
    let id = Id::new("demo", 1);
    app.event(
        0,
        Event::Terminal(id.clone(), Output::Live(b"last frame\x1b[?1004h".to_vec())),
    );
    app.outbox.clear();
    app.event(0, Event::Stale(id.clone(), Some("stream lost".into())));
    tty_bytes(&mut app, b"secret\x1b[200~bad\x1b[201~\x1b[I");
    let frame = render(&mut app);
    assert!(
        frame.contains("STALE") && frame.contains("last frame") && frame.contains("input not sent"),
        "{frame}"
    );
    assert!(app.cursor.is_none() && app.outbox.is_empty());
    tty_bytes(&mut app, b"\x02oOK\x02o");
    assert_eq!(input_bytes(&app, 2), b"OK");
    app.event(0, Event::Stale(id, None));
    tty_bytes(&mut app, b"new");
    assert_eq!(input_bytes(&app, 1), b"new");
}
#[test]
fn only_confirmed_open_pastes_are_repaired_for_the_exact_incarnation() {
    for (ack, closed, stamp) in [
        (true, false, 1),
        (false, false, 1),
        (true, true, 1),
        (true, false, 2),
    ] {
        let mut app = tree_app(1);
        app.event(0, Event::Tree(incarnation(false, 1)));
        tty_bytes(&mut app, b"\x02n");
        render(&mut app);
        let id = app.focused_id().unwrap().clone();
        app.event(
            0,
            Event::Terminal(id.clone(), Output::Live(b"\x1b[?2004h".to_vec())),
        );
        app.outbox.clear();
        key(&mut app, 'a');
        app.outer(input::Outer::PasteStart);
        app.outer(input::Outer::Paste("BODY".into()));
        assert!(matches!(&app.outbox[1].1,Request::Input(_,b) if b==b"\x1b[200~"));
        if ack {
            app.event(0, Event::PasteBoundary(id.clone(), true));
        }
        if closed {
            app.outer(input::Outer::PasteEnd);
            app.event(0, Event::PasteBoundary(id.clone(), false));
        }
        app.outbox.clear();
        app.event(0, Event::Connection(Connection::Reconnecting));
        app.event(0, Event::Connection(Connection::Connected));
        app.event(0, Event::Tree(incarnation(false, stamp)));
        if !closed {
            app.outer(input::Outer::Paste("TAIL".into()));
            app.outer(input::Outer::PasteEnd);
        }
        key(&mut app, 'z');
        let frame = render(&mut app);
        if !ack && stamp == 1 {
            assert!(frame.contains("Paste may be unfinished"));
            assert!(
                !app.outbox
                    .iter()
                    .any(|(_, r)| matches!(r, Request::Input(..)))
            );
            tty_bytes(&mut app, b"\x02?");
            assert!(render(&mut app).contains("Close unfinished paste"));
            tty_bytes(&mut app, b"q\x02]z");
        } else if stamp != 1 {
            assert!(frame.contains("discarded"));
        } else if !closed {
            assert!(frame.contains("incomplete"));
        }
        let bytes: Vec<_> = app
            .outbox
            .iter()
            .filter_map(|(_, r)| {
                if let Request::Input(_, b) = r {
                    Some(b.as_slice())
                } else {
                    None
                }
            })
            .collect();
        if stamp != 1 {
            assert!(bytes.is_empty());
        } else if !closed && stamp == 1 {
            assert_eq!(bytes, vec![b"\x1b[201~".as_slice(), b"z"]);
        } else {
            assert_eq!(bytes, vec![b"z"]);
        }
    }
}
#[test]
fn per_divider_permissions_override_the_focused_pane() {
    for allowed in [false, true] {
        let mut app = tree_app(1);
        let mut tree = sessions(1);
        tree[0].tabs[0].root = split();
        app.event(0, Event::Tree(tree));
        app.event(
            0,
            Event::Limits(
                [(
                    Id::new("demo", if allowed { 1 } else { 3 }),
                    Capabilities::all() - Capabilities::DIVIDER,
                )]
                .into(),
            ),
        );
        render(&mut app);
        app.outbox.clear();
        for (column, kind) in [
            (62, MouseEventKind::Down(MouseButton::Left)),
            (73, MouseEventKind::Drag(MouseButton::Left)),
        ] {
            app.input(Input::Mouse(MouseEvent {
                column,
                row: 3,
                kind,
                modifiers: Mod::NONE,
            }));
        }
        assert_eq!(
            app.outbox
                .iter()
                .any(|(_, r)| matches!(r,Request::Divider(id,_) if id.local=="3")),
            allowed
        );
        assert_eq!(
            render(&mut app).contains("Cannot resize · fixed divider"),
            !allowed
        );
    }
}

#[test]
fn protected_pane_explains_refused_commands() {
    for (key, action) in [
        (b'x', "close"),
        (b'&', "close"),
        (b'X', "close"),
        (b'r', "rename"),
        (b',', "rename"),
        (b'$', "rename"),
        (b'%', "split"),
        (b'"', "split"),
        (b'c', "create tab"),
    ] {
        let mut app = tree_app(1);
        let id = app.focused_id().unwrap().clone();
        app.event(
            0,
            Event::Limits(
                [(
                    id,
                    Capabilities::INPUT | Capabilities::RESIZE | Capabilities::FOCUS,
                )]
                .into(),
            ),
        );
        app.outbox.clear();
        tty_bytes(&mut app, &[2, key]);
        let view = render(&mut app);
        assert!(
            view.contains(&format!("Cannot {action} · unsupported desktop content")),
            "{view}"
        );
        assert!(!app.outbox.iter().any(|(_, r)| matches!(
            r,
            Request::Create(..)
                | Request::Close { .. }
                | Request::Rename(..)
                | Request::RenameTab(..)
        )));
    }
}

#[test]
fn rapid_escape_keys_never_lock_the_terminal() {
    let mut app = tree_app(1);
    for ch in b"P]_^X[O" {
        app.outbox.clear();
        let bytes = [b"\x1b".as_slice(), &[*ch], b"iabcvisible"].concat();
        tty_bytes(&mut app, &bytes);
        assert_eq!(input_bytes(&app, 1), bytes);
    }
    let mut candidates = [
        b"\x1b[".as_slice(),
        b"\x1bO",
        b"\x1b]10;rgb:ff/",
        b"\x1b_Gi=7",
        b"\x1b[1;2",
    ]
    .map(|data| {
        let mut parser = input::Parser::default();
        parser.push(data, |_| panic!("premature dispatch"));
        (data, parser)
    });
    std::thread::sleep(std::time::Duration::from_millis(125));
    for (data, p) in &mut candidates {
        app.outbox.clear();
        p.expire(|e| app.outer(e));
        p.push(b"k", |e| app.outer(e));
        assert_eq!(input_bytes(&app, 1), [&data[..], b"k"].concat());
    }
}
#[test]
fn directional_focus_requires_overlap_with_current_pane() {
    let mut app = tree_app(1);
    let mut tree = sessions(1);
    tree[0].tabs[0].root = Layout::Split {
        id: Id::new("demo", "outer"),
        axis: Axis::Columns,
        ratio: 500,
        first: Box::new(Layout::Split {
            id: Id::new("demo", "inner"),
            axis: Axis::Rows,
            ratio: 500,
            first: Box::new(pane(1)),
            second: Box::new(pane(2)),
        }),
        second: Box::new(pane(3)),
    };
    app.event(0, Event::Tree(tree));
    render(&mut app);
    tty_bytes(&mut app, b"\x02l\x02k\x02j");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 3)));
    tty_bytes(&mut app, b"\x02h\x02j");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
}

#[test]
fn autocomplete_and_rename_treat_pasted_and_typed_unicode_equally() {
    let mut app = tree_app(3);
    tty_bytes(&mut app, b"\x02w");
    render(&mut app);
    tty_bytes(&mut app, b"\x1b[B\x1b[200~shell3\x1b[201~\r");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 3)));
    render(&mut app);
    tty_bytes(&mut app, b"\x02,");
    render(&mut app);
    app.input(Input::Paste("東".repeat(70)));
    tty_bytes(&mut app, b"ABC");
    assert!(render(&mut app).contains("ABC"));
    app.input(Input::Paste("東".repeat(137)));
    assert!(!render(&mut app).contains("character limit"));
    tty_bytes(&mut app, b"\r");
    assert!(
        matches!(app.outbox.last(),Some((_,Request::RenameTab(_,s,_))) if s.chars().count()==210 && s.contains("ABC"))
    );
}
#[test]
fn autowrap_rotates_placements_with_full_history_alt_and_margins() {
    for setup in ["", "\x1b[?1049h", "\x1b[3;12r"] {
        let mut s = Screen::new(Size::new(80, 12));
        live(&mut s, &"row\r\n".repeat(5200));
        live(&mut s, setup);
        live(
            &mut s,
            "\x1b[2J\x1b[10;4H\x1b_Ga=T,i=9,f=24,s=1,v=1,c=8,r=2,C=1;/wAA\x1b\\\x1b[10;16HANCHOR\x1b[12;1H",
        );
        live(&mut s, &format!("{}END", "x".repeat(400)));
        assert!(s.line(4).contains("ANCHOR"), "{setup}");
        let draw = s
            .graphics
            .visible(Rect::new(0, 0, 80, 12), 0, s.modes().alternate);
        assert_eq!(draw[0].area.y, 4, "{setup}");
    }
}
#[test]
fn budget_discards_the_oldest_offscreen_image_before_a_visible_one() {
    let mut g = Graphics::default();
    let mut command = |data: &str| g.command(data.as_bytes(), (0, 0), size(), false).reply;
    command("a=T,i=1,f=24,s=1,v=1,C=1;/wAA");
    for id in 2..=129 {
        assert!(command(&format!("a=t,i={id},f=24,s=1,v=1;/wAA")).ends_with(b";OK\x1b\\"));
    }
    assert!(command("a=p,i=1").ends_with(b";OK\x1b\\"));
    assert!(
        String::from_utf8(command("a=p,i=2"))
            .unwrap()
            .contains("ENOENT")
    );
    assert!(command("a=p,i=129").ends_with(b";OK\x1b\\"));
}

#[test]
fn late_graphics_reply_accepts_only_the_probe_and_never_reaches_the_pty() {
    let mut app = tree_app(1);
    app.outbox.clear();
    for response in [
        "\x1b_Gi=1;OK\x1b\\",
        "\x1b_Gi=4288711;ERROR\x1b\\",
        "\x1b_Gi=4288711;OK\x1b\\",
    ] {
        let mut parser = input::Parser::default();
        assert!(!app.kitty);
        for b in response.bytes() {
            parser.push(&[b], |event| app.outer(event));
        }
    }
    assert!(app.kitty);
    assert!(input_bytes(&app, 1).is_empty());
}

#[test]
fn creation_queue_overflow_discards_the_entire_command_including_return() {
    let mut app = tree_app(1);
    app.outbox.clear();
    tty_bytes(&mut app, b"\x02cstart");
    app.outer(input::Outer::PasteStart);
    app.outer(input::Outer::Paste("x".repeat(4 << 20)));
    app.outer(input::Outer::PasteEnd);
    tty_bytes(&mut app, b"end\r");
    app.event(0, Event::Tree(sessions(2)));
    app.event(0, Event::Created(1, Ok(Id::new("demo", 2))));
    render(&mut app);
    assert!(render(&mut app).contains("queue full"));
    assert!(input_bytes(&app, 1).is_empty() && input_bytes(&app, 2).is_empty());
    tty_bytes(&mut app, b"next");
    assert_eq!(input_bytes(&app, 2), b"next");
}

#[test]
fn outer_layer_is_independent_of_pane_deletion_and_presentation() {
    let mut out = Vec::new();
    corral::graphics::enable_layer(&mut out).unwrap();
    let command = std::str::from_utf8(&out).unwrap();
    assert!(command.starts_with("\x1b7\x1b[H\x1b_Ga=T,"));
    assert!(command.ends_with("C=1,q=2;AAAAAA==\x1b\\\x1b8"));
    let id: u32 = command
        .split_once("i=")
        .unwrap()
        .1
        .split(',')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    let mut screen = Screen::new(size());
    live(
        &mut screen,
        &format!("\x1b_Ga=T,i={id},p=1,s=1,v=1,f=24,C=1;/wAA\x1b\\"),
    );
    let rect = Rect::new(0, 0, 10, 5);
    let visible = screen.graphics.visible(rect, 0, false);
    assert_eq!(visible.len(), 1);
    assert_ne!(visible[0].image_id(), id);
    let mut painter = Painter::default();
    out.clear();
    painter.update(&mut out, visible).unwrap();
    live(&mut screen, "\x1b_Ga=d,d=A,q=2\x1b\\");
    painter
        .update(&mut out, screen.graphics.visible(rect, 0, false))
        .unwrap();
    assert!(
        !String::from_utf8(out)
            .unwrap()
            .contains(&format!("i={id},"))
    );
    let mut cleanup = Vec::new();
    corral::graphics::disable_layer(&mut cleanup).unwrap();
    assert_eq!(
        cleanup,
        format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\").as_bytes()
    );
}

#[test]
fn renderer_identity_is_separate_from_graphics_and_limited_to_the_probe() {
    for (reply, kitty) in [
        (b"\x1bP>|kitty(0.48.2)\x1b\\".as_slice(), true),
        (b"\x1bP>|another terminal\x1b\\", false),
        (b"\x1b[?62;52;c", false),
    ] {
        let mut app = tree_app(1);
        app.outbox.clear();
        let mut parser = input::Parser::default();
        parser.expect_version();
        for b in reply {
            parser.push(&[*b], |e| app.outer(e));
        }
        assert_eq!(app.native_kitty, kitty);
        assert!(!app.kitty);
        parser.push(b"\x1b_Gi=4288711;OK\x1b\\\x1bP", |e| app.outer(e));
        assert!(app.kitty);
        assert_eq!(input_bytes(&app, 1), b"\x1bP");
    }
}

#[test]
fn narrow_projects_all_cursor_positions_before_scrolling_the_used_page() {
    // Every fill height and every cell of a small page, including the
    // first column after the new margin and text below the cursor.
    for used in 0..=6 {
        for y in 0..6 {
            for x in 0..10 {
                let mut s = Screen::new(Size::new(10, 6));
                let rows = (0..used)
                    .map(|i| char::from(b'A' + i as u8).to_string().repeat(8))
                    .collect::<Vec<_>>();
                live(
                    &mut s,
                    &format!("{}\x1b[{};{}H", rows.join("\r\n"), y + 1, x + 1),
                );
                s.resize(Size::new(5, 6));
                let projected = y + y.min(used) + x / 5;
                let height = (used * 2).max(projected + 1);
                let shift = (height - 6i32).max(0);
                let (col, row) = if projected < shift {
                    (0, 0)
                } else {
                    (x % 5, projected - shift)
                };
                let c = s.cursor().unwrap();
                assert_eq!(
                    (i32::from(c.x), i32::from(c.y)),
                    (col, row),
                    "{used} {x} {y}"
                );
                assert_eq!(
                    live(&mut s, "\x1b[6n"),
                    format!("\x1b[{};{}R", row + 1, col + 1).as_bytes()
                );
                let lines = rows
                    .iter()
                    .flat_map(|r| [&r[..5], &r[5..]])
                    .skip(shift as usize);
                for (r, line) in lines.enumerate() {
                    assert_eq!(s.line(r as u16), line);
                }
            }
        }
    }
}

#[test]
fn invalid_utf8_maximal_subparts_survive_every_pty_cut() {
    let mut bytes = vec![];
    for b in 0x80..=0xff {
        bytes.extend([b, b'|']);
    }
    bytes.extend_from_slice(b"\xed\xa0\x80|\xe0\x80\x80|\xf4\x90\x80\x80|\xf0\x9f|X\xe2\x82\xac");
    let expected = String::from_utf8_lossy(&bytes);
    for cut in 0..=bytes.len() {
        let mut screen = Screen::new(Size::new(360, 2));
        screen.apply(Output::Live(bytes[..cut].to_vec()));
        screen.apply(Output::Live(bytes[cut..].to_vec()));
        assert_eq!(screen.line(0), expected, "cut {cut}");
    }
}

#[test]
fn dependent_creation_waits_for_prior_input_and_fails_as_a_chain() {
    for success in [false, true] {
        let mut app = tree_app(1);
        app.outbox.clear();
        tty_bytes(&mut app, b"\x02c\x02,build\rA\x02%B");
        assert!(matches!(
            &app.outbox[..],
            [(0, Request::Create(1, Creation::Tab(..)))]
        ));
        if !success {
            app.event(0, Event::Created(1, Err("denied".into())));
            assert!(render(&mut app).contains("input not sent"));
            assert!(!app.waiting_for_input());
            assert_eq!(app.outbox.len(), 1);
            continue;
        }
        app.event(0, Event::Tree(sessions(2)));
        app.event(0, Event::Created(1, Ok(Id::new("demo", 2))));
        render(&mut app);
        assert!(
            matches!(&app.outbox[..],[..,(_,Request::RenameTab(tab,name,_)),(_,Request::Input(dst,bytes)),(_,Request::Create(2,Creation::Split(parent,Axis::Columns)))] if tab.local=="tab2" && name=="build" && dst==parent && dst.local=="2" && bytes==b"A")
        );
        app.event(0, Event::Tree(sessions(3)));
        app.event(0, Event::Created(2, Ok(Id::new("demo", 3))));
        render(&mut app);
        assert_eq!(input_bytes(&app, 3), b"B");
    }
}

#[test]
fn pressure_is_per_pane_and_a_stale_queued_tail_is_never_replayed() {
    let mut app = tree_app(2);
    let first = Id::new("demo", 1);
    app.outbox.clear();
    app.event(0, Event::InputBlocked(first.clone(), true));
    tty_bytes(&mut app, b"delayed");
    assert!(render(&mut app).contains("INPUT PAUSED"));
    tty_bytes(&mut app, b"\x02nnow");
    render(&mut app);
    assert_eq!(input_bytes(&app, 2), b"now");
    assert!(input_bytes(&app, 1).is_empty());
    app.event(0, Event::InputBlocked(first.clone(), false));
    assert_eq!(input_bytes(&app, 1), b"delayed");
    tty_bytes(&mut app, b"\x02p");
    app.event(0, Event::InputBlocked(first.clone(), true));
    tty_bytes(&mut app, b"discard");
    app.event(0, Event::Stale(first.clone(), Some("lost".into())));
    app.event(0, Event::Stale(first, None));
    assert_eq!(input_bytes(&app, 1), b"delayed");
}

#[test]
fn held_keys_release_once_and_only_on_the_original_program() {
    for action in *b"n?IDR" {
        let mut app = tree_app(2);
        app.enhanced_keyboard = true;
        app.event(0, Event::Tree(incarnation(false, 1)));
        tty_bytes(&mut app, b"\x02n");
        render(&mut app);
        let id = app.focused_id().unwrap().clone();
        app.event(
            0,
            Event::Terminal(id.clone(), Output::Live(b"\x1b[=31u".to_vec())),
        );
        app.outbox.clear();
        tty_bytes(&mut app, b"\x1b[97;;97u");
        match action {
            b'D' | b'R' => {
                app.event(0, Event::Connection(Connection::Reconnecting));
                app.event(0, Event::Connection(Connection::Connected));
                app.event(
                    0,
                    Event::Tree(incarnation(false, if action == b'R' { 2 } else { 1 })),
                );
                render(&mut app);
            }
            b'I' => app.input(Input::FocusLost),
            c => tty_bytes(&mut app, &[2, c]),
        }
        tty_bytes(&mut app, b"\x1b[97;1:3u");
        let bytes = app
            .outbox
            .iter()
            .filter_map(|(_, r)| {
                if let Request::Input(dst, data) = r {
                    assert_eq!(dst, &id);
                    Some(data.as_slice())
                } else {
                    None
                }
            })
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        assert_eq!(
            bytes,
            if action == b'R' {
                b"\x1b[97;;97u".as_slice()
            } else {
                b"\x1b[97;;97u\x1b[97;1:3u"
            },
            "{action}"
        );
    }
}

#[test]
fn closing_the_rightmost_nested_leaf_selects_its_neighbour() {
    let mut app = tree_app(1);
    let mut next = sessions(1);
    let mut root = split();
    let Layout::Split { second, .. } = &mut root else {
        unreachable!()
    };
    **second = Layout::Split {
        id: Id::new("demo", 5),
        axis: Axis::Rows,
        ratio: 500,
        first: Box::new(pane(2)),
        second: Box::new(pane(4)),
    };
    next[0].tabs[0].root = root;
    app.event(0, Event::Tree(next.clone()));
    render(&mut app);
    tty_bytes(&mut app, b"\x02o\x02o\x02x");
    render(&mut app);
    key(&mut app, 'y');
    assert!(render(&mut app).contains("Closing"));
    next[0].tabs[0].root = split();
    app.event(0, Event::Tree(next));
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
    assert!(!render(&mut app).contains("Closing"));
}

#[test]
fn startup_holds_one_servers_input_or_discards_the_whole_ambiguous_line() {
    for count in [1, 2] {
        let mut app = App::new(
            (0..count)
                .map(|i| Host {
                    id: if i == 0 {
                        "demo".into()
                    } else {
                        "other".into()
                    },
                    title: format!("host {i}"),
                    capabilities: Capabilities::all(),
                })
                .collect(),
            'b',
            24,
        );
        tty_bytes(&mut app, b"echo ");
        app.event(0, Event::Connection(Connection::Connected));
        app.event(0, Event::Tree(sessions(1)));
        draw_without_ack(&mut app);
        tty_bytes(&mut app, b"\x1b[200~NOTACOMMAND\x1b[201~");
        app.event(0, Event::Attached(Id::new("demo", 1), Ok(())));
        tty_bytes(&mut app, b" suffix\rnext\r");
        assert_eq!(
            input_bytes(&app, 1),
            if count == 1 {
                b"echo NOTACOMMAND suffix\rnext\r".as_slice()
            } else {
                b"next\r"
            }
        );
        assert!(
            !app.outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Focus(_)))
        );
    }
}

#[test]
fn pending_navigation_uses_the_new_tree_before_a_redraw_and_remembers_logical_focus() {
    let mut app = tree_app(2);
    let mut tree = sessions(2);
    // The second tab has a distinct pane ID.
    tree[0].tabs[1].root = pane(9);
    tree[0].tabs[0].root = split();
    app.event(0, Event::Tree(tree.clone()));
    render(&mut app);
    tty_bytes(
        &mut app,
        b"\x02o\x02%\x02\x1b[Dmiddle\x02nother\x02pback\x02z",
    );
    let token = app
        .outbox
        .iter()
        .find_map(|(_, req)| match req {
            Request::Create(token, _) => Some(*token),
            _ => None,
        })
        .unwrap();
    let Layout::Split { second, .. } = &mut tree[0].tabs[0].root else {
        unreachable!()
    };
    **second = Layout::Split {
        id: Id::new("demo", "inner"),
        axis: Axis::Columns,
        ratio: 500,
        first: Box::new(pane(2)),
        second: Box::new(pane(3)),
    };
    tree[0].tabs[0].focused = Some(Id::new("demo", 3));
    app.event(0, Event::Tree(tree.clone()));
    app.event(0, Event::Created(token, Ok(Id::new("demo", 3))));
    for _ in 0..4 {
        render(&mut app);
        app.event(0, Event::Tree(tree.clone()));
    }
    assert!(render(&mut app).contains("ZOOM"));
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
    assert_eq!(input_bytes(&app, 2), b"middleback");
    assert_eq!(input_bytes(&app, 9), b"other");
    assert!(input_bytes(&app, 1).is_empty() && input_bytes(&app, 3).is_empty());
    tty_bytes(&mut app, b"\x02\x1b[C");
    assert!(!render(&mut app).contains("ZOOM"));
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 3)));
    tty_bytes(&mut app, b"\x02\x1b[Z");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
}

#[test]
fn detach_waits_for_attachment_and_reports_failed_dependencies() {
    for step in 0..=2 {
        let mut app = tree_app(1);
        tty_bytes(&mut app, b"\x02cecho hi\r\x02d");
        assert!(app.quit);
        app.begin_detach();
        let token = app
            .outbox
            .iter()
            .find_map(|(_, r)| match r {
                Request::Create(token, _) => Some(*token),
                _ => None,
            })
            .unwrap();
        assert!(app.waiting_for_delivery(0));
        tty_bytes(&mut app, b"ignored");
        assert!(!app.quit);
        if step == 0 {
            app.event(0, Event::Created(token, Err("refused".into())));
        } else {
            let id = Id::new("demo", 2);
            app.event(0, Event::Tree(sessions(2)));
            app.event(0, Event::Created(token, Ok(id.clone())));
            draw_without_ack(&mut app);
            assert!(app.waiting_for_delivery(0));
            app.event(
                0,
                Event::Attached(
                    id,
                    if step == 1 {
                        Err("gone".into())
                    } else {
                        Ok(())
                    },
                ),
            );
        }
        assert!(!app.waiting_for_delivery(0));
        assert_eq!(app.delivery_failed, step != 2);
        assert!(input_bytes(&app, 1).is_empty());
        assert_eq!(
            input_bytes(&app, 2),
            if step == 2 {
                b"echo hi\r".as_slice()
            } else {
                b""
            }
        );
        tty_bytes(&mut app, b"\x02d");
        assert!(app.quit);
    }
}

#[test]
fn pending_new_tab_inherits_from_the_pane_selected_by_the_preceding_keys() {
    for (sequence, expected) in [
        (b"\x02%\x02c".as_slice(), "2"),
        (b"\x02%\x02\x1b[D\x02c", "1"),
    ] {
        let mut app = tree_app(1);
        app.outbox.clear();
        tty_bytes(&mut app, sequence);
        let mut tree = sessions(1);
        tree[0].tabs[0].root = split();
        app.event(0, Event::Tree(tree));
        app.event(0, Event::Created(1, Ok(Id::new("demo", 2))));
        render(&mut app);
        assert!(app.outbox.iter().any(|(_,req)|matches!(req,Request::Create(_,Creation::Tab(_,Some(source))) if source.local==expected)));
    }
}

#[test]
fn explicit_reselection_claims_size_but_automatic_focus_and_noop_moves_do_not() {
    for (name, data) in [
        ("digit", "\x021"),
        ("switch", "\x02w"),
        ("tab click", "\x1b[<0;27;1M"),
        ("pane click", "\x1b[<0;31;6M"),
        ("sidebar tab", "\x1b[<0;8;4M"),
        ("sidebar pane", "\x1b[<0;8;5M"),
    ] {
        let mut app = tree_app(1);
        let claims = |app: &App| {
            app.outbox
                .iter()
                .filter(|(_, r)| matches!(r,Request::Focus(id) if *id==Id::new("demo",1)))
                .count()
        };
        assert_eq!(claims(&app), 0);
        tty_bytes(&mut app, b"\x02z\x02\x1b[C\x02o\x02n\x029");
        app.event(0, Event::Tree(sessions(1)));
        let status = render(&mut app);
        assert!(status.contains("No tab 9") && !status.contains("ZOOM"));
        assert_eq!(claims(&app), 0);
        tty_bytes(&mut app, data.as_bytes());
        render(&mut app);
        if name == "switch" {
            tty_bytes(&mut app, b"\r");
            render(&mut app);
        }
        assert_eq!(claims(&app), 1, "{name}");
    }
}

#[test]
fn rename_and_switch_share_grapheme_and_word_editing() {
    for (keys, expected) in [
        ("ab cd\x17", "ab"),
        ("abc\x01X\x05Y", "XabcY"),
        ("abc\x02X\x06Y", "abXcY"),
        ("abc\x02\x15", "c"),
        ("abc\x02\x0b", "ab"),
        ("abc\x08X", "abX"),
        ("ab cd\x1bbX\x1bfY", "ab XcdY"),
        ("ab cd\x1b\x7fX", "ab X"),
        ("a界e\u{301}z\x1b[D\x7f\x1b[D\x1b[3~", "az"),
        ("界\x1b[Hx\x1b[Fy", "x界y"),
        ("abc\x1b[120;5u\x1b[120;9u", "abc"),
        ("\x1b[Ha\x1b[Fz", "ashell1z"),
    ] {
        let mut app = tree_app(1);
        tty_bytes(&mut app, b"\x02t");
        let frame = render(&mut app);
        assert!(frame.contains("Rename tab 1") && frame.contains("› shell1"));
        tty_bytes(&mut app, keys.as_bytes());
        tty_bytes(&mut app, b"\r");
        assert!(
            matches!(app.outbox.last(),Some((_,Request::RenameTab(_,s,_))) if s==expected),
            "{keys:?} -> {:?}",
            app.outbox.last()
        );
    }
    let mut app = tree_app(14);
    tty_bytes(&mut app, b"\x02r");
    render(&mut app);
    tty_bytes(&mut app, b"first\x03");
    assert!(!render(&mut app).contains("Rename"));
    tty_bytes(&mut app, b"\x02w");
    assert!(render(&mut app).contains("tab 14 · pane 1"));
    tty_bytes(&mut app, b"\x0e\x0e\x10\r");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
    tty_bytes(&mut app, b"\x02w");
    render(&mut app);
    tty_bytes(&mut app, b"tab 4\x1b[D1\r");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 14)));
    tty_bytes(&mut app, b"\x02T");
    assert!(render(&mut app).contains("tab 14 · Demo / work"));
}

fn hosts(names: &[&str]) -> App {
    App::new(
        names
            .iter()
            .map(|id| Host {
                id: id.to_string(),
                title: id.to_string(),
                capabilities: Capabilities::all(),
            })
            .collect(),
        'b',
        24,
    )
}
fn publish(app: &mut App, i: usize, mut tree: Vec<Session>, name: &str, preferred: u8) {
    for s in &mut tree {
        s.id.backend = name.into();
        for t in &mut s.tabs {
            t.id.backend = name.into();
            if let Layout::Leaf(p) = &mut t.root {
                p.id.backend = name.into();
            }
        }
    }
    app.event(i, Event::Connection(Connection::Connected));
    app.event(i, Event::Preferred(Some(Id::new(name, preferred))));
    app.event(i, Event::Tree(tree));
}
#[test]
fn configured_order_waits_briefly_without_stealing_focus_after_action_or_timeout() {
    for choice in ["immediate", "keypress", "timeout"] {
        let mut app = hosts(&["first", "second"]);
        publish(&mut app, 1, sessions(2), "second", 2);
        assert!(app.focused_id().is_none());
        match choice {
            "keypress" => tty_bytes(&mut app, b"\x02b"),
            "timeout" => {
                std::thread::sleep(std::time::Duration::from_millis(260));
                app.tick();
            }
            _ => {}
        }
        publish(&mut app, 0, sessions(2), "first", 2);
        let (i, name) = if choice == "immediate" {
            (0, "first")
        } else {
            (1, "second")
        };
        assert_eq!(app.focused_id(), Some(&Id::new(name, 2)));
        app.event(i, Event::Connection(Connection::Reconnecting));
        publish(&mut app, i, sessions(2), name, 1);
        assert_eq!(app.focused_id(), Some(&Id::new(name, 2)));
        render(&mut app);
        assert!(
            !app.outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Focus(_)))
        );
    }
}

#[test]
fn remembered_position_matches_identity_then_tab_then_session_and_ignores_bad_state() {
    use std::{fs, os::unix::fs::PermissionsExt};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("position.json");
    let load = |kind: &str, demo: bool| {
        let mut app = hosts(&["first", "demo"]);
        app.local_demo = demo;
        app.restore_position(
            dir.path().into(),
            &["first=rex".into(), format!("demo={kind}")],
        );
        app
    };
    let mut app = load("rex", false);
    app.event(
        0,
        Event::Connection(Connection::Disconnected("offline".into())),
    );
    publish(&mut app, 1, sessions(3), "demo", 2);
    app.save_position();
    let raw = fs::read_to_string(&file).unwrap();
    assert_eq!(
        fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(!raw.contains("work") && !raw.contains("shell"));
    for (case, n, expected) in [
        ("exact", 3, 2),
        ("moved pane", 3, 2),
        ("moved session", 3, 2),
        ("missing pane", 3, 8),
        ("missing tab", 1, 1),
        ("missing session", 3, 3),
    ] {
        let mut app = load("rex", false);
        publish(&mut app, 0, sessions(3), "first", 3);
        assert!(app.focused_id().is_none());
        let mut tree = sessions(n);
        if case == "moved pane" {
            tree[0].tabs[1].root = pane(8);
            tree[0].tabs[2].root = pane(2);
        }
        if case == "missing pane" || case == "missing session" {
            tree[0].tabs[1].root = pane(8);
        }
        if case == "missing session" || case == "moved session" {
            tree[0].id.local = "changed".into();
        }
        publish(&mut app, 1, tree, "demo", 3);
        let server = if case == "missing session" {
            "first"
        } else {
            "demo"
        };
        assert_eq!(app.focused_id(), Some(&Id::new(server, expected)), "{case}");
    }
    for (kind, demo) in [("herdr-core", false), ("rex", true)] {
        let mut app = load(kind, demo);
        publish(&mut app, 0, sessions(1), "first", 1);
        assert_eq!(app.focused_id(), Some(&Id::new("first", 1)));
        if demo {
            app.save_position();
            assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        }
    }
    fs::write(&file, b"invalid").unwrap();
    let mut app = load("rex", false);
    publish(&mut app, 0, sessions(1), "first", 1);
    assert_eq!(app.focused_id(), Some(&Id::new("first", 1)));
}

#[test]
fn offline_commands_and_empty_servers_name_the_connection() {
    let mut app = hosts(&["desk"]);
    publish(&mut app, 0, vec![], "desk", 1);
    let frame = render(&mut app);
    assert!(frame.contains("corral · desk") && frame.contains("Ctrl-b c or C"));
    app.event(
        0,
        Event::Connection(Connection::Disconnected("gone".into())),
    );
    tty_bytes(&mut app, b"\x02c");
    assert!(render(&mut app).contains("desk is offline"));
}

#[test]
fn partial_copy_ignores_blank_ranges_and_shift_drag_overrides_mouse_reporting() {
    let mut app = tree_app(1);
    app.event(
        0,
        Event::Terminal(
            Id::new("demo", 1),
            Output::Live(
                "abc 界e\u{301}z xyz\x1b[?1002h\x1b[?1006h"
                    .as_bytes()
                    .to_vec(),
            ),
        ),
    );
    render(&mut app);
    tty_bytes(&mut app, b"\x02igw ll");
    render(&mut app);
    key(&mut app, 'y');
    assert_eq!(
        STANDARD.decode(app.clipboard.take().unwrap()).unwrap(),
        "界e\u{301}z".as_bytes()
    );
    tty_bytes(&mut app, b"\x02igj");
    render(&mut app);
    key(&mut app, 'y');
    assert!(render(&mut app).contains("Selection is empty"));
    assert!(app.clipboard.is_none());
    app.outbox.clear();
    tty_bytes(&mut app, b"\x1b[<4;26;3M\x1b[<36;28;3M\x1b[<4;28;3m");
    assert_eq!(
        STANDARD.decode(app.clipboard.take().unwrap()).unwrap(),
        b"abc"
    );
    assert!(
        !app.outbox
            .iter()
            .any(|(_, r)| matches!(r, Request::Pointer(..)))
    );
    tty_bytes(&mut app, b"\x1b[<0;26;3M\x1b[<32;28;3M\x1b[<0;28;3m");
    assert_eq!(
        app.outbox
            .iter()
            .filter(|(_, r)| matches!(r, Request::Pointer(..)))
            .count(),
        3
    );
}

#[test]
fn switch_opens_on_current_pane_and_searches_full_paths_behind_aligned_suffixes() {
    let mut app = hosts(&["desk", "host"]);
    app.set_local_home("/home/al", |id| id == "desk");
    let tree = |paths: &[&str]| {
        let mut tree = sessions(paths.len() as u8);
        for (tab, path) in tree[0].tabs.iter_mut().zip(paths) {
            let Layout::Leaf(pane) = &mut tab.root else {
                unreachable!()
            };
            pane.cwd = Some((*path).into());
            tab.title = "sh".into();
        }
        tree
    };
    publish(
        &mut app,
        0,
        tree(&[
            "/home/al",
            "/home/al/vault/hidden/project/src",
            "/home/al/docs",
            "/home/alan",
        ]),
        "desk",
        3,
    );
    publish(&mut app, 1, tree(&["/home/al/docs"]), "host", 1);
    render(&mut app);
    tty_bytes(&mut app, b"\x02w");
    let frame = render(&mut app);
    let cells = |text: &str| frame[..frame.find(text).unwrap()].chars().count() % 100;
    assert!(frame.contains("/ shell  ~ "));
    assert_eq!(cells("…/project/src"), cells("~/docs"));
    assert_eq!(cells("~/docs"), cells("/home/al/docs"));
    assert!(frame.contains("/home/alan"));
    tty_bytes(&mut app, b"\r");
    assert_eq!(app.focused_id(), Some(&Id::new("desk", 3)));
    tty_bytes(&mut app, b"\x02w");
    render(&mut app);
    tty_bytes(&mut app, b"/home/al/vault/hidden\r");
    assert_eq!(app.focused_id(), Some(&Id::new("desk", 2)));
}

#[test]
fn unmatched_or_disappeared_switch_target_cannot_dismiss_the_switcher() {
    for empty in [false, true] {
        let mut app = tree_app(3);
        tty_bytes(&mut app, b"\x02w");
        if empty {
            tty_bytes(&mut app, b"shell2")
        } else {
            tty_bytes(&mut app, b"\x0e")
        }
        render(&mut app);
        let mut tree = sessions(3);
        tree[0].tabs.remove(1);
        app.event(0, Event::Tree(tree));
        let frame = render(&mut app);
        assert!(frame.contains(if empty { "No matches" } else { "target gone" }));
        tty_bytes(&mut app, b"\r\x1b[200~LEAK\x1b[201~\r");
        assert!(render(&mut app).contains("Switch"));
        assert!(input_bytes(&app, 1).is_empty());
        assert_eq!(app.focused_id(), Some(&Id::new("demo", 1)));
    }
}
#[test]
fn automatic_focus_discards_tail_and_paste_until_deliberate_input() {
    for resume in ["return", "navigation", "click", "escape", "release"] {
        let mut app = tree_app(3);
        tty_bytes(&mut app, b"first");
        let mut tree = sessions(3);
        tree[0].tabs.remove(0);
        app.event(0, Event::Tree(tree));
        render(&mut app);
        if resume == "release" {
            app.enhanced_keyboard = true;
            tty_bytes(&mut app, b"\x1b[97u\x1b[13u\x1b[13;1:3u");
            assert!(render(&mut app).contains("Return to resume"));
            tty_bytes(&mut app, b"\x1b[97;1:3u\x1b[13u");
        } else {
            tty_bytes(&mut app, b"suffix\rmore\x1b[200~PASTE\r\x1b[201~\r");
            assert!(render(&mut app).contains("discarded paste"));
            match resume {
                "return" => {
                    std::thread::sleep(std::time::Duration::from_millis(320));
                    app.tick();
                    tty_bytes(&mut app, b"\x1b[200~wrong\x1b[201~\rignored\r");
                    assert!(render(&mut app).contains("Return to resume"));
                    std::thread::sleep(std::time::Duration::from_millis(175));
                    tty_bytes(&mut app, b"\r");
                }
                "navigation" => tty_bytes(&mut app, b"\x021"),
                "click" => tty_bytes(&mut app, b"\x1b[<0;27;1M\x1b[<0;27;1m"),
                _ => app.input(Input::Key(KeyEvent::new(KeyCode::Esc, Mod::NONE))),
            }
        }
        assert!(!render(&mut app).contains("Return to resume"));
        assert_eq!(input_bytes(&app, 1), b"first");
        assert!(input_bytes(&app, 2).is_empty());
        tty_bytes(&mut app, b"next");
        assert_eq!(input_bytes(&app, 2), b"next", "{resume}");
    }
}

#[test]
fn a_frozen_final_frame_carries_an_exit_through_removal_only() {
    for replace in [false, true] {
        let mut app = tree_app(2);
        app.event(0, Event::Tree(incarnation(false, 1)));
        tty_bytes(&mut app, b"\x02n");
        let old = app.focused_id().unwrap().clone();
        app.event(0, Event::ProgramExited(old));
        app.event(0, Event::Tree(incarnation(true, 1)));
        assert!(app.focused_id().unwrap().exited);
        app.event(
            0,
            Event::Tree(if replace {
                incarnation(false, 2)
            } else {
                sessions(1)
            }),
        );
        assert!(render(&mut app).contains("Focus changed"));
        std::thread::sleep(std::time::Duration::from_millis(280));
        app.tick();
        assert_eq!(render(&mut app).contains("Focus changed"), replace);
    }
}

#[test]
fn only_an_exact_exit_in_the_next_tree_allows_a_quiet_resume() {
    for case in ["exit", "wrong pane", "old tree", "second loss"] {
        let mut app = tree_app(3);
        if case != "second loss" {
            app.event(
                0,
                Event::ProgramExited(Id::new("demo", if case == "wrong pane" { 3 } else { 1 })),
            );
        }
        if case == "old tree" {
            app.event(0, Event::Tree(sessions(3)));
        }
        let mut tree = sessions(3);
        tree[0].tabs.remove(0);
        app.event(0, Event::Tree(tree.clone()));
        if case == "second loss" {
            app.event(0, Event::ProgramExited(Id::new("demo", 2)));
            tree[0].tabs.remove(0);
            app.event(0, Event::Tree(tree));
        }
        render(&mut app);
        tty_bytes(&mut app, b"x\x1b[200~paste\x1b[201~\r");
        std::thread::sleep(std::time::Duration::from_millis(280));
        app.tick();
        assert_eq!(render(&mut app).contains("Focus changed"), case != "exit");
        tty_bytes(&mut app, b"new");
        assert_eq!(
            input_bytes(&app, 2),
            if case == "exit" {
                b"new".as_slice()
            } else {
                b""
            }
        );
        assert!(input_bytes(&app, 3).is_empty());
    }
}

#[test]
fn removal_prefers_recent_visit_inside_parent_then_neighbour() {
    for kind in ["tab", "pane", "session", "neighbour"] {
        let mut tree = sessions(4);
        match kind {
            "pane" => {
                tree[0].tabs.truncate(1);
                tree[0].tabs[0].root = Layout::Split {
                    id: Id::new("demo", "split"),
                    axis: Axis::Rows,
                    ratio: 500,
                    first: Box::new(split()),
                    second: Box::new(pane(4)),
                };
            }
            "session" => {
                tree = tree
                    .remove(0)
                    .tabs
                    .into_iter()
                    .enumerate()
                    .map(|(n, tab)| Session {
                        id: Id::new("demo", format!("s{n}")),
                        title: format!("work{n}"),
                        tabs: vec![tab],
                    })
                    .collect()
            }
            _ => {}
        }
        let mut app = hosts(&["demo"]);
        publish(
            &mut app,
            0,
            tree.clone(),
            "demo",
            if kind == "neighbour" { 4 } else { 2 },
        );
        render(&mut app);
        if kind != "neighbour" {
            tty_bytes(&mut app, b"\x02w");
            render(&mut app);
            tty_bytes(
                &mut app,
                match kind {
                    "session" => b"work3\r",
                    "pane" => b"pane 3\r",
                    _ => b"tab 4\r",
                },
            );
            render(&mut app);
        }
        assert_eq!(app.focused_id(), Some(&Id::new("demo", 4)));
        match kind {
            "session" => {
                tree.pop();
            }
            "pane" => tree[0].tabs[0].root = split(),
            _ => {
                tree[0].tabs.pop();
            }
        }
        app.event(0, Event::Tree(tree));
        assert_eq!(
            app.focused_id(),
            Some(&Id::new("demo", if kind == "neighbour" { 3 } else { 2 })),
            "{kind}"
        );
    }
}

#[test]
fn rename_is_noop_when_untouched_and_handles_external_changes_and_empty_defaults() {
    for keys in [b"".as_slice(), b"\x1b[D", b"new", b"\x7f"] {
        let mut app = tree_app(1);
        let mut tree = sessions(1);
        tree[0].tabs[0].title = "x".repeat(215);
        app.event(0, Event::Tree(tree.clone()));
        tty_bytes(&mut app, b"\x02,");
        render(&mut app);
        tty_bytes(&mut app, keys);
        tree[0].tabs[0].title = "somebody else".into();
        app.event(0, Event::Tree(tree));
        assert!(render(&mut app).contains("changed elsewhere"));
        tty_bytes(&mut app, b"\r");
        let renamed = app.outbox.iter().find_map(|(_, r)| {
            if let Request::Rename(_, s) | Request::RenameTab(_, s, _) = r {
                Some(s.as_str())
            } else {
                None
            }
        });
        assert_eq!(
            renamed,
            match keys {
                b"new" => Some("new"),
                b"\x7f" => Some(""),
                _ => None,
            }
        );
    }
}
#[test]
fn unreadable_layout_rejects_edits_and_narrow_switch_keeps_identifiers() {
    let mut app = tree_app(1);
    let mut tree = sessions(1);
    tree[0].tabs[0].root = split();
    app.event(0, Event::Tree(tree));
    app.event(0, Event::TreeProblem(Some("Unreadable layout".into())));
    for key in b"x&Xr,$" {
        tty_bytes(&mut app, &[2, *key]);
        let frame = render(&mut app);
        assert!(
            frame.contains("Unreadable layout")
                && !frame.contains("Rename")
                && !frame.contains("Close pane?")
        );
    }
    tty_bytes(&mut app, b"\x02w");
    let mut t = Terminal::new(TestBackend::new(20, 6)).unwrap();
    t.draw(|f| app.draw(f)).unwrap();
    let frame = t
        .backend()
        .buffer()
        .content
        .iter()
        .map(|c| c.symbol())
        .collect::<String>();
    assert!(
        frame.contains("tab 1 · pane 1") && frame.contains("tab 1 · pane 2"),
        "{frame}"
    );
}

#[test]
fn paused_selection_copies_the_text_seen_before_rewrite() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for mouse in [true, false] {
        for change in [true, false] {
            let mut app = tree_app(1);
            let emit = |app: &mut App, data: &[u8]| {
                app.event(
                    0,
                    Event::Terminal(Id::new("demo", 1), Output::Live(data.to_vec())),
                )
            };
            emit(&mut app, b"before_token  stable\r");
            app.clipboard = Some(STANDARD.encode("original"));
            if mouse {
                tty_bytes(&mut app, b"\x1b[<0;26;3M\x1b[<32;37;3M");
            } else {
                tty_bytes(&mut app, b"\x02igvlllllllllll");
            }
            assert!(render(&mut app).contains("COPY"));
            emit(&mut app, b"\x1b[1;15H\x1b[Kother");
            assert!(!render(&mut app).contains("cancelled"));
            if change {
                emit(&mut app, b"\x1b[Hafter__token");
                assert!(render(&mut app).contains("before_token"));
            } else {
                app.input(Input::Resize(62, 22));
                app.event(0, Event::Size(Id::new("demo", 1), Size::new(9, 15)));
                emit(&mut app, b"\x1b[15;1H\r\nmore");
                render(&mut app);
            }
            if mouse {
                tty_bytes(&mut app, b"\x1b[<0;37;3m");
            } else {
                key(&mut app, 'y');
            }
            let data = STANDARD.decode(app.clipboard.take().unwrap()).unwrap();
            assert_eq!(
                String::from_utf8(data).unwrap(),
                "before_token",
                "mouse={mouse}"
            );
        }
    }
}

#[test]
fn pending_prefix_does_not_split_fallback_pane() {
    let mut app = tree_app(2);
    prefix(&mut app);
    assert!(render(&mut app).contains("PREFIX"));
    let mut tree = sessions(2);
    tree[0].tabs.remove(0);
    app.event(0, Event::Tree(tree));
    assert!(!render(&mut app).contains("PREFIX"));
    app.outbox.clear();
    std::thread::sleep(std::time::Duration::from_millis(510));
    key(&mut app, 'v');
    assert!(render(&mut app).contains("discarded typed input"));
    assert!(
        !app.outbox
            .iter()
            .any(|(_, r)| matches!(r, Request::Input(..) | Request::Create(..)))
    );
}

#[test]
fn reused_tab_cancels_rename_even_if_replaced_in_steps() {
    for staged in [false, true] {
        let mut app = tree_app(1);
        tty_bytes(&mut app, b"\x02told-name");
        render(&mut app);
        let mut tree = sessions(1);
        if staged {
            tree[0].tabs[0].root = split();
            app.event(0, Event::Tree(tree.clone()));
            assert!(render(&mut app).contains("Rename"));
        }
        tree[0].tabs[0].root = pane(2);
        app.event(0, Event::Tree(tree));
        assert!(render(&mut app).contains("Rename target disappeared"));
        tty_bytes(&mut app, b"\r");
        assert!(
            !app.outbox
                .iter()
                .any(|(_, r)| matches!(r, Request::Rename(..) | Request::RenameTab(..)))
        );
    }
}

#[test]
fn duplicate_session_names_display_and_search_by_number() {
    let mut tree = sessions(2);
    let tab = tree[0].tabs.remove(1);
    tree.push(Session {
        id: Id::new("demo", "another"),
        title: "work".into(),
        tabs: vec![tab],
    });
    let mut app = tree_app(1);
    app.event(0, Event::Tree(tree));
    let frame = render(&mut app);
    assert!(frame.contains("session 1 · work") && frame.contains("session 2 · work"));
    tty_bytes(&mut app, b"\x02wsession 2");
    let frame = render(&mut app);
    assert!(frame.matches("session 2 · work").count() >= 2, "{frame}");
    tty_bytes(&mut app, b"\r");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
    for k in b"$,rx&X" {
        tty_bytes(&mut app, &[2, *k]);
        let frame = render(&mut app);
        assert!(frame.matches("session 2").count() >= 2, "{frame}");
        app.input(Input::Key(KeyEvent::new(KeyCode::Esc, Mod::NONE)));
    }
}

#[test]
fn minimised_destinations_only_receive_input_after_explicit_restoration() {
    for action in ["enter", "navigate", "error", "mouse", "switch"] {
        let mut app = tree_app(1);
        let mut tree = sessions(2);
        let Layout::Leaf(p) = &mut tree[0].tabs[1].root else {
            unreachable!()
        };
        p.id.restore = true;
        let old = p.id.clone();
        app.event(0, Event::Tree(tree.clone()));
        app.event(
            0,
            Event::Limits([(old.clone(), Capabilities::FOCUS)].into()),
        );
        app.outbox.clear();
        tty_bytes(&mut app, b"\x02n");
        assert!(render(&mut app).contains("Minimised"));
        tty_bytes(&mut app, b"x\x1b[200~bad\x1b[201~");
        assert!(render(&mut app).contains("Enter to restore"));
        assert!(!app.outbox.iter().any(|(_, r)| matches!(
            r,
            Request::Focus(_) | Request::Input(..) | Request::Paste(..)
        )));
        match action {
            "switch" => {
                tty_bytes(&mut app, b"\x02wshell2");
                render(&mut app);
                tty_bytes(&mut app, b"\r");
            }
            "mouse" => tty_bytes(&mut app, b"\x1b[<0;32;4M\x1b[<0;32;4m"),
            _ => tty_bytes(&mut app, b"\r"),
        }
        assert!(render(&mut app).contains("Restoring pane"), "{action}");
        assert_eq!(
            app.outbox
                .iter()
                .filter(|(_, r)| matches!(r,Request::Focus(id) if *id==old))
                .count(),
            1
        );
        tty_bytes(&mut app, b"held");
        if action == "error" {
            app.event(0, Event::Error("denied".into()));
            assert!(render(&mut app).contains("Restore failed"));
            assert!(!app.waiting_for_input());
            assert!(input_bytes(&app, 2).is_empty());
            continue;
        }
        if action == "navigate" {
            tty_bytes(&mut app, b"\x02p");
        }
        tree[0].tabs[1].root = pane(3);
        app.event(0, Event::Restoring(old, Id::new("demo", 3)));
        app.event(0, Event::Tree(tree));
        render(&mut app);
        render(&mut app);
        assert_eq!(
            app.focused_id(),
            Some(&Id::new("demo", if action == "navigate" { 1 } else { 3 })),
            "{action}"
        );
        assert_eq!(input_bytes(&app, 3), b"held", "{action}");
        assert!(input_bytes(&app, 1).is_empty());
    }
}

#[test]
fn pane_numbers_resize_and_prefix_control_c_are_local_commands() {
    let mut app = tree_app(1);
    let mut tree = sessions(1);
    tree[0].tabs[0].root = split();
    app.event(0, Event::Tree(tree));
    render(&mut app);
    app.outbox.clear();
    tty_bytes(&mut app, b"\x02\x03\x02q");
    assert!(render(&mut app).contains("Select pane") && !app.quit);
    tty_bytes(&mut app, b"2\x02\x1b[1;5D\x02\x1b[1;5C");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 2)));
    let cuts = app
        .outbox
        .iter()
        .filter_map(|(_, r)| match r {
            Request::Divider(id, ratio) if id.local == "3" => Some(76 * u32::from(*ratio) / 1000),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(cuts, [37, 39]);
    assert!(
        !app.outbox
            .iter()
            .any(|(_, r)| matches!(r, Request::Input(..) | Request::Create(..)))
    );
}

#[test]
fn switch_prioritises_an_exact_name_over_scattered_or_prefix_matches() {
    let mut app = tree_app(1);
    let mut tree = sessions(4);
    for (t, title) in tree[0]
        .tabs
        .iter_mut()
        .zip(["debug", "prefix db", "dbserver", "db"])
    {
        t.title = title.into();
    }
    app.event(0, Event::Tree(tree));
    tty_bytes(&mut app, b"\x02wdb");
    render(&mut app);
    tty_bytes(&mut app, b"\r");
    assert_eq!(app.focused_id(), Some(&Id::new("demo", 4)));
}

#[test]
fn copy_search_navigates_matches_and_honours_prefix_and_interrupt() {
    let mut app = tree_app(1);
    app.event(
        0,
        Event::Terminal(
            Id::new("demo", 1),
            Output::Live(b"first token\r\nsecond token\r\nlast".to_vec()),
        ),
    );
    for (query, expected) in [
        ("g/token\r", "first token"),
        ("g/token\rn", "second token"),
        ("g/token\rnN", "first token"),
        ("G?token\r", "second token"),
    ] {
        tty_bytes(&mut app, b"\x02[");
        render(&mut app);
        tty_bytes(&mut app, query.as_bytes());
        let mut term = Terminal::new(TestBackend::new(100, 20)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        assert!(
            term.backend()
                .buffer()
                .content()
                .iter()
                .any(|cell| cell.bg == Color::Yellow)
        );
        assert!(render(&mut app).contains("2 matches"));
        tty_bytes(&mut app, b"Vy");
        assert_eq!(
            STANDARD.decode(app.clipboard.take().unwrap()).unwrap(),
            expected.as_bytes()
        );
    }
    tty_bytes(&mut app, b"\x02[/partial\x03");
    assert!(!render(&mut app).contains("COPY"));
    tty_bytes(&mut app, b"\x02[\x02d");
    assert!(app.quit);
}

#[test]
fn wheel_offset_survives_modifiers_and_focus_until_typing() {
    let mut app = tree_app(2);
    let data = (1..80)
        .map(|i| format!("row{i:02}\r\n"))
        .collect::<String>();
    app.event(
        0,
        Event::Terminal(Id::new("demo", 1), Output::Live(data.into_bytes())),
    );
    tty_bytes(&mut app, b"\x1b[<64;40;8M");
    assert!(!render(&mut app).contains("row79"));
    tty_bytes(&mut app, b"\x1b[57442;5u\x1b[57442;1:3u");
    assert!(!render(&mut app).contains("row79"));
    tty_bytes(&mut app, b"\x02n");
    render(&mut app);
    tty_bytes(&mut app, b"\x02p");
    assert!(!render(&mut app).contains("row79"));
    tty_bytes(&mut app, b"x");
    assert!(render(&mut app).contains("row79"));
}

#[test]
fn remembered_zoom_returns_only_for_a_divided_tab() {
    let dir = tempfile::tempdir().unwrap();
    for (first, divided) in [(true, true), (false, true), (false, false)] {
        let mut app = hosts(&["demo"]);
        app.restore_position(dir.path().into(), &["demo=rex".into()]);
        let mut tree = sessions(1);
        if divided {
            tree[0].tabs[0].root = split();
        }
        publish(&mut app, 0, tree, "demo", 1);
        render(&mut app);
        if first {
            tty_bytes(&mut app, b"\x02z");
            app.save_position();
        }
        assert_eq!(render(&mut app).contains("ZOOM"), divided);
    }
}

#[test]
fn last_session_returns_to_the_last_visited_live_pane_or_stays_empty() {
    for requested in [false, true] {
        for visited in [false, true] {
            let mut app = hosts(&["local", "other", "offline"]);
            for (i, name) in ["local", "other", "offline"].into_iter().enumerate() {
                publish(&mut app, i, sessions(2), name, 1);
            }
            render(&mut app);
            if visited {
                for target in ["other", "offline", "local"] {
                    tty_bytes(&mut app, format!("\x02w{target} tab 2").as_bytes());
                    render(&mut app);
                    tty_bytes(&mut app, b"\r");
                    render(&mut app);
                    assert_eq!(app.focused_id(), Some(&Id::new(target, 2)));
                }
                app.event(2, Event::Connection(Connection::Reconnecting));
            }
            if requested {
                tty_bytes(&mut app, b"\x02X");
                assert!(render(&mut app).contains("Close session?"));
                tty_bytes(&mut app, b"y");
                assert!(
                    app.outbox
                        .iter()
                        .any(|(_, r)| matches!(r, Request::Close { .. }))
                );
            }
            app.event(0, Event::Tree(vec![]));
            let frame = render(&mut app);
            assert!(!app.quit);
            if visited {
                assert_eq!(app.focused_id(), Some(&Id::new("other", 2)));
                if !requested {
                    tty_bytes(&mut app, b"tail");
                    assert!(render(&mut app).contains("discarded typed input"));
                }
            } else {
                assert!(
                    app.focused_id().is_none() && frame.contains("No sessions"),
                    "{frame}"
                );
            }
        }
    }
}

#[test]
fn close_warning_tracks_the_session_and_cancels_if_the_effect_changes() {
    let session = Id::new("demo", "session");
    for (key, id) in [(b'x', Id::new("demo", 1)), (b'&', Id::new("demo", "tab1"))] {
        for change in ["unchanged", "removed", "added", "changed", "disconnect"] {
            let mut app = tree_app(1);
            let closing = || Event::ClosingSessions([(id.clone(), session.clone())].into());
            if change != "added" {
                app.event(0, closing());
            }
            app.event(0, Event::Tree(sessions(1)));
            tty_bytes(&mut app, &[2, key]);
            assert_eq!(
                render(&mut app).contains("This also closes the session work"),
                change != "added"
            );
            match change {
                "removed" => (),
                "changed" => app.event(
                    0,
                    Event::ClosingSessions([(id.clone(), Id::new("demo", "other"))].into()),
                ),
                "disconnect" => {
                    app.event(0, closing());
                    app.event(0, Event::Connection(Connection::Reconnecting));
                    app.event(0, Event::Connection(Connection::Connected));
                }
                _ => app.event(0, closing()),
            }
            app.event(0, Event::Tree(sessions(1)));
            assert_eq!(
                render(&mut app).contains("Cancelled"),
                change != "unchanged"
            );
            tty_bytes(&mut app, b"y");
            assert_eq!(
                app.outbox
                    .iter()
                    .any(|(_, r)| matches!(r, Request::Close { .. })),
                change == "unchanged"
            );
            if change == "disconnect" {
                tty_bytes(&mut app, &[13, 2, key]);
                let frame = render(&mut app);
                assert!(frame.contains("Close ") && !frame.contains("also closes"));
            }
        }
    }
}

#[test]
fn empty_saved_session_yields_to_live_panes_even_on_a_slower_server() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = hosts(&["rex"]);
    first.restore_position(dir.path().into(), &["rex".into()]);
    publish(&mut first, 0, sessions(0), "rex", 1);
    assert!(render(&mut first).contains("No terminal tabs"));
    first.save_position();
    assert!(dir.path().join("position.json").exists());
    for same in [false, true] {
        let mut app = hosts(&["rex", "other"]);
        app.restore_position(
            dir.path().into(),
            &["rex".into(), "other=herdr-core".into()],
        );
        let mut tree = sessions(0);
        if same {
            let mut live = sessions(1).remove(0);
            live.id.local = "other".into();
            live.title = "active".into();
            tree.push(live);
        }
        publish(&mut app, 0, tree, "rex", 1);
        if !same {
            std::thread::sleep(std::time::Duration::from_millis(270));
            app.tick();
        }
        publish(&mut app, 1, sessions(1), "other", 1);
        assert_eq!(
            app.focused_id(),
            Some(&Id::new(if same { "rex" } else { "other" }, 1))
        );
        assert!(render(&mut app).contains("(empty) work"));
        tty_bytes(&mut app, b"\x02w");
        assert!(render(&mut app).contains("(empty) rex / work"));
    }
}

#[test]
fn extreme_labels_keep_overlays_usable_and_close_targets_intact() {
    let long = |tag| format!("{tag}A{}Z{tag}", "界".repeat(510));
    for command in b"x&XrtS?w[U" {
        let mut app = App::new(
            vec![Host {
                id: "demo".into(),
                title: long('H'),
                capabilities: Capabilities::all(),
            }],
            'b',
            24,
        );
        app.enable_updates(Default::default());
        let mut tree = sessions(1);
        tree[0].title = long('S');
        tree[0].tabs[0].title = long('T');
        let Layout::Leaf(p) = &mut tree[0].tabs[0].root else {
            unreachable!()
        };
        p.title = long('P');
        let id = Id::new("demo", "session");
        let targets = [Id::new("demo", 1), Id::new("demo", "tab1")];
        app.event(
            0,
            Event::ClosingSessions(targets.map(|t| (t, id.clone())).into()),
        );
        publish(&mut app, 0, tree, "demo", 1);
        render(&mut app);
        app.notice(&long('N'));
        let frame = render(&mut app);
        assert!(frame.contains("NA") && frame.contains("ZN"));
        tty_bytes(&mut app, &[2, *command]);
        let frame = render(&mut app);
        assert!(!frame.contains("Enlarge"), "{frame}");
        let tag = match command {
            b'x' | b'r' => 'P',
            b'&' | b't' => 'T',
            b'X' | b'S' => 'S',
            b'?' => {
                assert!(frame.contains("Help"));
                app.event(0, Event::Tree(sessions(0)));
                let cancelled = render(&mut app);
                assert!(cancelled.contains("Cancelled") && cancelled.contains("Esc or Enter"));
                continue;
            }
            b'w' => {
                assert!(frame.contains("Switch") && frame.contains("TA") && frame.contains("ZT"));
                continue;
            }
            b'[' => {
                assert!(frame.contains("COPY"));
                continue;
            }
            b'U' => {
                assert!(frame.contains("Update"));
                continue;
            }
            _ => unreachable!(),
        };
        assert!(
            frame.contains(&format!("{tag}A")) && frame.contains(&format!("Z{tag}")),
            "{frame}"
        );
        if b"x&X".contains(command) {
            assert!(frame.contains("y  Close") && frame.contains("Cancel"));
            if *command != b'X' {
                assert!(frame.contains("also closes the session SA") && frame.contains("ZS"));
            }
            let mut narrow = Terminal::new(TestBackend::new(28, 10)).unwrap();
            narrow.draw(|f| app.draw(f)).unwrap();
            let compact: String = narrow
                .backend()
                .buffer()
                .content
                .iter()
                .map(|cell| cell.symbol())
                .collect();
            assert!(
                compact.contains("y Close n Cancel") && compact.contains("Close "),
                "{compact}"
            );
            tty_bytes(&mut app, b"y");
            assert!(
                matches!(app.outbox.last(),Some((_,Request::Close{expected,..})) if expected.contains(&Id::new("demo",1)))
            );
        } else {
            assert!(frame.contains("Type to replace"));
            tty_bytes(&mut app, b"\r");
            assert!(
                !app.outbox
                    .iter()
                    .any(|(_, r)| matches!(r, Request::Rename(..) | Request::RenameTab(..)))
            );
            tty_bytes(&mut app, b"\x02c");
            tty_bytes(&mut app, &[2, *command]);
            let pending = render(&mut app);
            assert!(
                pending.contains("waiting for new destination") && pending.contains("Esc cancel")
            );
            app.input(Input::Key(KeyEvent::new(KeyCode::Esc, Mod::NONE)));
            tty_bytes(&mut app, b"\x02x");
            assert!(render(&mut app).contains("Waiting for destination · Esc to cancel"));
        }
    }
}

#[test]
fn search_editing_has_priority_over_labels_in_narrow_windows() {
    for width in [12, 26, 32, 36, 48] {
        let mut app = tree_app(1);
        app.outbox.clear();
        tty_bytes(&mut app, b"\x02[/tt\x02arge");
        let mut term = Terminal::new(TestBackend::new(width, 8)).unwrap();
        term.draw(|f| app.draw(f)).unwrap();
        let row: String = (0..width)
            .map(|x| term.backend().buffer()[(x, 7)].symbol())
            .collect();
        assert!(row.contains("targe▏t"), "{width} {row}");
        tty_bytes(&mut app, b"\r");
        assert!(input_bytes(&app, 1).is_empty());
    }
}

#[test]
fn sidebar_scroll_moves_the_entire_highlight_offscreen_without_changing_focus() {
    use ratatui::style::Modifier;
    let mut app = tree_app(24);
    let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
    for (wheel, expected) in [
        (None, vec![4]),
        (Some(MouseEventKind::ScrollDown), vec![1]),
        (Some(MouseEventKind::ScrollDown), vec![]),
        (Some(MouseEventKind::ScrollUp), vec![1]),
        (Some(MouseEventKind::ScrollUp), vec![4]),
    ] {
        if let Some(kind) = wheel {
            app.input(Input::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 4,
                modifiers: Mod::NONE,
            }));
        }
        term.draw(|f| app.draw(f)).unwrap();
        let frame = term.backend().buffer();
        let selected = (1..11)
            .filter(|&y| frame[(0, y)].modifier.contains(Modifier::REVERSED))
            .collect::<Vec<_>>();
        assert_eq!(selected, expected);
        if let Some(&y) = selected.first() {
            assert!((0..24).all(|x| frame[(x, y)].modifier.contains(Modifier::REVERSED)));
        }
        assert_eq!(app.focused_id(), Some(&Id::new("demo", 1)));
    }
}
