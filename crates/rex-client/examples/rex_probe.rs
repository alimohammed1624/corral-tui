//! cargo run --example rex_probe -- /absolute/path/server.sock [list|follow|attach BLOCK_ID]
//! Raw attach writes untrusted program output to this terminal. Use only with
//! trusted blocks, preferably in a disposable terminal. Ctrl-] detaches.
use corral_rex::{Client, Model, Node, TerminalEvent, Transport};
use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
use std::io::{self, Read, Write};
use tokio::sync::mpsc;

fn tree(node: &Node, depth: usize) {
    let indent = "  ".repeat(depth);
    if let Some(split) = &node.split {
        println!("{indent}{} {:.0}%", split.direction, 100. * split.ratio);
        tree(&split.before, depth + 1);
        tree(&split.after, depth + 1);
    } else if let Some(id) = &node.block_id {
        println!("{indent}{id}");
    }
}

fn list(model: &Model) {
    for s in &model.sessions {
        println!("{} {:?}", s.session_id, s.label);
        for w in &s.windows {
            println!("  {} {:?}", w.window_id, w.label);
            for layer in &w.layers {
                println!("    {:?} {:?}", layer.kind, layer.bounds);
                if let Some(node) = &layer.layout {
                    tree(node, 3);
                }
                for b in &layer.blocks {
                    println!(
                        "      {} {:?} {:?} {:?}",
                        b.block_id, b.label, b.title, b.programs
                    );
                }
            }
        }
    }
}

struct Raw;
impl Drop for Raw {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = io::stdout().write_all(b"\x1b[?1049l\x1b[?25h\x1b[?2004l\x1b[0m\r\n");
    }
}

async fn attach(client: &Client, bid: &str) -> Result<(), Box<dyn std::error::Error>> {
    let sid = client
        .model()
        .borrow()
        .find_block(bid)
        .ok_or("unknown block")?
        .0
        .session_id
        .clone();
    let mut stream = client.terminal(&sid, bid).await?;
    enable_raw_mode()?;
    let _raw = Raw;
    // A blocking stdin read on a tokio worker would hold runtime shutdown open.
    let (tx, mut rx) = mpsc::channel(4);
    std::thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut bytes = [0; 4096];
        while let Ok(n) = input.read(&mut bytes) {
            if n == 0 || tx.blocking_send(bytes[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut pending = Vec::new();
    loop {
        tokio::select! {
            input=rx.recv()=>{
                let Some(bytes)=input else{break};
                if bytes.contains(&0x1d){break}
                pending.extend(bytes);
                let valid=match std::str::from_utf8(&pending){
                    Ok(s)=>s.len(),
                    Err(e) if e.error_len().is_none()=>e.valid_up_to(),
                    Err(e)=>return Err(e.into())
                };
                if valid!=0{
                    client.write(&sid,bid,std::str::from_utf8(&pending[..valid])?).await?;
                    pending.drain(..valid);
                }
            }
            event=stream.recv()=>{
                let Some(event)=event else{break};
                match event?{
                    TerminalEvent::Snapshot(s)=>io::stdout().write_all(&s.vt)?,
                    TerminalEvent::Output(bytes)=>io::stdout().write_all(&bytes)?,
                    TerminalEvent::ChildExited(_)=>break,
                    _=>continue,
                }
                io::stdout().flush()?;
            }
        }
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = args
        .next()
        .ok_or("usage: probe SOCKET [list|follow|attach BLOCK_ID]")?;
    let client = Client::connect(Transport::unix(path)).await?;
    match args.next().as_deref() {
        None | Some("list") => list(&client.model().borrow()),
        Some("follow") => {
            let mut events = client.events();
            let mut state = client.connection();
            list(&client.model().borrow());
            loop {
                tokio::select! {
                    _=tokio::signal::ctrl_c()=>break,
                    event=events.recv()=>println!("{:?}",event?),
                    change=state.changed()=>{change?;println!("{:?}",state.borrow_and_update());}
                }
            }
        }
        Some("attach") => attach(&client, &args.next().ok_or("missing block id")?).await?,
        _ => return Err("unknown command".into()),
    }
    Ok(())
}
