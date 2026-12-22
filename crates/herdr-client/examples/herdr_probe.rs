//! cargo run --example herdr_probe -- --socket /path/to/session.sock list
//! cargo run --example herdr_probe -- --local follow
//! cargo run --example herdr_probe -- --local attach t3
use corral_herdr::{Attach, Client, Endpoint, Kind, Model, Node, Output};
use crossterm::terminal;
use std::io::{self, Read, Write};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::mpsc,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn describe(m: &Model, id: &str) -> String {
    match m.terminals.get(id) {
        Some(t) => format!(
            "{} {} {}×{} {:?} {:?}",
            id,
            t.state,
            t.cols,
            t.rows,
            t.title,
            t.agent()
        ),
        None => format!("{id} (missing)"),
    }
}
fn tree(m: &Model, node: &Node, depth: usize) {
    let label = match &node.kind {
        Kind::Unknown => "unknown".into(),
        Kind::Row { .. } => "row".into(),
        Kind::Column { .. } => "column".into(),
        Kind::Stack { .. } => "stack".into(),
        Kind::Block { content } => node
            .terminal()
            .map_or_else(|| content.to_string(), |id| describe(m, id)),
    };
    println!("{:width$}{} {label}", "", node.id, width = depth * 2);
    for child in node.children() {
        tree(m, child, depth + 1);
    }
}
fn list(m: &Model) {
    if let Some(error) = &m.layout_error {
        eprintln!("{error}");
    }
    for s in &m.layout.spaces {
        println!("space {} {:?} {:?}", s.id, s.name, s.folder);
        for t in &s.tabs {
            println!("  tab {} {:?}", t.id, t.name);
            tree(m, &t.root, 2);
        }
    }
    for t in &m.unplaced {
        println!("unplaced {}", describe(m, t));
    }
}

struct Raw;
impl Drop for Raw {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}

async fn attach(c: &Client, id: &str) -> Result<()> {
    let (cols, rows) = terminal::size()?;
    let mut handle = c.attach(&Attach::new(id, cols, rows)).await?;
    let mut resize = signal(SignalKind::window_change())?;
    eprintln!("Ctrl-] detaches");
    terminal::enable_raw_mode()?;
    let _raw = Raw;
    // Stdin can remain blocked at PTY exit. An ordinary detached OS thread
    // lets this example return without waiting on a runtime blocking task.
    let (tx, mut rx) = mpsc::channel(8);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut buf = [0u8; 4096];
        while let Ok(n) = input.read(&mut buf) {
            if n == 0 || tx.blocking_send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut out = io::stdout().lock();
    loop {
        tokio::select! {
            chunk=rx.recv()=>{
                let Some(chunk)=chunk else{break};
                if let Some(pos)=chunk.iter().position(|&b|b==0x1d) {
                    if pos>0 {handle.input(&chunk[..pos]).await?;}
                    break;
                }
                handle.input(&chunk).await?;
            }
            item=handle.recv()=>match item? {
                Output::Data(bytes)=>{out.write_all(&bytes)?;out.flush()?;}
                Output::Closed(_)=>return Ok(()),
                _=>{}
            },
            Some(())=resize.recv()=>{
                let (cols,rows)=terminal::size()?;
                handle.resize(cols,rows).await?;
            }
            _=tokio::signal::ctrl_c()=>break,
        }
    }
    handle.detach().await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let ep = match args.next().as_deref() {
        Some("--socket") => Endpoint::Unix(args.next().ok_or("missing socket")?.into()),
        Some("--local") => Endpoint::local()?,
        _ => {
            return Err(
                "usage: probe (--socket PATH | --local) [list | follow | attach ID]".into(),
            );
        }
    };
    let c = ep.connect().await?;
    match args.next().as_deref() {
        None | Some("list") => list(&c.model().await?.0),
        Some("follow") => {
            let (m, mut events) = c.model().await?;
            list(&m);
            loop {
                tokio::select! {
                    e=events.recv()=>println!("{:?}",e?),
                    _=tokio::signal::ctrl_c()=>break,
                }
            }
        }
        Some("attach") => attach(&c, &args.next().ok_or("missing terminal id")?).await?,
        _ => return Err("expected list, follow or attach ID".into()),
    }
    Ok(())
}
