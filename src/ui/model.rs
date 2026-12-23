//! Differential test of input ownership, without a PTY, renderer or server.
//! The reference commits each operation instantly. The simulated adapter
//! schedules the layout, RPC outcome and first paint independently, including
//! between paste chunks. Check the complete ordered transcript, not just focus.
use super::*;
use tokio::time::advance;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    Close,
    Deny,
    Fail,
    Cancel,
    Create,
    CreateFail,
    Restore,
    Remove,
    Exit,
    Disconnect,
    Stale,
    Switch,
    Navigate,
    InterruptedClose,
    PendingLoss,
    CloseSwitch,
    CloseCreate,
    Race,
    Vanish,
    AfterCreate,
    QueueStale,
    QueueDisconnect,
    RestoreFail,
    Repair,
    Resume,
    AutoRepair,
}
#[derive(Clone, Copy, Debug)]
enum Action {
    Text(char),
    PasteStart,
    PasteBody,
    PasteEnd,
    Return,
    Begin,
    Tree,
    Reply,
    Attach,
    Recover,
    Interrupt,
    Choose,
    Spawn,
    SpawnReply,
    Next,
    Acknowledge,
    Notice,
    Overlay(char),
}
use Action::*;
use Change::*;

struct Random(u64);
impl Random {
    fn pick(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 as usize % n
    }
}

fn id(n: u8) -> Id {
    Id::new("sim", n)
}
fn layout(n: u8, restore: bool) -> Layout {
    let mut pane = id(n);
    pane.restore = restore;
    Layout::Leaf(Pane {
        id: pane,
        title: format!("program{n}"),
        cwd: None,
        status: Agent::Idle,
        attention: false,
    })
}
fn tab(n: u8, restore: bool) -> Tab {
    Tab {
        id: Id::new("sim", format!("tab{n}")),
        title: format!("window{n}"),
        root: layout(n, restore),
        focused: None,
    }
}
fn session(n: u8, tabs: Vec<Tab>) -> Session {
    Session {
        id: Id::new("sim", format!("s{n}")),
        title: format!("session{n}"),
        tabs,
    }
}
struct Case {
    change: Change,
    close: char,
    native: bool,
    steps: Vec<(u64, Action)>,
}
impl Case {
    fn new(seed: u64) -> Self {
        let mut rng = Random(seed);
        let choices = [
            Close,
            Deny,
            Fail,
            Cancel,
            Create,
            CreateFail,
            Restore,
            Remove,
            Exit,
            Disconnect,
            Stale,
            Switch,
            Navigate,
            InterruptedClose,
            PendingLoss,
            CloseSwitch,
            CloseCreate,
            Race,
            Vanish,
            AfterCreate,
            QueueStale,
            QueueDisconnect,
            RestoreFail,
            Repair,
            Resume,
            AutoRepair,
        ];
        let change = choices[rng.pick(choices.len())];
        let close = ['x', '&', 'X'][rng.pick(3)];
        let mut ops = vec![Text('a')];
        for _ in 0..rng.pick(5) {
            ops.push(Overlay(['?', 'r', 't', 'S', 'w', '['][rng.pick(6)]));
        }
        ops.push(Begin);
        let start = ops.len();
        ops.extend([
            Text('e'),
            Text('c'),
            PasteStart,
            PasteBody,
            PasteEnd,
            Text('!'),
            Return,
        ]);
        if change == CloseCreate {
            ops.insert(start + 1, Spawn);
        }
        if matches!(change, AfterCreate) {
            for _ in 0..1 + rng.pick(4) {
                let slot = [start + 1, start + 2, ops.len() - 1][rng.pick(3)];
                ops.insert(slot, Next);
            }
        }
        if change == CloseSwitch {
            ops.insert(start + 1, Choose);
        }
        if matches!(
            change,
            Close | Create | PendingLoss | Navigate | Switch | CloseSwitch
        ) {
            let index = start + [1, 2, ops.len() - start - 2][rng.pick(3)];
            ops.insert(index, Overlay(['?', 'w', 'r', 't', 'S'][rng.pick(5)]));
        }
        if matches!(change, Repair | Resume | AutoRepair) {
            ops.truncate(start);
            ops.extend([Interrupt, Recover, PasteEnd]);
            if change != AutoRepair {
                ops.extend([Text('d'), Overlay('?')]);
            }
        }
        let mut replies = match change {
            Close | CloseSwitch | CloseCreate | Race => vec![Tree, Reply],
            QueueStale | QueueDisconnect => vec![Interrupt, Recover],
            RestoreFail | Fail | CreateFail => vec![Reply],
            Create | PendingLoss | AfterCreate => vec![Tree, Reply, Attach],
            Restore => vec![Tree, Attach],
            Disconnect | Stale | InterruptedClose => vec![Recover],
            _ => vec![],
        };
        if matches!(change, Close | CloseSwitch | CloseCreate | Race) && rng.pick(2) == 0 {
            replies.reverse();
        }
        if matches!(change, Create | PendingLoss | AfterCreate) && rng.pick(2) == 1 {
            replies.swap(1, 2);
        }
        for _ in 0..rng.pick(9) {
            let n = [start + 1, ops.len() - 1][rng.pick(2)];
            if !matches!(change, Repair | Resume | AutoRepair) {
                ops.insert(n, Text((b'f' + rng.pick(17) as u8) as char));
            }
        }
        let mut at = start
            + usize::from(matches!(
                change,
                Disconnect | Stale | InterruptedClose | QueueStale | QueueDisconnect
            ));
        for op in replies {
            at += rng.pick(ops.len() + 1 - at);
            ops.insert(at, op);
            at += 1;
        }
        if change == CloseCreate {
            // The dependent request can only leave after both close events.
            at = at.max(ops.iter().position(|op| matches!(op, Spawn)).unwrap() + 1);
            for op in [SpawnReply, Attach] {
                at += rng.pick(ops.len() + 1 - at);
                ops.insert(at, op);
                at += 1;
            }
        }
        // Non-input UI changes are legal even in the middle of a paste.
        for _ in 0..rng.pick(4) {
            let n = rng.pick(ops.len());
            ops.insert(n, Notice);
        }
        ops.extend([Acknowledge, Text('z'), Return]);
        let steps = ops
            .into_iter()
            .map(|op| {
                let delay = match op {
                    Acknowledge => 300,
                    Notice => 0,
                    Reply | SpawnReply | Attach | Tree | Recover => rng.pick(5000),
                    _ => rng.pick(140),
                };
                (delay as u64, op)
            })
            .collect();
        Self {
            change,
            close,
            native: rng.pick(2) == 0,
            steps,
        }
    }
    fn initial(&self) -> Vec<Session> {
        let mut t = tab(1, false);
        let mut s = vec![session(
            1,
            vec![
                t.clone(),
                tab(2, matches!(self.change, Restore | RestoreFail)),
            ],
        )];
        if matches!(
            self.change,
            Close
                | CloseSwitch
                | Race
                | Vanish
                | CloseCreate
                | Remove
                | Exit
                | Fail
                | Deny
                | Cancel
                | InterruptedClose
        ) {
            match self.close {
                'x' => {
                    t.root = Layout::Split {
                        id: Id::new("sim", "split"),
                        axis: Axis::Columns,
                        ratio: 500,
                        first: Box::new(t.root),
                        second: Box::new(layout(2, false)),
                    };
                    s[0].tabs = vec![t];
                }
                'X' => s = vec![session(1, vec![t]), session(2, vec![tab(2, false)])],
                _ => {}
            }
        }
        s
    }
    fn remaining(&self) -> Vec<Session> {
        let mut t = tab(2, false);
        if self.close == 'x' {
            t.id = Id::new("sim", "tab1");
        }
        vec![session(if self.close == 'X' { 2 } else { 1 }, vec![t])]
    }
}

// The reference knows no pending requests or implementation queues. It
// chooses the owner once per run, or rejects the run until acknowledgement.
struct Reference {
    pane: u8,
    blocked: bool,
    bytes: Vec<(Id, u8)>,
}
impl Reference {
    fn apply(&mut self, change: Change, action: Action) {
        match action {
            Begin => match change {
                Close | CloseSwitch | CloseCreate | Switch | Navigate => self.pane = 2,
                Restore | Create | PendingLoss | AfterCreate => self.pane = 3,
                Race | Vanish | Remove | Exit => {
                    self.pane = 2;
                    self.blocked = true;
                }
                Deny | Fail | CreateFail | Disconnect | Stale | InterruptedClose => {
                    self.blocked = true
                }
                Cancel => {}
                QueueStale | QueueDisconnect | RestoreFail => self.blocked = true,
                Repair | Resume | AutoRepair => {
                    self.blocked = true;
                    self.bytes
                        .extend(b"\x1b[200~HEAD".iter().map(|&b| (id(1), b)));
                }
            },
            Spawn => self.pane = 3,
            Next => self.pane = self.pane % 3 + 1,
            Recover if change == AutoRepair => {
                self.bytes.extend(b"\x1b[201~".iter().map(|&b| (id(1), b)))
            }
            Acknowledge => {
                self.blocked = false;
                if change == Repair {
                    self.bytes.extend(b"\x1b[201~".iter().map(|&b| (id(1), b)));
                }
            }
            _ if !self.blocked => {
                let text = match action {
                    Text(c) => c.to_string(),
                    Return => "\r".into(),
                    PasteBody => "ho".into(),
                    _ => return,
                };
                self.bytes.extend(text.bytes().map(|b| (id(self.pane), b)));
            }
            _ => {}
        }
    }
}

fn key(app: &mut App, c: char) {
    // A frame has presented the current overlay before the next press.
    app.presented = true;
    let event = match c {
        '\x02' => KeyEvent::new(K::Char('b'), Mod::CONTROL),
        '\r' => KeyEvent::new(K::Enter, Mod::NONE),
        '\x1b' => KeyEvent::new(K::Esc, Mod::NONE),
        _ => KeyEvent::new(K::Char(c), Mod::NONE),
    };
    app.input(Input::Key(event))
}
fn command(app: &mut App, c: char) {
    key(app, '\x02');
    key(app, c);
}
fn attach(app: &mut App, pane: Id) {
    let size = Size::new(20, 5);
    app.attached.insert(pane.clone(), size);
    app.screens.insert(pane.clone(), Screen::new(size));
    app.opening.insert(pane.clone(), 1);
    app.event(0, Event::Attached(pane, Ok(())));
}

async fn run(case: &Case, steps: &[(u64, Action)]) -> Result<(), String> {
    let mut app = App::new(
        vec![Host {
            id: "sim".into(),
            title: "sim".into(),
            capabilities: Cap::all(),
        }],
        'b',
        24,
    );
    app.enhanced_keyboard = true;
    app.servers[0].native_paste =
        case.native && !matches!(case.change, Repair | Resume | AutoRepair);
    app.event(0, Event::Connection(Connection::Connected));
    app.event(0, Event::Tree(case.initial()));
    let mut second = id(2);
    second.restore = matches!(case.change, Restore | RestoreFail);
    attach(&mut app, id(1));
    attach(&mut app, second.clone());
    let mut model = Reference {
        pane: 1,
        blocked: false,
        bytes: vec![],
    };
    let mut actual = vec![];
    let mut token = None;
    let mut warned = false;
    for &(ms, action) in steps {
        advance(Duration::from_millis(ms)).await;
        app.tick();
        model.apply(case.change, action);
        match action {
            Text(c) => key(&mut app, c),
            Return => key(&mut app, '\r'),
            PasteStart => app.outer(input::Outer::PasteStart),
            PasteBody => app.outer(input::Outer::Paste("ho".into())),
            PasteEnd => app.outer(input::Outer::PasteEnd),
            Notice => app.notice("unrelated diagnostic"),
            Overlay(c) => {
                command(&mut app, c);
                if c == '[' {
                    key(&mut app, '/');
                }
                if c != '?' {
                    for ch in "tt\x02arge".chars() {
                        key(&mut app, ch);
                    }
                    if c != 'w' {
                        key(&mut app, '\r');
                    }
                }
                if matches!(c, 'w' | '?' | '[') {
                    key(&mut app, '\x1b');
                }
            }
            Begin => match case.change {
                Close | CloseSwitch | CloseCreate | Race | Fail | Deny | Cancel
                | InterruptedClose => {
                    if case.change == Deny {
                        app.event(0, Event::Limits([(id(1), Cap::INPUT)].into()));
                    }
                    command(&mut app, case.close);
                    key(&mut app, if case.change == Cancel { 'n' } else { 'y' });
                    if case.change == InterruptedClose {
                        app.event(
                            0,
                            Event::Connection(Connection::Disconnected("lost".into())),
                        );
                    }
                }
                Vanish => {
                    command(&mut app, case.close);
                    app.event(0, Event::Tree(case.remaining()));
                    key(&mut app, 'y');
                }
                Remove | Exit => {
                    if case.change == Exit {
                        app.event(0, Event::ProgramExited(id(1)));
                    }
                    app.event(0, Event::Tree(case.remaining()));
                }
                Create | CreateFail | PendingLoss | AfterCreate => command(&mut app, 'c'),
                Restore | RestoreFail => {
                    command(&mut app, 'n');
                    key(&mut app, '\r');
                }
                Disconnect => app.event(
                    0,
                    Event::Connection(Connection::Disconnected("lost".into())),
                ),
                Stale => app.event(0, Event::Stale(id(1), Some("stale".into()))),
                Switch => {
                    command(&mut app, 'w');
                    for ch in "window2\r".chars() {
                        key(&mut app, ch);
                    }
                }
                Repair | Resume | AutoRepair => {
                    app.event(
                        0,
                        Event::Terminal(id(1), Output::Live(b"\x1b[?2004h".to_vec())),
                    );
                    app.outer(input::Outer::PasteStart);
                    app.outer(input::Outer::Paste("HEAD".into()));
                    if case.change == AutoRepair {
                        app.event(0, Event::PasteBoundary(id(1), true));
                    }
                }
                QueueStale | QueueDisconnect => app.event(0, Event::InputBlocked(id(1), true)),
                Navigate => command(&mut app, 'n'),
            },
            Tree => match case.change {
                Close | CloseSwitch | Race | CloseCreate => {
                    app.event(0, Event::Tree(case.remaining()))
                }
                Restore => {
                    app.event(0, Event::Restoring(second.clone(), id(3)));
                    app.event(
                        0,
                        Event::Tree(vec![session(1, vec![tab(1, false), tab(3, false)])]),
                    );
                }
                _ => {
                    let mut tree = case.initial();
                    if case.change == PendingLoss {
                        tree[0].tabs.remove(0);
                    }
                    tree[0].tabs.push(tab(3, false));
                    app.event(0, Event::Tree(tree));
                }
            },
            Reply if case.change == RestoreFail => {
                app.event(0, Event::Error("failed restore".into()))
            }
            Reply => {
                let Some(token) = token else {
                    return Err("request missing".into());
                };
                app.event(
                    0,
                    match case.change {
                        Close | CloseSwitch | CloseCreate => Event::Closed(token, Ok(())),
                        Race | Fail => Event::Closed(token, Err("refused".into())),
                        CreateFail => Event::Created(token, Err("failed".into())),
                        _ => Event::Created(token, Ok(id(3))),
                    },
                );
            }
            Spawn => command(&mut app, 'c'),
            Next => command(&mut app, 'n'),
            SpawnReply => {
                let Some(token) = token else {
                    return Err("missing dependent creation".into());
                };
                if token == 1 {
                    return Err("creation not issued after close".into());
                }
                let mut tree = case.remaining();
                tree[0].tabs.push(tab(3, false));
                app.event(0, Event::Tree(tree));
                app.event(0, Event::Created(token, Ok(id(3))));
            }
            Attach => attach(&mut app, id(3)),
            Choose => {
                command(&mut app, 'w');
                for ch in "program2\r".chars() {
                    key(&mut app, ch);
                }
            }
            Interrupt if case.change == QueueStale => {
                app.event(0, Event::Stale(id(1), Some("lost".into())))
            }
            Interrupt => app.event(0, Event::Connection(Connection::Reconnecting)),
            Recover => {
                if matches!(case.change, Stale | QueueStale) {
                    app.event(0, Event::Stale(id(1), None));
                } else {
                    app.event(0, Event::Connection(Connection::Connected));
                    app.event(0, Event::Tree(case.initial()));
                    attach(&mut app, id(1));
                    if let Some(t) = token {
                        app.event(0, Event::Closed(t, Ok(())));
                    }
                }
            }
            Acknowledge => {
                match case.change {
                    Repair => command(&mut app, ']'),
                    Resume => command(&mut app, '!'),
                    QueueStale | QueueDisconnect => command(&mut app, 'z'),
                    RestoreFail => command(&mut app, 'p'),
                    _ => {}
                }
                if model.pane == 1 && case.change == Deny {
                    app.event(0, Event::Limits(HashMap::new()));
                }
                if matches!(
                    case.change,
                    Deny | Fail
                        | CreateFail
                        | Stale
                        | Disconnect
                        | InterruptedClose
                        | Remove
                        | Race
                        | Vanish
                ) {
                    command(&mut app, 'z');
                }
            }
        }
        if matches!(action, Begin) {
            warned = false;
        }
        warned |= app.focus_guard.is_some()
            || app.route.discard_line
            || app
                .message
                .as_ref()
                .is_some_and(|(s, _)| s != "unrelated diagnostic");
        for (_, req) in std::mem::take(&mut app.outbox) {
            match req {
                Request::Close { token: t, .. } | Request::Create(t, _) => token = Some(t),
                Request::Input(owner, b) => {
                    actual.extend(b.into_iter().map(|v| (owner.clone(), v)))
                }
                Request::Paste(owner, s) => actual.extend(s.bytes().map(|v| (owner.clone(), v))),
                _ => {}
            }
        }
        if !model.bytes.starts_with(&actual) {
            return Err(format!(
                "after {action:?}, expected {:?}, got {:?}",
                model.bytes, actual
            ));
        }
    }
    if actual != model.bytes || app.waiting_for_input() || app.focused_id() != Some(&id(model.pane))
    {
        return Err(format!(
            "expected {:?}, got {:?}, focus {:?}",
            model.bytes,
            actual,
            app.focused_id()
        ));
    }
    if matches!(
        case.change,
        Deny | Fail
            | CreateFail
            | Disconnect
            | Stale
            | InterruptedClose
            | QueueDisconnect
            | QueueStale
            | RestoreFail
            | Race
            | Vanish
            | Remove
            | Exit
    ) && !warned
    {
        return Err("discard without notice".into());
    }
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn input_destination_model() {
    for seed in 1..=16384 {
        let case = Case::new(seed);
        if run(&case, &case.steps).await.is_err() {
            // Delete independent noise and text while keeping the event
            // protocol (including paste delimiters) valid for reproduction.
            let mut short = case.steps.clone();
            for i in (0..short.len()).rev() {
                if matches!(
                    short[i].1,
                    Notice | Overlay(_) | Next | Text('a' | 'c' | '!' | 'f'..='z')
                ) {
                    let mut candidate = short.clone();
                    candidate.remove(i);
                    if run(&case, &candidate).await.is_err() {
                        short = candidate;
                    }
                }
            }
            let reason = run(&case, &short).await.unwrap_err();
            panic!(
                "seed {seed}, {:?} {}, native={} {short:?}: {reason}",
                case.change, case.close, case.native
            );
        }
    }
}
