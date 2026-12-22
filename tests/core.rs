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
