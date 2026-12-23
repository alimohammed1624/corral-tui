//! A read projection and surgical edits against the original JSON. The
//! projection deliberately does not implement Serialize.
use crate::{Client, Document, Error, Result, Run};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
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
    pub min: Option<f64>,
    pub max: Option<f64>,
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
    #[serde(other)]
    Unknown,
}
/// Allocate desktop spans in pixels, reserving fixed children before
/// distributing free space. Missing sizes grow with weight one.
pub fn spans(children: &[&Node], available: f64) -> Vec<f64> {
    let mut out = vec![0.; children.len()];
    let mut free = available;
    let mut flex = Vec::new();
    let limit = |n: &Node, x: f64| {
        x.max(n.min.unwrap_or(0.))
            .min(n.max.unwrap_or(f64::INFINITY))
            .max(0.)
    };
    for (i, n) in children.iter().enumerate() {
        if let Some(px) = n.size.as_ref().and_then(|s| s.px) {
            out[i] = limit(n, px);
            free -= out[i];
        } else {
            flex.push((
                i,
                n.size.as_ref().and_then(|s| s.weight).unwrap_or(1.).max(0.),
            ));
        }
    }
    let sum = |items: &[(usize, f64)]| items.iter().map(|(_, w)| w).sum::<f64>().max(f64::EPSILON);
    let initial = free.max(0.) / sum(&flex);
    while !flex.is_empty() {
        let unit = initial.min(free.max(0.) / sum(&flex));
        let mut violation = 0.;
        for &(i, w) in &flex {
            out[i] = limit(children[i], unit * w);
            violation += out[i] - unit * w;
        }
        if violation == 0. {
            break;
        }
        flex.retain(|&(i, w)| {
            let diff = out[i] - unit * w;
            if (diff > 0. && violation > 0.) || (diff < 0. && violation < 0.) {
                free -= out[i];
                false
            } else {
                true
            }
        });
    }
    out
}

const BLOCK_KEYS: [&str; 5] = ["terminal", "mod", "tab", "context", "agent"];

impl Node {
    /// Desktop leaves, including content another client understands.
    pub fn is_block(&self) -> bool {
        matches!(self.kind, Kind::Block { .. } | Kind::Unknown)
    }
    pub fn children(&self) -> &[Node] {
        match &self.kind {
            Kind::Row { children } | Kind::Column { children } | Kind::Stack { children, .. } => {
                children
            }
            Kind::Block { .. } | Kind::Unknown => &[],
        }
    }
    pub fn terminal(&self) -> Option<&str> {
        if let Kind::Block { content } = &self.kind {
            content["terminal"].as_str()
        } else {
            None
        }
    }
    pub fn opaque(&self) -> bool {
        match &self.kind {
            Kind::Unknown => true,
            Kind::Block { content } => !BLOCK_KEYS.iter().any(|key| content.get(*key).is_some()),
            _ => false,
        }
    }
    fn validate(&self, ids: &mut HashSet<String>, strict: bool) -> Result<()> {
        unique(ids, &self.id)?;
        if let Kind::Block { content } = &self.kind {
            let mut found = false;
            for key in BLOCK_KEYS {
                if let Some(v) = content.get(key) {
                    if found || v.as_str().is_none_or(str::is_empty) {
                        return Err(invalid("ambiguous or invalid block"));
                    }
                    found = true;
                }
            }
            if strict && !found {
                return Err(invalid("unknown block content"));
            }
        }
        if let Some(size) = &self.size
            && size.weight.is_some() == size.px.is_some()
        {
            return Err(invalid("unknown node size"));
        }
        for node in self.children() {
            node.validate(ids, strict)?;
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

fn check_shape(v: &Value, depth: usize, strict: bool) -> Result<()> {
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
                check_shape(child, depth + 1, strict)?;
            }
            Ok(())
        }
        Some(name) if !strict && !matches!(name, "block" | "row" | "column" | "stack") => Ok(()),
        _ => Err(invalid("unexpected node shape")),
    }
}

impl Layout {
    /// Null is the core's explicit marker for an unwritten or deleted doc.
    pub fn parse(value: &Value) -> Result<Self> {
        Self::read(value, true)
    }
    /// Unknown desktop block content is opaque and never editable.
    pub fn project(value: &Value) -> Result<Self> {
        Self::read(value, false)
    }
    fn read(value: &Value, strict: bool) -> Result<Self> {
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
                check_shape(&tab["root"], 0, strict)?;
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
                tab.root.validate(&mut nodes, strict)?;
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
    /// Preserve references inside extensions without projecting their layout
    /// or treating any of their nested IDs as editable.
    pub fn opaque_terminals(&self, doc: &Value) -> HashSet<String> {
        fn scan(raw: &Value, found: &mut HashSet<String>) {
            match raw {
                Value::Object(map) => {
                    if let Some(address) = map.get("terminal").and_then(Value::as_str) {
                        found.insert(address.to_owned());
                    }
                    for v in map.values() {
                        scan(v, found);
                    }
                }
                Value::Array(items) => {
                    for v in items {
                        scan(v, found);
                    }
                }
                _ => {}
            }
        }
        let mut found = HashSet::new();
        for (_, raw) in opaque_nodes(doc, self).values() {
            scan(raw, &mut found);
        }
        found
    }
    fn references(&self, doc: &Value, address: &str) -> bool {
        let mut placed = false;
        self.visit(|n| placed |= n.terminal() == Some(address));
        placed || self.opaque_terminals(doc).contains(address)
    }
    /// A final tab also removes a space, unless the space holds fields
    /// that may belong to a newer desktop. Never infer this from the
    /// projected terminal count: desktop-only tabs count too.
    pub fn closing_space<'a>(&'a self, doc: &Value, tab: &str) -> Option<&'a str> {
        let (i, space) = self
            .spaces
            .iter()
            .enumerate()
            .find(|(_, space)| matches!(space.tabs.as_slice(), [only] if only.id == tab))?;
        doc["spaces"][i]
            .as_object()?
            .keys()
            .all(|k| {
                matches!(
                    k.as_str(),
                    "id" | "name" | "folder" | "active" | "machine" | "tabs"
                )
            })
            .then_some(&space.id)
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
    pub cwd: Option<String>,
    pub terminal: String,
    pub incarnation: Option<crate::Incarnation>,
    pub space: String,
    pub tab: String,
    pub pane: String,
    pub version: u64,
}

#[derive(Default, Clone)]
struct Expected(HashMap<String, Option<crate::Incarnation>>);

impl Expected {
    async fn check(&self, client: &Client) -> Result<()> {
        if !self.0.is_empty() {
            let mut live = HashMap::new();
            for t in client.list(false).await?.terminals {
                if let Some(stamp) = t.incarnation() {
                    live.insert(t.address, stamp);
                }
            }
            if self
                .0
                .iter()
                .any(|(addr, stamp)| live.get(addr) != stamp.as_ref())
            {
                return Err(invalid("Selection changed, review and try again"));
            }
        }
        Ok(())
    }
}

/// One operation against the document read by [Client::edit]. Retries a
/// stale write against fresh JSON, by stable id. Never replays a run or kill.
pub struct Editor {
    expected: Expected,
    client: Client,
    base: Document,
}

impl Client {
    /// Append without keeping an editor between reading and validating the
    /// destination. Held editors still refresh before starting a terminal.
    pub async fn create_tab(&self, space: &str, name: &str, run: Run) -> Result<Created> {
        self.edit().await?.append_tab(space, name, run).await
    }
    /// Read the anchor process and layout concurrently. Recheck the process
    /// after run and before every CAS, just like a held editor.
    pub async fn split_from(
        &self,
        pane: &str,
        tab: &str,
        address: &str,
        stamp: crate::Incarnation,
        axis: Axis,
        prepare: impl FnOnce(crate::Terminal) -> Run,
    ) -> Result<Created> {
        let (mut edit, current) = tokio::try_join!(self.edit(), self.get(address))?;
        if current.address != address || current.incarnation() != Some(stamp) {
            return Err(invalid("Terminal replaced, split cancelled"));
        }
        edit.verify_split(pane, tab, address)?;
        edit.expect_terminal(address, Some(stamp));
        edit.insert_split(pane, axis, prepare(current), true).await
    }
    pub async fn edit(&self) -> Result<Editor> {
        let base = self.doc_get(LAYOUT).await?;
        Layout::project(&base.value)?;
        Ok(Editor {
            expected: Expected::default(),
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
    /// Bind an edit and any delayed kills to the reviewed child processes.
    /// None means the exact address must have no live child.
    pub fn expect_terminal(&mut self, address: &str, stamp: Option<crate::Incarnation>) {
        self.expected.0.insert(address.into(), stamp);
    }

    pub fn base(&self) -> &Document {
        &self.base
    }

    async fn apply(mut self, edit: impl Fn(&mut Value, &Layout) -> Result<()>) -> Result<u64> {
        for attempt in 0..8 {
            let mut doc = self.base.value;
            let layout = Layout::project(&doc)?;
            if doc.is_null() {
                doc = json!({"spaces":[]});
            }
            let protected = opaque_nodes(&doc, &layout);
            edit(&mut doc, &layout)?;
            protect(protected, &doc, &Layout::project(&doc)?)?;
            self.expected.check(&self.client).await?;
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
        let selected = self.selection(target)?;
        self.apply(|doc, layout| {
            selected.check(doc, layout, target)?;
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
        self.new_space(run, |_| name.to_owned()).await
    }

    /// Recalculate the generated name on every CAS retry. A concurrent
    /// creation or rename may have claimed the previous candidate.
    pub async fn create_numbered_space(self, run: Run) -> Result<Created> {
        self.new_space(run, |layout| {
            let names: HashSet<_> = layout.spaces.iter().map(|s| s.name.as_str()).collect();
            let mut n = layout.spaces.len() + 1;
            while names.contains(format!("space {n}").as_str()) {
                n += 1;
            }
            format!("space {n}")
        })
        .await
    }

    async fn new_space(self, run: Run, name: impl Fn(&Layout) -> String) -> Result<Created> {
        let space = fresh();
        let tab = fresh();
        self.place(
            space.clone(),
            tab.clone(),
            run,
            false,
            |doc, layout, block| {
                let name = name(layout);
                array(&mut doc["spaces"])?.push(json!({
                    "id":space,"name":name,"folder":"","tabs":[{
                        "id":tab,"name":"shell",
                        "root":{"id":tab,"type":"row","children":[block]}
                    }]
                }));
                Ok(())
            },
        )
        .await
    }

    pub async fn create_tab(mut self, space: &str, name: &str, run: Run) -> Result<Created> {
        // Append to the latest tab list. A concurrent append, reorder or
        // rename does not change the destination space ID.
        self.base = self.client.doc_get(LAYOUT).await?;
        self.append_tab(space, name, run).await
    }
    /// Append using this snapshot for the preflight and a versioned CAS.
    /// For an editor held across other work use create_tab to refresh first.
    pub async fn append_tab(self, space: &str, name: &str, run: Run) -> Result<Created> {
        let tab = fresh();
        let tab_id = tab.clone();
        self.place(space.into(), tab, run, false, |doc, layout, block| {
            let s = target_mut(doc, layout, Target::Space(space))?;
            array(&mut s["tabs"])?.push(json!({"id":tab_id,"name":name,
                "root":{"id":tab_id,"type":"row","children":[block]}}));
            Ok(())
        })
        .await
    }

    /// A split only depends on the anchor still showing this terminal
    /// in the same tab. Bind its process separately with expect_terminal.
    pub fn verify_split(&self, pane: &str, tab: &str, address: &str) -> Result<()> {
        self.selection(Target::Pane(pane))?
            .split_anchor(tab, address)
    }

    pub async fn split(self, pane: &str, axis: Axis, run: Run) -> Result<Created> {
        self.insert_split(pane, axis, run, false).await
    }
    async fn insert_split(
        mut self,
        pane: &str,
        axis: Axis,
        run: Run,
        fresh_anchor: bool,
    ) -> Result<Created> {
        let layout = Layout::project(&self.base.value)?;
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
        let selected = selection(&self.base.value, &layout, Target::Pane(pane))?;
        let address = selected.terminal()?;
        let original_tab = tab.clone();
        // Refresh held editors before starting a process. A concurrent edit
        // *after* this check still has to pass the CAS retry below.
        if !fresh_anchor {
            self.base = self.client.doc_get(LAYOUT).await?;
        }
        let id = format!("corral-split-{}", fresh());
        let kind = match axis {
            Axis::Row => "row",
            Axis::Column => "column",
        };
        self.place(space, tab, run, fresh_anchor, |doc, layout, mut block| {
            let path = layout.path(Target::Pane(pane))?;
            selection(doc, layout, Target::Pane(pane))?.split_anchor(&original_tab, address)?;
            if let Some((parent, index)) = path.rsplit_once("/children/")
                && let Some(parent) = doc.pointer_mut(parent)
                && parent["type"] == kind
            {
                let i = index
                    .parse::<usize>()
                    .map_err(|_| invalid("invalid index"))?;
                let children = array(&mut parent["children"])?;
                let size = &mut children[i]["size"];
                let half = size["weight"].as_f64().unwrap_or(1.) / 2.;
                if size["px"].is_null() {
                    size["weight"] = half.into();
                }
                block["size"] = json!({"weight":half});
                children.insert(i + 1, block);
                return Ok(());
            }
            let node = doc
                .pointer_mut(&path)
                .ok_or_else(|| invalid("pane missing"))?;
            let mut old = node.take();
            let mut parent = json!({"id":id,"type":kind});
            if let Some(size) = old.as_object_mut().and_then(|v| v.remove("size")) {
                parent["size"] = size;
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
        fresh_anchor: bool,
        insert: impl Fn(&mut Value, &Layout, Value) -> Result<()>,
    ) -> Result<Created> {
        run.labels
            .entry("herdr.seen".into())
            .or_insert_with(|| "0".into());
        let pane = fresh();
        let mut trial = self.base.value.clone();
        let layout = Layout::project(&trial)?;
        if trial.is_null() {
            trial = json!({"spaces":[]});
        }
        let protected = opaque_nodes(&trial, &layout);
        insert(
            &mut trial,
            &layout,
            json!({"id":pane,"type":"block","content":{"terminal":"pending"}}),
        )?;
        protect(protected, &trial, &Layout::project(&trial)?)?;
        if !fresh_anchor {
            self.expected.check(&self.client).await?;
        }
        let started = self.client.run(&run).await?;
        let incarnation = started.incarnation();
        let terminal = started.address;
        // The run is deliberately outside the CAS loop. A retry reuses
        // both identities, including when a sibling was just inserted.
        let client = self.client.clone();
        let watch = client.watch_removal();
        let write = self
            .apply(|doc, layout| {
                insert(
                    doc,
                    layout,
                    json!({"id":pane,"type":"block","content":{"terminal":terminal}}),
                )
            })
            .await;
        let version = match write {
            Ok(version) => version,
            Err(source) => {
                // A lost response can hide a successful CAS. Recheck both
                // the desktop and the exact child before attempting a stop.
                let expected = Expected(HashMap::from([(terminal.clone(), incarnation)]));
                if kill_unplaced(
                    &client,
                    HashSet::from([terminal.clone()]),
                    expected,
                    watch,
                    None,
                )
                .await
                .is_err()
                {
                    return Err(Error::Unplaced {
                        address: terminal,
                        source: Box::new(source),
                    });
                }
                return Err(source);
            }
        };
        Ok(Created {
            cwd: run.cwd,
            terminal,
            incarnation,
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
        self.remove_group(target).await?.finish().await
    }

    /// Commit the document first. The caller must run Removal::finish.
    pub async fn remove_group(self, target: Target<'_>) -> Result<Removal> {
        if matches!(target, Target::Pane(_)) {
            return Err(invalid("expected tab or space"));
        }
        let layout = Layout::project(&self.base.value)?;
        let selected = selection(&self.base.value, &layout, target)?;
        let last = matches!(target, Target::Tab(tab) if layout.closing_space(&self.base.value, tab).is_some());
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
        let expected = self.expected.clone();
        let watch = client.watch_removal();
        let version = self
            .apply(|doc, layout| {
                let path = layout.path(target)?;
                if selection(doc, layout, target)? != selected {
                    return Err(invalid("group changed, review and try again"));
                }
                if let Target::Tab(tab) = target
                    && last != layout.closing_space(doc, tab).is_some()
                {
                    return Err(invalid("last tab changed, review and try again"));
                }
                remove_group_at(doc, &path)
            })
            .await?;
        Ok(Removal {
            watch,
            expected,
            client,
            addresses,
            version,
        })
    }

    fn selection(&self, target: Target<'_>) -> Result<Selection> {
        selection(
            &self.base.value,
            &Layout::project(&self.base.value)?,
            target,
        )
    }

    /// Match the selection shown when a prompt opened, including opaque
    /// desktop fields. The CAS retries repeat this check on fresh JSON.
    pub fn verify(&self, shown: &Document, target: Target<'_>) -> Result<()> {
        if selection(&shown.value, &Layout::project(&shown.value)?, target)?
            != selection(
                &self.base.value,
                &Layout::project(&self.base.value)?,
                target,
            )?
        {
            return Err(invalid("selection changed, review and try again"));
        }
        Ok(())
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
        self.resize_pixels(parent, left, right, ratio, 1000.).await
    }

    pub async fn resize_pixels(
        self,
        parent: &str,
        left: &[String],
        right: &[String],
        ratio: u16,
        available: f64,
    ) -> Result<u64> {
        let selected = self.selection(Target::Pane(parent))?;
        self.apply(|doc, layout| {
            selected.check(doc, layout, Target::Pane(parent))?;
            let node = target_mut(doc, layout, Target::Pane(parent))?;
            if !matches!(node["type"].as_str(), Some("row" | "column")) {
                return Err(invalid("expected row or column"));
            }
            let children = array(&mut node["children"])?;
            let mut indices = vec![];
            let mut nodes = vec![];
            for id in left.iter().chain(right) {
                let i = children
                    .iter()
                    .position(|v| v["id"] == *id)
                    .ok_or_else(|| invalid("split changed"))?;
                indices.push(i);
                nodes.push(serde_json::from_value::<Node>(children[i].clone())?);
            }
            let spans = spans(&nodes.iter().collect::<Vec<_>>(), available);
            let fraction = f64::from(ratio.clamp(50, 950)) / 1000.;
            let mut flexible = vec![];
            let mut total_weight = 0.;
            let mut total_px = 0.;
            for (range, part) in [
                (0..left.len(), fraction),
                (left.len()..nodes.len(), 1. - fraction),
            ] {
                let sum = spans[range.clone()].iter().sum::<f64>();
                let count = range.len() as f64;
                for i in range {
                    let share = if sum > 0. { spans[i] / sum } else { 1. / count };
                    let pixels = (share * part * available).max(0.001);
                    let size = &mut children[indices[i]]["size"];
                    if size["px"].is_number() {
                        size["px"] = pixels.into();
                    } else {
                        total_weight += size["weight"].as_f64().unwrap_or(1.);
                        total_px += pixels;
                        flexible.push((indices[i], pixels));
                    }
                }
            }
            // With just one flexible child, changing fixed spans alone
            // delivers the requested ratio. Preserve its implicit size.
            if flexible.len() > 1 {
                for (i, pixels) in flexible {
                    children[i]["size"]["weight"] = (total_weight * pixels / total_px).into();
                }
            }
            Ok(())
        })
        .await
    }

    /// Schedule a live unplaced terminal for the same final sharing check
    /// as a terminal just removed from the layout.
    pub fn unplaced(self, address: &str) -> Result<Removal> {
        if Layout::project(&self.base.value)?.references(&self.base.value, address) {
            return Err(invalid("terminal now placed"));
        }
        Ok(Removal {
            watch: self.client.watch_removal(),
            expected: self.expected,
            client: self.client,
            version: self.base.version,
            addresses: HashSet::from([address.into()]),
        })
    }

    /// Remove a block by CAS first. No RPC failure can leave a dangling
    /// reference to a terminal we killed before its removal was committed.
    pub async fn close(self, pane: &str) -> Result<u64> {
        self.remove(pane).await?.finish().await
    }

    /// Commit the document first. The caller must run Removal::finish.
    pub async fn remove(self, pane: &str) -> Result<Removal> {
        let target = Target::Pane(pane);
        let layout = Layout::project(&self.base.value)?;
        let selected = selection(&self.base.value, &layout, target)?;
        let address = selected.terminal()?.to_owned();
        // The adapter uses a separate, confirmed group removal for a
        // tab's final block. Never turn a split close into an empty tab
        // if another client closes its sibling during a CAS retry.
        let last = |layout: &Layout| {
            let mut other = false;
            if let Some(tab) = layout
                .spaces
                .iter()
                .flat_map(|s| &s.tabs)
                .find(|t| selected.tab.as_ref().is_some_and(|id| id == &t.id))
            {
                tab.root
                    .visit(&mut |n| other |= n.id != pane && n.is_block());
            }
            !other
        };
        let was_last = last(&layout);
        let client = self.client.clone();
        let expected = self.expected.clone();
        let watch = client.watch_removal();
        let version = self
            .apply(|doc, layout| {
                let path = layout.path(target)?;
                if selection(doc, layout, target)? != selected || was_last != last(layout) {
                    return Err(invalid("pane changed, review and try again"));
                }
                remove_block_at(doc, layout, pane, path)
            })
            .await?;
        Ok(Removal {
            watch,
            expected,
            client,
            addresses: HashSet::from([address]),
            version,
        })
    }
}

fn remove_group_at(doc: &mut Value, path: &str) -> Result<()> {
    let (parent, index) = path
        .rsplit_once('/')
        .ok_or_else(|| invalid("missing parent"))?;
    let i = index
        .parse::<usize>()
        .map_err(|_| invalid("invalid index"))?;
    let (owner, key) = parent
        .rsplit_once('/')
        .ok_or_else(|| invalid("missing group"))?;
    let group = doc
        .pointer_mut(owner)
        .ok_or_else(|| invalid("missing parent"))?;
    let removed = array(&mut group[key])?.remove(i);
    if group["active"] == removed["id"] {
        group["active"] = survivor(&group[key], i);
    }

    // Current desktop versions keep history in a separate private view.
    // Only update an existing legacy list, preserving its other entries.
    if key == "spaces"
        && let Some(history) = group.get_mut("recent").and_then(Value::as_array_mut)
    {
        let name = removed["name"].as_str().unwrap_or_default();
        let folder = removed["folder"].as_str().unwrap_or_default();
        let mut entry = history
            .iter()
            .find(|v| v["name"] == name)
            .cloned()
            .unwrap_or_else(|| json!({"name": name}));
        entry["folder"] = folder.into();
        history.retain(|v| v["name"] != name);
        history.insert(0, entry);
        history.truncate(20);
    }
    Ok(())
}

fn remove_block_at(doc: &mut Value, layout: &Layout, pane: &str, path: String) -> Result<()> {
    if let Some((parent, index)) = path.rsplit_once("/children/") {
        let node = doc
            .pointer_mut(parent)
            .ok_or_else(|| invalid("missing parent"))?;
        let i = index
            .parse::<usize>()
            .map_err(|_| invalid("invalid index"))?;
        let stack = node["type"] == "stack";
        let children = array(&mut node["children"])?;
        let removed = children.remove(i);
        if !stack
            && let Some(next) = children.get_mut(i.saturating_sub(1))
            && !serde_json::from_value::<Node>(next.clone())?.opaque()
            && removed["size"]["px"].is_null()
            && next["size"]["px"].is_null()
        {
            let weight = |n: &Value| n["size"]["weight"].as_f64().unwrap_or(1.);
            next["size"]["weight"] = (weight(next) + weight(&removed)).into();
        }
        update_active(doc, &path, pane, None);
        collapse(doc, parent)?;
    } else {
        let fields = target_mut(doc, layout, Target::Pane(pane))?
            .as_object_mut()
            .ok_or_else(|| invalid("expected root block"))?;
        fields.remove("content");
        fields.insert("type".into(), "row".into());
        fields.insert("children".into(), json!([]));
    }
    let (tab, _) = path
        .split_once("/root")
        .ok_or_else(|| invalid("missing tab"))?;
    repair_tab(
        doc.pointer_mut(tab).ok_or_else(|| invalid("missing tab"))?,
        pane,
    )?;
    Ok(())
}

/// Terminal identity and document binding captured before an exit. A missing
/// record is conclusive only if this client actually observed the child.
#[derive(Debug)]
pub struct EndedPane {
    pub tab: String,
    pub pane: String,
    pub address: String,
    pub child: Option<crate::Incarnation>,
    pub exit_code: Option<i32>,
}

impl Client {
    /// Reconcile a closed program, without ever sending a kill. On a CAS
    /// conflict re-read both the layout binding and the terminal record.
    /// Returns the committed revision and exit code, or None if another
    /// viewer already removed it or the closure could not be confirmed.
    pub async fn prune_ended(&self, mut ended: EndedPane) -> Result<Option<(u64, Option<i32>)>> {
        for attempt in 0..8 {
            let mut doc = self.doc_get(LAYOUT).await?;
            let layout = Layout::project(&doc.value)?;
            let Some(tab) = layout
                .spaces
                .iter()
                .flat_map(|s| &s.tabs)
                .find(|t| t.id == ended.tab)
            else {
                return Ok(None);
            };
            let mut bound = false;
            let mut last = true;
            tab.root.visit(&mut |n| {
                if n.id == ended.pane {
                    bound = n.terminal() == Some(&ended.address);
                } else if n.is_block() {
                    last = false;
                }
            });
            if !bound {
                return Ok(None);
            }
            let protected = opaque_nodes(&doc.value, &layout);
            if last {
                let target = layout
                    .closing_space(&doc.value, &ended.tab)
                    .map(Target::Space)
                    .unwrap_or(Target::Tab(&ended.tab));
                remove_group_at(&mut doc.value, &layout.path(target)?)?;
            } else {
                let path = layout.path(Target::Pane(&ended.pane))?;
                remove_block_at(&mut doc.value, &layout, &ended.pane, path)?;
            }
            protect(protected, &doc.value, &Layout::project(&doc.value)?)?;

            match self.get(&ended.address).await {
                Ok(record) => {
                    let child = (record.created_ms, record.pid);
                    if record.address != ended.address
                        || record.state != "finished"
                        || !matches!(record.reason.as_deref(), Some("exited" | "killed"))
                        || ended.child.is_some_and(|expected| expected != child)
                    {
                        return Ok(None);
                    }
                    ended.child = Some(child);
                    ended.exit_code = record.exit_code.or(ended.exit_code);
                }
                Err(Error::Rpc { kind, .. }) if kind == "not_found" => {
                    if ended.child.is_none() {
                        return Ok(None);
                    }
                }
                Err(error) => return Err(error),
            }
            match self.doc_set(LAYOUT, &doc.value, doc.version).await {
                Err(e) if e.is_conflict() && attempt < 7 => continue,
                result => return result.map(|version| Some((version, ended.exit_code))),
            }
        }
        Err(invalid("exit conflict retry limit"))
    }
}

#[must_use = "finish the removal to shut down unplaced terminals"]
pub struct Removal {
    watch: crate::wire::Watch,
    expected: Expected,
    client: Client,
    addresses: HashSet<String>,
    version: u64,
}
impl Removal {
    pub fn addresses(&self) -> &HashSet<String> {
        &self.addresses
    }
    pub async fn finish(self) -> Result<u64> {
        kill_unplaced(
            &self.client,
            self.addresses,
            self.expected,
            self.watch,
            Some(self.version),
        )
        .await?;
        Ok(self.version)
    }
}

fn survivor(items: &Value, index: usize) -> Value {
    items
        .as_array()
        .and_then(|a| a.get(index).or(a.last()))
        .map_or(Value::Null, |v| v["id"].clone())
}

fn repair_tab(tab: &mut Value, removed: &str) -> Result<()> {
    let root: Node = serde_json::from_value(tab["root"].clone())?;
    let mut here = vec![];
    root.visit(&mut |n| {
        if n.is_block() {
            here.push(Value::from(n.id.clone()));
        }
    });
    if tab["zoomed"] == removed || (here.len() < 2 && tab["zoomed"].is_string()) {
        tab["zoomed"] = Value::Null;
    }
    let focused = tab["focused"] == removed;
    let mut previous = None;
    if let Some(before) = tab.get_mut("before") {
        if let Some(history) = before.as_array_mut() {
            history.retain(|v| v != removed && (!focused || here.contains(v)));
            if focused {
                previous = history.pop();
            }
        } else if before == removed {
            *before = Value::Null;
        }
    }
    if focused {
        tab["focused"] = previous
            .or_else(|| here.first().cloned())
            .unwrap_or_default();
    }
    Ok(())
}

fn collapse(doc: &mut Value, path: &str) -> Result<()> {
    let node = doc
        .pointer_mut(path)
        .ok_or_else(|| invalid("missing wrapper"))?;
    let Some(id) = node["id"]
        .as_str()
        .filter(|s| {
            s.strip_prefix("corral-split-")
                .is_some_and(|id| Uuid::parse_str(id).is_ok())
        })
        .map(str::to_owned)
    else {
        return Ok(());
    };
    if !matches!(node["type"].as_str(), Some("row" | "column"))
        || node.as_object().is_none_or(|o| {
            o.keys()
                .any(|k| !matches!(k.as_str(), "id" | "type" | "children" | "size"))
        })
        || node["children"].as_array().is_none_or(|v| v.len() != 1)
        || node["children"][0]["size"]
            .as_object()
            .is_some_and(|o| o.keys().any(|k| k != "weight" && k != "px"))
    {
        return Ok(());
    }
    let mut opaque = false;
    serde_json::from_value::<Node>(node["children"][0].clone())?
        .visit(&mut |n| opaque |= n.opaque());
    if opaque {
        return Ok(());
    }
    let mut only = node["children"][0].take();
    let child_id = only["id"]
        .as_str()
        .ok_or_else(|| invalid("missing child id"))?
        .to_owned();
    if let Some(fields) = only.as_object_mut() {
        fields.remove("size");
        if let Some(size) = node.get("size") {
            fields.insert("size".into(), size.clone());
        }
    }
    *node = only;
    update_active(doc, path, &id, Some(&child_id));
    Ok(())
}

impl<'a> Target<'a> {
    fn key(self) -> (&'static str, &'a str) {
        match self {
            Target::Space(id) => ("space", id),
            Target::Tab(id) => ("tab", id),
            Target::Pane(id) => ("node", id),
        }
    }
}

/// Earliest published version for which each current close target has
/// retained its contents. Keep only the current selection per target, even
/// when a confirmation spans many unrelated edits. Tab and root IDs can
/// coincide. Compare opaque fields with the same rules as Editor::verify.
#[derive(Default)]
pub struct CloseHistory {
    current: HashMap<(&'static str, String), (Selection, u64)>,
    version: Option<u64>,
}
impl CloseHistory {
    pub fn observe(&mut self, doc: &Document, layout: &Layout) -> Result<()> {
        if self.version == Some(doc.version) {
            return Ok(());
        }
        let mut next = HashMap::new();
        let mut record = |target: Target<'_>, path: &str| -> Result<()> {
            let (kind, id) = target.key();
            let key = (kind, id.to_owned());
            let value = selection_at(&doc.value, path, kind)?;
            let since = self
                .current
                .get(&key)
                .filter(|(old, _)| *old == value && self.version < Some(doc.version))
                .map_or(doc.version, |(_, since)| *since);
            next.insert(key, (value, since));
            Ok(())
        };
        for (i, space) in layout.spaces.iter().enumerate() {
            let path = format!("/spaces/{i}");
            record(Target::Space(&space.id), &path)?;
            for (j, tab) in space.tabs.iter().enumerate() {
                let path = format!("{path}/tabs/{j}");
                record(Target::Tab(&tab.id), &path)?;
                let mut nodes = vec![(&tab.root, format!("{path}/root"))];
                while let Some((node, path)) = nodes.pop() {
                    if node.terminal().is_some() {
                        record(Target::Pane(&node.id), &path)?;
                    }
                    nodes.extend(
                        node.children()
                            .iter()
                            .enumerate()
                            .map(|(k, n)| (n, format!("{path}/children/{k}"))),
                    );
                }
            }
        }
        self.current = next;
        self.version = Some(doc.version);
        Ok(())
    }

    pub fn unchanged(&self, target: Target<'_>, version: u64) -> bool {
        let (kind, id) = target.key();
        self.version >= Some(version)
            && self
                .current
                .get(&(kind, id.to_owned()))
                .is_some_and(|(_, since)| version >= *since)
    }
}

// Strip only known presentation fields at schema-defined locations. Never
// descend into a block's opaque content or arbitrary extension objects.
fn selection(doc: &Value, layout: &Layout, target: Target<'_>) -> Result<Selection> {
    selection_at(doc, &layout.path(target)?, target.key().0)
}

fn selection_at(doc: &Value, path: &str, kind: &str) -> Result<Selection> {
    fn strip(v: &mut Value, kind: &str) {
        let Some(obj) = v.as_object_mut() else { return };
        if kind == "node" {
            obj.remove("title");
            if let Some(size) = obj.get_mut("size").and_then(Value::as_object_mut) {
                size.remove("px");
                size.remove("weight");
                if size.is_empty() {
                    obj.remove("size");
                }
            }
            if obj.get("type").and_then(Value::as_str) == Some("stack") {
                obj.remove("active");
            }
            if let Some(children) = obj.get_mut("children").and_then(Value::as_array_mut) {
                for child in children {
                    strip(child, "node");
                }
            }
        } else {
            obj.remove("name");
            if kind == "space" {
                obj.remove("active");
                if let Some(tabs) = obj.get_mut("tabs").and_then(Value::as_array_mut) {
                    for t in tabs {
                        strip(t, "tab");
                    }
                }
            } else {
                for key in ["focused", "before", "zoomed"] {
                    obj.remove(key);
                }
                if let Some(root) = obj.get_mut("root") {
                    strip(root, "node");
                }
            }
        }
    }
    let mut selected = doc
        .pointer(path)
        .ok_or_else(|| invalid("target missing"))?
        .clone();
    strip(&mut selected, kind);
    let space = space_identity(doc, path)?;
    let tab = path
        .split_once("/root")
        .and_then(|(p, _)| doc.pointer(p))
        .map(|t| t["id"].clone());
    Ok(Selection {
        space,
        tab,
        value: selected,
    })
}

fn space_identity(doc: &Value, path: &str) -> Result<Value> {
    let path = path.split_once("/tabs").map_or(path, |(p, _)| p);
    let s = doc.pointer(path).ok_or_else(|| invalid("missing space"))?;
    Ok(json!([s["id"], s["machine"], s["folder"]]))
}

#[derive(PartialEq)]
struct Selection {
    space: Value,
    tab: Option<Value>,
    value: Value,
}
impl Selection {
    fn split_anchor(&self, tab: &str, address: &str) -> Result<()> {
        if self.tab.as_ref().and_then(Value::as_str) != Some(tab) || self.terminal()? != address {
            return Err(invalid("split anchor changed, review and try again"));
        }
        Ok(())
    }
    fn terminal(&self) -> Result<&str> {
        let node: Node = serde_json::from_value(self.value.clone())?;
        if node.opaque() {
            return Err(opaque_error(&node.id, &self.value));
        }
        self.value["content"]["terminal"]
            .as_str()
            .ok_or_else(|| invalid("expected terminal block"))
    }
    fn check(&self, doc: &Value, layout: &Layout, target: Target<'_>) -> Result<()> {
        if *self != selection(doc, layout, target)? {
            return Err(invalid("selection changed, review and try again"));
        }
        Ok(())
    }
}

// Ignore shifts in array indices. Opaque leaves must remain identical, under
// the same containers, including on a retry against a newer desktop document.
type Opaque = std::collections::HashMap<String, (Vec<String>, Value)>;
fn opaque_nodes(doc: &Value, layout: &Layout) -> Opaque {
    fn walk(node: &Node, raw: &Value, path: &mut Vec<String>, out: &mut Opaque) {
        if node.opaque() {
            out.insert(node.id.clone(), (path.clone(), raw.clone()));
        }
        path.push(node.id.clone());
        for (i, c) in node.children().iter().enumerate() {
            walk(c, &raw["children"][i], path, out);
        }
        path.pop();
    }
    let mut out = Opaque::new();
    for (i, s) in layout.spaces.iter().enumerate() {
        for (j, t) in s.tabs.iter().enumerate() {
            walk(
                &t.root,
                &doc["spaces"][i]["tabs"][j]["root"],
                &mut vec![s.id.clone(), t.id.clone()],
                &mut out,
            );
        }
    }
    out
}
fn opaque_error(id: &str, raw: &Value) -> Error {
    let kind = raw["content"]
        .as_object()
        .and_then(|o| o.keys().next().map(String::as_str))
        .or_else(|| raw["type"].as_str())
        .unwrap_or("unknown");
    invalid(&format!("unknown desktop content {kind} in block {id}"))
}

fn protect(before: Opaque, doc: &Value, layout: &Layout) -> Result<()> {
    if before.is_empty() {
        return Ok(());
    }
    let after = opaque_nodes(doc, layout);
    for (id, original) in before {
        if after.get(&id) != Some(&original) {
            return Err(opaque_error(&id, &original.1));
        }
    }
    Ok(())
}

async fn kill_unplaced(
    client: &Client,
    addresses: HashSet<String>,
    expected: Expected,
    watch: crate::wire::Watch,
    removed: Option<u64>,
) -> Result<()> {
    // A terminal can take seconds to process a hangup. Start independent
    // stops concurrently, leaving room for edits on the same connection.
    let mut tasks = tokio::task::JoinSet::new();
    let mut failure = None;
    // Document strings are untrusted selectors. Kill only exact, live addresses.
    let mut live = client
        .list(false)
        .await?
        .terminals
        .into_iter()
        .filter(|t| t.state == "live" && addresses.contains(&t.address));
    loop {
        while tasks.len() < 16 {
            let Some(record) = live.next() else { break };
            let stamp = record.incarnation();
            if expected
                .0
                .get(&record.address)
                .is_some_and(|id| *id != stamp || id.is_none())
            {
                failure = Some(invalid("Terminal replaced, shutdown skipped"));
                continue;
            }
            let c = client.clone();
            let watch = watch.clone();
            tasks.spawn(async move {
                let address = record.address;
                // Queue the document read last, alongside the final identity
                // check. Neither result waits for another RPC before kill.
                let (current, doc) = tokio::try_join!(biased; c.get(&address), c.doc_get(LAYOUT))?;
                if current.address != address || current.incarnation() != stamp {
                    return Err(invalid("Terminal replaced, shutdown skipped"));
                }
                if !Layout::project(&doc.value)?.references(&doc.value, &address) {
                    c.stop_unplaced(&address, doc.version, watch)
                        .await
                        .map_err(|source| match source {
                            Error::Kept(_) => source,
                            _ => Error::CloseFailed {
                                address,
                                source: Box::new(source),
                            },
                        })?;
                } else if removed.is_some_and(|version| doc.version > version) {
                    return Err(Error::Kept(address));
                }
                Ok(())
            });
        }
        match tasks.join_next().await {
            None => break,
            Some(Ok(Ok(()))) => {}
            Some(Ok(Err(e))) => failure = Some(e),
            Some(Err(_)) => failure = Some(Error::Protocol("terminal shutdown task failed")),
        }
    }
    failure.map_or(Ok(()), Err)
}

fn update_active(doc: &mut Value, path: &str, pane: &str, replacement: Option<&str>) {
    if let Some((parent, index)) = path.rsplit_once("/children/")
        && let Some(v) = doc.pointer_mut(parent)
        && v["type"] == "stack"
        && v["active"] == pane
    {
        v["active"] = replacement
            .map(Value::from)
            .unwrap_or_else(|| survivor(&v["children"], index.parse().unwrap_or_default()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn tab(root: Value) -> Value {
        json!({"spaces":[{"id":"s","tabs":[{"id":"t","root":root}]}]})
    }

    #[test]
    fn close_history_tracks_scopes_without_retaining_old_versions() {
        let mut history = CloseHistory::default();
        let mut doc = Document {
            version: 0,
            value: tab(json!({"type":"row","id":"row","children":[
                {"id":"t","type":"block","content":{"terminal":"t1"}},
                {"id":"view","type":"block","content":{"mod":"editor"}}
            ]})),
        };
        for version in 1..=100 {
            doc.version = version;
            doc.value["extra"] = json!(version);
            doc.value["spaces"][0]["tabs"][0]["name"] = json!(format!("tab {version}"));
            if version == 50 {
                doc.value["spaces"][0]["tabs"][0]["root"]["children"][1]["content"]["mod"] =
                    json!("changed");
            }
            history
                .observe(&doc, &Layout::project(&doc.value).unwrap())
                .unwrap();
            assert_eq!(history.current.len(), 3);
            assert!(history.unchanged(Target::Pane("t"), 1));
            for target in [Target::Tab("t"), Target::Space("s")] {
                assert_eq!(history.unchanged(target, 1), version < 50);
                assert!(history.unchanged(target, version));
                assert!(!history.unchanged(target, version + 1));
            }
        }
        doc.version += 1;
        doc.value = json!({"spaces":[]});
        history.observe(&doc, &Layout::default()).unwrap();
        assert!(history.current.is_empty());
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
    fn strict_parse_rejects_opaque_leaves_but_projection_preserves_them() {
        for leaf in [
            json!({"id":"u","type":"block","content":{"future":{"one":true}}}),
            json!({"id":"u","type":"future"}),
        ] {
            let doc = tab(
                json!({"id":"row","type":"row","children":[leaf,{"id":"term","type":"block","content":{"terminal":"t1"}}]}),
            );
            let view = Layout::project(&doc).unwrap();
            assert_eq!(
                view.spaces[0].tabs[0].root.children()[1].terminal(),
                Some("t1")
            );
            assert!(Layout::parse(&doc).is_err());
        }
    }

    #[test]
    fn fixed_then_weighted_spans_respect_missing_and_min_sizes() {
        let doc = tab(json!({"id":"row","type":"row","children":[
            {"id":"a","type":"block","content":{"terminal":"t1"},"size":{"px":400}},
            {"id":"b","type":"block","content":{"terminal":"t2"},"size":{"weight":2}},
            {"id":"c","type":"block","content":{"terminal":"t3"},"min":120}
        ]}));
        let view = Layout::parse(&doc).unwrap();
        let nodes = view.spaces[0].tabs[0]
            .root
            .children()
            .iter()
            .collect::<Vec<_>>();
        assert_eq!(spans(&nodes, 1000.), [400., 400., 200.]);
        assert_eq!(spans(&nodes, 700.), [400., 180., 120.]);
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
