use crate::{Client, Error, ProgramStatus, Result, Session, SessionSummary, model::nullable};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug)]
pub enum CloseTarget<'a> {
    Session,
    Window(&'a str),
    Block(&'a str),
}

#[derive(Debug, Deserialize)]
pub struct CreatedSession {
    pub session_id: String,
    #[serde(default, deserialize_with = "nullable")]
    pub initial_windows: Vec<CreatedWindow>,
}
#[derive(Debug, Deserialize)]
pub struct CreatedWindow {
    pub window_id: String,
    pub block_ids: Vec<String>,
    pub revision: u64,
}
#[derive(Debug, Deserialize)]
pub struct CreatedSplit {
    pub anchor_id: String,
    pub block_ids: Vec<String>,
    pub split_ids: Vec<String>,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Horizontal,
    Vertical,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Side {
    Before,
    After,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Ownership {
    Request,
    Take,
}
#[derive(Clone, Copy, Debug, Serialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KeyAction {
    #[default]
    Press,
    Repeat,
    Release,
}
#[derive(Clone, Debug, Serialize, Default)]
pub struct Key {
    pub key: String,
    pub mods: String,
    pub consumed_mods: String,
    pub text: String,
    pub unshifted_codepoint: u32,
    pub composing: bool,
    pub action: KeyAction,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum MouseAction {
    Press,
    Release,
    Motion,
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Middle,
    Right,
}
/// Mouse coordinates are zero-based cells. Negative delta_y scrolls up.
#[derive(Debug, Serialize)]
#[serde(tag = "type", content = "payload", rename_all = "snake_case")]
pub enum Input<'a> {
    Paste {
        text: &'a str,
    },
    Focus {
        action: Focus,
    },
    Mouse {
        action: MouseAction,
        #[serde(skip_serializing_if = "Option::is_none")]
        button: Option<Button>,
        x: u16,
        y: u16,
        mods: &'a str,
    },
    Wheel {
        x: u16,
        y: u16,
        delta_x: i32,
        delta_y: i32,
    },
    Key(&'a Key),
}
#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Focus {
    In,
    Out,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Size {
    #[serde(alias = "cols")]
    pub columns: u16,
    pub rows: u16,
    #[serde(default)]
    pub cell_width_px: u16,
    #[serde(default)]
    pub cell_height_px: u16,
    pub owner: Option<String>,
}

pub fn shell_layout() -> Value {
    json!({"block":{"flavor":"com.superlogical.terminal.shell"}})
}

impl Client {
    async fn typed<T: DeserializeOwned>(&self, method: &str, args: Value) -> Result<T> {
        Ok(serde_json::from_value(
            self.call(method, args).await?.payload,
        )?)
    }
    async fn op(&self, method: &str, args: Value) -> Result<()> {
        self.call(method, args).await.map(|_| ())
    }
    pub async fn list(&self) -> Result<Vec<SessionSummary>> {
        let r = self.call("session.list", json!({})).await?;
        Ok(serde_json::from_value::<Option<_>>(r.payload["sessions"].clone())?.unwrap_or_default())
    }
    pub async fn view(&self, sid: &str) -> Result<Session> {
        self.typed("session.view", json!({"session_id":sid})).await
    }
    pub async fn attach(&self, sid: &str) -> Result<Session> {
        let r = self
            .call("session.attach", json!({"session_id":sid}))
            .await?;
        Ok(serde_json::from_value(r.payload["view"].clone())?)
    }
    pub async fn detach(&self, sid: &str) -> Result<()> {
        self.op("session.detach", json!({"session_id":sid})).await
    }
    pub async fn create(&self, label: &str) -> Result<CreatedSession> {
        self.create_with_layout(label, shell_layout()).await
    }
    pub async fn create_with_layout(&self, label: &str, layout: Value) -> Result<CreatedSession> {
        self.typed(
            "session.create",
            json!({"label":label,"initial_windows":[{"layout":layout}]}),
        )
        .await
    }
    /// Check all layers, then close only confirmed IDs. Rex removes a window
    /// with its last block but leaves the session, even if it's empty.
    pub async fn close_checked(
        &self,
        sid: &str,
        target: CloseTarget<'_>,
        expected: &HashSet<&str>,
    ) -> Result<()> {
        self.close_selection(sid, target, expected, false).await
    }

    /// The user also confirmed removal of the containing session.
    pub async fn close_last(
        &self,
        sid: &str,
        target: CloseTarget<'_>,
        expected: &HashSet<&str>,
    ) -> Result<()> {
        self.close_selection(sid, target, expected, true).await
    }

    async fn close_selection(
        &self,
        sid: &str,
        target: CloseTarget<'_>,
        expected: &HashSet<&str>,
        last: bool,
    ) -> Result<()> {
        let fresh = self.view(sid).await?;
        if last
            && (fresh.windows.len() != 1
                || fresh.blocks().count() != expected.len()
                || expected.is_empty())
        {
            return Err(Error::SelectionChanged);
        }
        let mut actual = HashSet::new();
        let mut found = matches!(target, CloseTarget::Session);
        for window in &fresh.windows {
            if let CloseTarget::Window(id) = target {
                if id != window.window_id {
                    continue;
                }
                found = true;
            }
            for block in window.layers.iter().flat_map(|l| &l.blocks) {
                if let CloseTarget::Block(id) = target
                    && id != block.block_id
                {
                    continue;
                }
                found = true;
                actual.insert(block.block_id.as_str());
            }
        }
        if !found || actual != *expected {
            return Err(Error::SelectionChanged);
        }
        if !last && let CloseTarget::Block(id) = target {
            return self.close_block(sid, id).await;
        }
        if let CloseTarget::Window(id) = target
            && expected.is_empty()
        {
            return self.close_window(sid, id).await;
        }
        // Drain every started close even on partial failure. Never retry a
        // failed batch by destroying the containing window or session.
        use futures_util::{StreamExt, stream::FuturesUnordered};
        let mut pending = FuturesUnordered::new();
        let mut ids = expected.iter();
        let mut outcome = Ok(());
        loop {
            while pending.len() < 16 {
                let Some(id) = ids.next() else { break };
                pending.push(self.close_block(sid, id));
            }
            let Some(result) = pending.next().await else {
                break;
            };
            outcome = outcome.and(result);
        }
        outcome?;
        if !last && let CloseTarget::Window(id) = target {
            return if self
                .view(sid)
                .await?
                .windows
                .iter()
                .any(|w| w.window_id == id)
            {
                Err(Error::BlocksKept)
            } else {
                Ok(())
            };
        }
        // session.view omits detached blocks. Check both immediately before
        // the last, necessarily unconditional, empty-session destroy.
        #[derive(Deserialize)]
        struct Blocks {
            #[serde(default, deserialize_with = "nullable")]
            blocks: Vec<serde::de::IgnoredAny>,
        }
        #[derive(Deserialize)]
        struct Clients {
            clients: Vec<Peer>,
        }
        #[derive(Deserialize)]
        struct Peer {
            client_id: String,
        }
        let (view, all, peers) = tokio::try_join!(biased;
            self.view(sid),
            self.typed::<Blocks>("session.list_blocks", json!({"session_id":sid})),
            async { self.typed::<Clients>("client.list",json!({"session_id":sid})).await.map_err(|_|Error::SessionUncertain) }
        )?;
        if !view.windows.is_empty() || !all.blocks.is_empty() {
            return Err(Error::BlocksKept);
        }
        match &*self.connection().borrow() {
            crate::Connection::Connected { client_id, .. } if !client_id.is_empty() => {
                if peers
                    .clients
                    .iter()
                    .any(|peer| peer.client_id != *client_id)
                {
                    return Err(Error::SessionShared);
                }
            }
            _ => return Err(Error::SessionUncertain),
        }
        self.destroy_empty(sid).await
    }

    pub async fn destroy(&self, sid: &str) -> Result<()> {
        self.op("session.destroy", json!({"session_id":sid})).await
    }
    pub async fn new_window(&self, sid: &str, label: &str, focus: bool) -> Result<CreatedWindow> {
        self.new_window_from(sid, label, focus, None).await
    }

    // Read process.cwd at creation time. OSC 7 is optional, can be stale,
    // and may contain a file URL for an entirely different host.
    async fn shell_from(&self, sid: &str, source: Option<&str>) -> Value {
        let mut layout = shell_layout();
        if let Some(bid) = source
            && let Ok(process) = self.terminal_call(sid, bid, "process", json!({})).await
            && process["last_exit"].is_null()
            && let Some(cwd) = ["foreground", "child"]
                .iter()
                .find_map(|key| process[*key]["cwd"].as_str().filter(|s| !s.is_empty()))
        {
            layout["block"]["options"] = json!({"cwd":cwd});
        }
        layout
    }

    pub async fn new_window_from(
        &self,
        sid: &str,
        label: &str,
        focus: bool,
        source: Option<&str>,
    ) -> Result<CreatedWindow> {
        let layout = self.shell_from(sid, source).await;
        self.typed(
            "session.new_window",
            json!({"session_id":sid,"window_label":label,"layout":layout,"focus":focus}),
        )
        .await
    }
    pub async fn new_split(
        &self,
        sid: &str,
        anchor: &str,
        direction: Direction,
        side: Side,
        focus: bool,
    ) -> Result<CreatedSplit> {
        let layout = self.shell_from(sid, Some(anchor)).await;
        self.typed(
            "session.new_split",
            json!({
                "session_id":sid, "anchor_id":anchor, "direction":direction,
                "side":side, "layout":layout, "focus":focus
            }),
        )
        .await
    }
    pub async fn focus_block(&self, sid: &str, bid: &str) -> Result<()> {
        self.op(
            "session.focus_block",
            json!({"session_id":sid,"block_id":bid}),
        )
        .await
    }
    pub async fn focus_window(&self, sid: &str, wid: &str) -> Result<()> {
        self.op(
            "session.focus_window",
            json!({"session_id":sid,"window_id":wid}),
        )
        .await
    }
    pub async fn zoom_block(&self, sid: &str, bid: &str, zoom: bool) -> Result<()> {
        self.op(
            "session.zoom_block",
            json!({"session_id":sid,"block_id":bid,"zoom":zoom}),
        )
        .await
    }
    pub async fn resize_pane(
        &self,
        sid: &str,
        before: &str,
        after: &str,
        direction: Direction,
        ratio: f64,
    ) -> Result<()> {
        self.op(
            "session.resize_pane",
            json!({
                "session_id":sid, "before_block_id":before, "after_block_id":after,
                "direction":direction, "ratio":ratio
            }),
        )
        .await
    }
    pub async fn set_label(&self, sid: &str, label: &str) -> Result<()> {
        self.op("session.set_label", json!({"session_id":sid,"label":label}))
            .await
    }
    pub async fn set_window_label(&self, sid: &str, wid: &str, label: &str) -> Result<()> {
        self.op(
            "session.set_window_label",
            json!({"session_id":sid,"window_id":wid,"label":label}),
        )
        .await
    }
    pub async fn set_block_label(&self, sid: &str, bid: &str, label: &str) -> Result<()> {
        self.op(
            "session.set_block_label",
            json!({"session_id":sid,"block_id":bid,"label":label}),
        )
        .await
    }
    pub async fn close_window(&self, sid: &str, wid: &str) -> Result<()> {
        self.op(
            "session.close_window",
            json!({"session_id":sid,"window_id":wid}),
        )
        .await
    }
    pub async fn close_block(&self, sid: &str, bid: &str) -> Result<()> {
        self.op("block.close", json!({"session_id":sid,"block_id":bid}))
            .await
    }
    /// Requires an actual session attachment. Request queues behind existing owners.
    pub async fn own_block(&self, sid: &str, bid: &str, mode: Ownership) -> Result<Option<String>> {
        Ok(self.own_block_at(sid, bid, mode).await?.0)
    }
    /// Return the control event sequence covered by the reply as well as
    /// the current owner, so subscribers can discard superseded changes.
    pub async fn own_block_at(
        &self,
        sid: &str,
        bid: &str,
        mode: Ownership,
    ) -> Result<(Option<String>, u64)> {
        let r = self
            .call(
                "session.own_block",
                json!({"session_id":sid,"block_ids":[bid],"mode":mode}),
            )
            .await?;
        Ok((
            r.payload["blocks"][0]["owner"].as_str().map(str::to_owned),
            r.seq,
        ))
    }
    pub async fn disown_block(&self, sid: &str, bid: &str) -> Result<()> {
        self.op(
            "session.disown_block",
            json!({"session_id":sid,"block_ids":[bid]}),
        )
        .await
    }
    /// Allows Rex key bindings to intercept the key. Returns whether they handled it.
    pub async fn key(&self, sid: &str, bid: &str, key: &Key) -> Result<bool> {
        let r = self
            .call(
                "client.key",
                json!({"session_id":sid,"block_id":bid,"key":key}),
            )
            .await?;
        Ok(r.payload["handled"] == true)
    }
    /// Direct, ordered input bypassing Rex key bindings.
    pub async fn input(&self, sid: &str, bid: &str, event: Input<'_>) -> Result<()> {
        self.op(
            "block.event",
            json!({"session_id":sid,"block_id":bid,"event":event}),
        )
        .await
    }
    async fn terminal_call(
        &self,
        sid: &str,
        bid: &str,
        method: &str,
        args: Value,
    ) -> Result<Value> {
        Ok(self
            .call(
                &format!("com.superlogical.terminal.{method}"),
                json!({"session_id":sid,"block_id":bid,"args":args}),
            )
            .await?
            .payload)
    }
    /// Sets this viewer's defaults, subject to the server's ownership rules.
    /// OSC overrides set by programs remain part of the terminal state.
    pub async fn set_theme(&self, sid: &str, bid: &str, theme: &crate::Theme) -> Result<()> {
        self.terminal_call(sid, bid, "set_theme", serde_json::to_value(theme)?)
            .await
            .map(|_| ())
    }
    pub async fn write(&self, sid: &str, bid: &str, text: &str) -> Result<()> {
        let reply = self
            .terminal_call(sid, bid, "write", json!({"data":text}))
            .await?;
        if reply["bytes_written"].as_u64() != Some(text.len() as u64) {
            return Err(Error::Protocol("incomplete terminal write"));
        }
        Ok(())
    }
    pub async fn size(&self, sid: &str, bid: &str) -> Result<Size> {
        Ok(serde_json::from_value(
            self.terminal_call(sid, bid, "size", json!({})).await?,
        )?)
    }
    /// Set the desired size without taking ownership. If owned by another client
    /// the request stays dormant until ownership changes.
    pub async fn resize(
        &self,
        sid: &str,
        bid: &str,
        columns: u16,
        rows: u16,
        cell_px: Option<(u16, u16)>,
    ) -> Result<()> {
        let mut args = json!({"columns":columns,"rows":rows});
        if let Some((x, y)) = cell_px {
            args["cell_width_px"] = json!(x);
            args["cell_height_px"] = json!(y);
        }
        self.terminal_call(sid, bid, "resize", args)
            .await
            .map(|_| ())
    }
    pub async fn program_status(&self, sid: &str, bid: &str) -> Result<Vec<ProgramStatus>> {
        let r = self
            .terminal_call(sid, bid, "program_status", json!({}))
            .await?;
        Ok(serde_json::from_value::<Option<_>>(r["records"].clone())?.unwrap_or_default())
    }
    pub async fn title(&self, sid: &str, bid: &str) -> Result<String> {
        let r = self.terminal_call(sid, bid, "title", json!({})).await?;
        Ok(serde_json::from_value(r["title"].clone())?)
    }
    /// Static fallback for unsupported snapshots. Never splice this into a
    /// live stream: the server provides no corresponding data byte offset.
    pub async fn format_vt(&self, sid: &str, bid: &str) -> Result<String> {
        let args = json!({
            "format":"vt", "extra_cursor":true, "extra_modes":true, "extra_style":true,
            "extra_scrolling_region":true, "extra_palette":true, "max_bytes":49152
        });
        let r = self.terminal_call(sid, bid, "format", args).await?;
        let mut out = r["content"]
            .as_str()
            .ok_or(Error::Protocol("missing VT"))?
            .to_owned();
        if let Some(id) = r["id"].as_u64() {
            loop {
                let part = self
                    .terminal_call(sid, bid, "blob_read", json!({"id":id,"offset":out.len()}))
                    .await?;
                let data = part["data"]
                    .as_str()
                    .ok_or(Error::Protocol("missing blob data"))?;
                if data.is_empty() && part["eof"] != true {
                    return Err(Error::Protocol("empty blob fragment"));
                }
                if out.len() + data.len() > crate::snapshot::MAX {
                    return Err(Error::TooLarge);
                }
                out.push_str(data);
                if part["eof"] == true {
                    break;
                }
            }
        }
        Ok(out)
    }
}
