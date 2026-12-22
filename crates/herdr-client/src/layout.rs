//! A read projection and surgical edits against the original JSON. The
//! projection deliberately does not implement Serialize.
use crate::{Client, Document, Error, Result, Run};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashSet;
use uuid::Uuid;

pub const LAYOUT: &str = "herdr-app";

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Layout {
    pub spaces: Vec<Space>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Space {
    pub id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub folder: String,
    pub tabs: Vec<Tab>,
}
#[derive(Clone, Debug, Deserialize)]
pub struct Tab {
    pub id: String,
    #[serde(default)]
    pub name: String,
    pub root: Node,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Node {
    pub id: String,
    pub title: Option<String>,
    pub size: Option<NodeSize>,
    #[serde(flatten)]
    pub kind: Kind,
}
#[derive(Clone, Debug, Deserialize)]
pub struct NodeSize {
    pub weight: Option<f64>,
    pub px: Option<f64>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Kind {
    Row {
        children: Vec<Node>,
    },
    Column {
        children: Vec<Node>,
    },
    Stack {
        children: Vec<Node>,
        active: Option<String>,
    },
    Block {
        content: Value,
    },
}
impl Node {
    pub fn children(&self) -> &[Node] {
        match &self.kind {
            Kind::Row { children } | Kind::Column { children } | Kind::Stack { children, .. } => {
                children
            }
            Kind::Block { .. } => &[],
        }
    }
    pub fn terminal(&self) -> Option<&str> {
        if let Kind::Block { content } = &self.kind {
            content["terminal"].as_str()
        } else {
            None
        }
    }
    fn validate(&self, ids: &mut HashSet<String>) -> Result<()> {
        unique(ids, &self.id)?;
        if let Kind::Block { content } = &self.kind {
            let mut found = false;
            for key in ["terminal", "mod", "tab", "context", "agent"] {
                if let Some(v) = content.get(key) {
                    if found || v.as_str().is_none_or(str::is_empty) {
                        return Err(invalid("ambiguous or invalid block"));
                    }
                    found = true;
                }
            }
            if !found {
                return Err(invalid("unknown block content"));
            }
        }
        if let Some(size) = &self.size
            && size.weight.is_some() == size.px.is_some()
        {
            return Err(invalid("unknown node size"));
        }
        for node in self.children() {
            node.validate(ids)?;
        }
        Ok(())
    }
    pub fn visit(&self, f: &mut impl FnMut(&Node)) {
        f(self);
        for child in self.children() {
            child.visit(f);
        }
    }
    fn locate(&self, id: &str, path: &str) -> Option<String> {
        if self.id == id {
            return Some(path.into());
        }
        self.children()
            .iter()
            .enumerate()
            .find_map(|(i, c)| c.locate(id, &format!("{path}/children/{i}")))
    }
}

fn invalid(msg: &str) -> Error {
    Error::Layout(msg.into())
}
fn unique(ids: &mut HashSet<String>, id: &str) -> Result<()> {
    if id.is_empty() || !ids.insert(id.into()) {
        return Err(invalid("empty or duplicate id"));
    }
    Ok(())
}

fn check_shape(v: &Value, depth: usize) -> Result<()> {
    if depth > 48 {
        return Err(invalid("tree too deep"));
    }
    if v.get("size")
        .is_some_and(|s| !s.is_null() && !s.is_object())
    {
        return Err(invalid("expected size object"));
    }
    match v["type"].as_str() {
        Some("block") if v["content"].is_object() && v.get("children").is_none() => Ok(()),
        Some("row" | "column" | "stack") if v.get("content").is_none() => {
            for child in v["children"]
                .as_array()
                .ok_or_else(|| invalid("expected children array"))?
            {
                check_shape(child, depth + 1)?;
            }
            Ok(())
        }
        _ => Err(invalid("unexpected node shape")),
    }
}

impl Layout {
    /// Null is the core's explicit marker for an unwritten or deleted doc.
    pub fn parse(value: &Value) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::default());
        }
        // Serde accepts positional arrays for some structs. Edits address
        // fields by key, so require objects before deriving any edit paths.
        for space in value["spaces"]
            .as_array()
            .ok_or_else(|| invalid("expected spaces array"))?
        {
            for tab in space["tabs"]
                .as_array()
                .ok_or_else(|| invalid("expected tabs array"))?
            {
                check_shape(&tab["root"], 0)?;
            }
        }
        let layout: Self =
            serde_json::from_value(value.clone()).map_err(|e| invalid(&e.to_string()))?;
        let (mut spaces, mut tabs, mut nodes) = Default::default();
        for space in &layout.spaces {
            unique(&mut spaces, &space.id)?;
            for tab in &space.tabs {
                unique(&mut tabs, &tab.id)?;
                // The desktop normally gives a tab and its root the same id.
                tab.root.validate(&mut nodes)?;
            }
        }
        Ok(layout)
    }
    pub fn visit(&self, mut f: impl FnMut(&Node)) {
        for space in &self.spaces {
            for tab in &space.tabs {
                tab.root.visit(&mut f);
            }
        }
    }
    fn path(&self, target: Target<'_>) -> Result<String> {
        for (i, s) in self.spaces.iter().enumerate() {
            if target == Target::Space(&s.id) {
                return Ok(format!("/spaces/{i}"));
            }
            for (j, t) in s.tabs.iter().enumerate() {
                let path = format!("/spaces/{i}/tabs/{j}");
                if target == Target::Tab(&t.id) {
                    return Ok(path);
                }
                if let Target::Pane(id) = target
                    && let Some(p) = t.root.locate(id, &format!("{path}/root"))
                {
                    return Ok(p);
                }
            }
        }
        Err(invalid("layout target disappeared"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target<'a> {
    Space(&'a str),
    Tab(&'a str),
    Pane(&'a str),
}
#[derive(Clone, Copy, Debug)]
pub enum Axis {
    Row,
    Column,
}

#[derive(Debug)]
pub struct Created {
    pub terminal: String,
    pub space: String,
    pub tab: String,
    pub pane: String,
    pub version: u64,
}

/// One operation against the document read by [Client::edit]. Retries a
/// stale write against fresh JSON, by stable id. Never replays a run or kill.
pub struct Editor {
    client: Client,
    base: Document,
}

impl Client {
    pub async fn edit(&self) -> Result<Editor> {
        let base = self.doc_get(LAYOUT).await?;
        Layout::parse(&base.value)?;
        Ok(Editor {
            client: self.clone(),
            base,
        })
    }
}

fn fresh() -> String {
    Uuid::new_v4().simple().to_string()
}

fn array(v: &mut Value) -> Result<&mut Vec<Value>> {
    v.as_array_mut().ok_or_else(|| invalid("missing array"))
}

fn target_mut<'a>(
    doc: &'a mut Value,
    layout: &Layout,
    target: Target<'_>,
) -> Result<&'a mut Value> {
    doc.pointer_mut(&layout.path(target)?)
        .ok_or_else(|| invalid("target missing"))
}

impl Editor {
    pub fn base(&self) -> &Document {
        &self.base
    }

    async fn apply(mut self, edit: impl Fn(&mut Value, &Layout) -> Result<()>) -> Result<u64> {
        for attempt in 0..8 {
            let mut doc = self.base.value;
            let layout = Layout::parse(&doc)?;
            if doc.is_null() {
                doc = json!({"spaces":[]});
            }
            edit(&mut doc, &layout)?;
            match self.client.doc_set(LAYOUT, &doc, self.base.version).await {
                Err(e) if e.is_conflict() && attempt < 7 => {
                    self.base = self.client.doc_get(LAYOUT).await?
                }
                result => return result,
            }
        }
        Err(invalid("conflict retry limit"))
    }

    pub async fn rename(self, target: Target<'_>, name: &str) -> Result<u64> {
        self.apply(|doc, layout| {
            let field = if matches!(target, Target::Pane(_)) {
                "title"
            } else {
                "name"
            };
            target_mut(doc, layout, target)?[field] = name.into();
            Ok(())
        })
        .await
    }

    /// Create an empty space. Add its first terminal with create_tab.
    pub async fn create_space(self, name: &str, folder: &str) -> Result<String> {
        let id = fresh();
        self.apply(|doc, _| {
            array(&mut doc["spaces"])?.push(json!({"id":id,"name":name,"folder":folder,"tabs":[]}));
            Ok(())
        })
        .await?;
        Ok(id)
    }

    /// Publish the space and its first tab in one document revision.
    pub async fn create_space_with_tab(self, name: &str, run: Run) -> Result<Created> {
        let space = fresh();
        let tab = fresh();
        self.place(space.clone(), tab.clone(), run, |doc, _, block| {
            array(&mut doc["spaces"])?.push(json!({
                "id":space,"name":name,"folder":"","tabs":[{
                    "id":tab,"name":"shell",
                    "root":{"id":tab,"type":"row","children":[block]}
                }]
            }));
            Ok(())
        })
        .await
    }

    pub async fn create_tab(self, space: &str, name: &str, run: Run) -> Result<Created> {
        let layout = Layout::parse(&self.base.value)?;
        layout.path(Target::Space(space))?;
        let tab = fresh();
        let tab_id = tab.clone();
        self.place(space.into(), tab, run, |doc, layout, block| {
            let s = target_mut(doc, layout, Target::Space(space))?;
            array(&mut s["tabs"])?.push(json!({"id":tab_id,"name":name,
                "root":{"id":tab_id,"type":"row","children":[block]}}));
            Ok(())
        })
        .await
    }

    pub async fn split(self, pane: &str, axis: Axis, run: Run) -> Result<Created> {
        let layout = Layout::parse(&self.base.value)?;
        let (space, tab) = layout
            .spaces
            .iter()
            .find_map(|s| {
                s.tabs
                    .iter()
                    .find(|t| t.root.locate(pane, "").is_some())
                    .map(|t| (s.id.clone(), t.id.clone()))
            })
            .ok_or_else(|| invalid("pane missing"))?;
        let path = layout.path(Target::Pane(pane))?;
        let original = &self
            .base
            .value
            .pointer(&path)
            .ok_or_else(|| invalid("pane missing"))?["content"];
        if original.is_null() {
            return Err(invalid("expected block"));
        }
        let address = original["terminal"].clone();
        let id = fresh();
        let kind = match axis {
            Axis::Row => "row",
            Axis::Column => "column",
        };
        self.place(space, tab, run, |doc, layout, block| {
            let path = layout.path(Target::Pane(pane))?;
            let node = doc
                .pointer_mut(&path)
                .ok_or_else(|| invalid("pane missing"))?;
            if node["type"] != "block" || node["content"]["terminal"] != address {
                return Err(invalid("pane replaced"));
            }
            let old = node.take();
            let mut parent = json!({"id":id,"type":kind,"children":[]});
            if let Some(size) = old.get("size") {
                parent["size"] = size.clone();
            }
            parent["children"] = Value::Array(vec![old, block]);
            *node = parent;
            update_active(doc, &path, pane, Some(&id));
            Ok(())
        })
        .await
    }

    async fn place(
        self,
        space: String,
        tab: String,
        mut run: Run,
        insert: impl Fn(&mut Value, &Layout, Value) -> Result<()>,
    ) -> Result<Created> {
        run.labels
            .entry("herdr.seen".into())
            .or_insert_with(|| "0".into());
        let terminal = self.client.run(&run).await?.address;
        let pane = fresh();
        let version = self
            .apply(|doc, layout| {
                insert(
                    doc,
                    layout,
                    json!({"id":pane,"type":"block","content":{"terminal":terminal}}),
                )
            })
            .await
            .map_err(|source| Error::Unplaced {
                address: terminal.clone(),
                source: Box::new(source),
            })?;
        Ok(Created {
            terminal,
            space,
            tab,
            pane,
            version,
        })
    }

    /// Remove a tab or space by CAS before killing its live terminals. Retry
    /// unrelated changes, but never silently expand a destructive selection.
    /// A failed kill leaves a discoverable unplaced terminal.
    pub async fn close_group(self, target: Target<'_>) -> Result<u64> {
        if matches!(target, Target::Pane(_)) {
            return Err(invalid("expected tab or space"));
        }
        let layout = Layout::parse(&self.base.value)?;
        let selected = self
            .base
            .value
            .pointer(&layout.path(target)?)
            .ok_or_else(|| invalid("group disappeared"))?
            .clone();
        let mut addresses = HashSet::new();
        for space in &layout.spaces {
            for tab in &space.tabs {
                if target == Target::Space(&space.id) || target == Target::Tab(&tab.id) {
                    tab.root.visit(&mut |n| {
                        if let Some(address) = n.terminal() {
                            addresses.insert(address.to_owned());
                        }
                    });
                }
            }
        }
        let client = self.client.clone();
        let version = self
            .apply(|doc, layout| {
                let path = layout.path(target)?;
                if doc.pointer(&path) != Some(&selected) {
                    return Err(invalid("group changed, check before closing"));
                }
                let (parent, index) = path
                    .rsplit_once('/')
                    .ok_or_else(|| invalid("missing parent"))?;
                let items = array(
                    doc.pointer_mut(parent)
                        .ok_or_else(|| invalid("missing group"))?,
                )?;
                items.remove(
                    index
                        .parse::<usize>()
                        .map_err(|_| invalid("invalid index"))?,
                );
                Ok(())
            })
            .await?;
        let mut failure = None;
        for record in client.list(false).await?.terminals {
            if record.state == "live" && addresses.contains(&record.address) {
                let mut shared = false;
                Layout::parse(&client.doc_get(LAYOUT).await?.value)?.visit(|n| {
                    shared |= n.terminal() == Some(&record.address);
                });
                if !shared && let Err(err) = client.kill(&record.address).await {
                    failure = Some(err);
                }
            }
        }
        failure.map_or(Ok(version), Err)
    }

    /// Move a divider in a projection of a row or column. Each side can
    /// represent several children. Keep their relative weights and metadata.
    pub async fn resize(
        self,
        parent: &str,
        left: &[String],
        right: &[String],
        ratio: u16,
    ) -> Result<u64> {
        self.apply(|doc, layout| {
            let node = target_mut(doc, layout, Target::Pane(parent))?;
            if !matches!(node["type"].as_str(), Some("row" | "column")) {
                return Err(invalid("expected row or column"));
            }
            let children = array(&mut node["children"])?;
            let weights = |group: &[String]| -> Result<Vec<(usize, f64)>> {
                group
                    .iter()
                    .map(|id| {
                        let i = children
                            .iter()
                            .position(|v| v["id"] == *id)
                            .ok_or_else(|| invalid("split changed"))?;
                        let size = &children[i]["size"];
                        Ok((
                            i,
                            size["weight"]
                                .as_f64()
                                .or_else(|| size["px"].as_f64())
                                .filter(|w| *w > 0.)
                                .unwrap_or(1.),
                        ))
                    })
                    .collect()
            };
            let (a, b) = (weights(left)?, weights(right)?);
            let sum = |v: &[(usize, f64)]| v.iter().map(|(_, w)| *w).sum::<f64>();
            let total = sum(&a) + sum(&b);
            let share = f64::from(ratio.clamp(50, 950)) / 1000.;
            for (side, part) in [(&a, share), (&b, 1. - share)] {
                let scale = total * part / sum(side);
                for &(i, w) in side {
                    let size = &mut children[i]["size"];
                    if let Some(obj) = size.as_object_mut() {
                        obj.remove("px");
                    }
                    size["weight"] = (w * scale).into();
                }
            }
            Ok(())
        })
        .await
    }

    /// Kill the named pane's terminal once and remove just that block.
    /// Keep containers, tabs and spaces (even empty) with all their metadata.
    pub async fn close(mut self, pane: &str) -> Result<u64> {
        let layout = Layout::parse(&self.base.value)?;
        let path = layout.path(Target::Pane(pane))?;
        let address = self
            .base
            .value
            .pointer(&path)
            .and_then(|v| v["content"]["terminal"].as_str())
            .ok_or_else(|| invalid("expected terminal block"))?
            .to_owned();
        // Editors can be held while a confirmation dialog is open. Check
        // the latest binding before doing anything irreversible.
        self.base = self.client.doc_get(LAYOUT).await?;
        let layout = Layout::parse(&self.base.value)?;
        let current = self.base.value.pointer(&layout.path(Target::Pane(pane))?);
        if current.is_none_or(|v| v["content"]["terminal"] != address) {
            return Err(invalid("pane replaced"));
        }
        let mut references = 0;
        layout.visit(|n| {
            if n.terminal() == Some(&address) {
                references += 1;
            }
        });
        if references != 1 {
            return Err(invalid("terminal is shared by multiple blocks"));
        }
        // A document is untrusted. Never interpret a name or an empty selector
        // as an instruction to kill a different terminal.
        let record = self
            .client
            .list(true)
            .await?
            .terminals
            .into_iter()
            .find(|t| t.address == address);
        let killed = record.is_some_and(|t| t.state == "live");
        if killed {
            self.client.kill(&address).await?;
        }
        let result = self
            .apply(|doc, layout| {
                let path = layout.path(Target::Pane(pane))?;
                let node = doc
                    .pointer_mut(&path)
                    .ok_or_else(|| invalid("pane missing"))?;
                if node["content"]["terminal"] != address {
                    return Err(invalid("pane replaced"));
                }
                if path.ends_with("/root") {
                    let fields = node
                        .as_object_mut()
                        .ok_or_else(|| invalid("expected root block"))?;
                    fields.remove("content");
                    fields.insert("type".into(), "row".into());
                    fields.insert("children".into(), json!([]));
                } else {
                    let (parent, index) =
                        path.rsplit_once('/').ok_or_else(|| invalid("no parent"))?;
                    let i = index
                        .parse::<usize>()
                        .map_err(|_| invalid("invalid child index"))?;
                    let children = array(
                        doc.pointer_mut(parent)
                            .ok_or_else(|| invalid("missing children"))?,
                    )?;
                    if i >= children.len() {
                        return Err(invalid("missing child"));
                    }
                    children.remove(i);
                    update_active(doc, &path, pane, None);
                }
                Ok(())
            })
            .await;
        if killed {
            result.map_err(|source| Error::CloseFailed {
                address,
                source: Box::new(source),
            })
        } else {
            result
        }
    }
}

fn update_active(doc: &mut Value, path: &str, pane: &str, replacement: Option<&str>) {
    if let Some((parent, _)) = path.rsplit_once("/children/")
        && let Some(v) = doc.pointer_mut(parent)
        && v["type"] == "stack"
        && v["active"] == pane
    {
        v["active"] = replacement
            .map(Value::from)
            .unwrap_or_else(|| v["children"][0]["id"].clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tab(root: Value) -> Value {
        json!({"spaces":[{"id":"s","tabs":[{"id":"t","root":root}]}]})
    }

    #[test]
    fn refuses_ambiguous_or_unknown_documents() {
        for doc in [
            json!({}),
            json!([[]]),
            json!({"spaces":[["s","","",[]]]}),
            tab(json!({"type":"future","id":"x"})),
            tab(json!({"type":"block","id":"x","content":{"terminal":"t1","mod":"m"}})),
            tab(json!({"type":"block","id":"x","content":{"terminal":42}})),
            tab(json!({"type":"row","id":"x","children":[{"type":"row","id":"x","children":[]}]})),
            tab(json!({"type":"row","id":"x","children":null})),
        ] {
            assert!(Layout::parse(&doc).is_err(), "{doc}");
        }
        let mut root = json!({"type":"block","id":"x","content":{"terminal":"t1"}});
        for i in 0..50 {
            root = json!({"type":"row","id":i.to_string(),"children":[root]});
        }
        assert!(Layout::parse(&tab(root)).is_err());
    }

    #[test]
    fn models_stacks_and_nonterminal_blocks() {
        let doc = tab(json!({"type":"stack","id":"g","active":"m","children":[
            {"type":"block","id":"m","content":{"mod":"x","props":{"k":true}}},
            {"type":"block","id":"p","content":{"terminal":"t1"},"size":{"weight":1.5}}
        ]}));
        let layout = Layout::parse(&doc).unwrap();
        let children = layout.spaces[0].tabs[0].root.children();
        assert_eq!(children[0].terminal(), None);
        assert_eq!(children[1].terminal(), Some("t1"));
    }
}
