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

impl Node {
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
    fn validate(&self, ids: &mut HashSet<String>, strict: bool) -> Result<()> {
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
        Some(name)
            if !strict
                && !matches!(name, "block" | "row" | "column" | "stack")
                && v.get("children").is_none() =>
        {
            Ok(())
        }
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
            Layout::parse(&doc)?;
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

    pub async fn split(mut self, pane: &str, axis: Axis, run: Run) -> Result<Created> {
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
        // Refresh held editors before starting a process. A concurrent edit
        // *after* this check still has to pass the CAS retry below.
        self.base = self.client.doc_get(LAYOUT).await?;
        let id = format!("corral-split-{}", fresh());
        let kind = match axis {
            Axis::Row => "row",
            Axis::Column => "column",
        };
        self.place(space, tab, run, |doc, layout, mut block| {
            let path = layout.path(Target::Pane(pane))?;
            let node = doc
                .pointer_mut(&path)
                .ok_or_else(|| invalid("pane missing"))?;
            if node["type"] != "block" || node["content"]["terminal"] != address {
                return Err(invalid("pane replaced"));
            }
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
        insert: impl Fn(&mut Value, &Layout, Value) -> Result<()>,
    ) -> Result<Created> {
        run.labels
            .entry("herdr.seen".into())
            .or_insert_with(|| "0".into());
        let pane = fresh();
        let mut trial = self.base.value.clone();
        let layout = Layout::parse(&trial)?;
        if trial.is_null() {
            trial = json!({"spaces":[]});
        }
        insert(
            &mut trial,
            &layout,
            json!({"id":pane,"type":"block","content":{"terminal":"pending"}}),
        )?;
        Layout::parse(&trial)?;
        let terminal = self.client.run(&run).await?.address;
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
        let selected = selection(&self.base.value, &layout, target)?;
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
                if selection(doc, layout, target)? != selected {
                    return Err(invalid("group changed, review and try again"));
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
        kill_unplaced(&client, addresses).await?;
        Ok(version)
    }

    /// Match the selection shown when a prompt opened, including opaque
    /// desktop fields. The CAS retries repeat this check on fresh JSON.
    pub fn verify(&self, shown: &Document, target: Target<'_>) -> Result<()> {
        if selection(&shown.value, &Layout::parse(&shown.value)?, target)?
            != selection(&self.base.value, &Layout::parse(&self.base.value)?, target)?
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
        self.apply(|doc, layout| {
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

    /// Remove a block by CAS first. No RPC failure can leave a dangling
    /// reference to a terminal we killed before its removal was committed.
    pub async fn close(self, pane: &str) -> Result<u64> {
        let target = Target::Pane(pane);
        let layout = Layout::parse(&self.base.value)?;
        let selected = selection(&self.base.value, &layout, target)?;
        let address = selected["content"]["terminal"]
            .as_str()
            .ok_or_else(|| invalid("expected terminal block"))?
            .to_owned();
        let client = self.client.clone();
        let version = self
            .apply(|doc, layout| {
                let path = layout.path(target)?;
                if selection(doc, layout, target)? != selected {
                    return Err(invalid("pane changed, review and try again"));
                }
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
                        && removed["size"]["px"].is_null()
                        && next["size"]["px"].is_null()
                    {
                        let weight = |n: &Value| n["size"]["weight"].as_f64().unwrap_or(1.);
                        next["size"]["weight"] = (weight(next) + weight(&removed)).into();
                    }
                    update_active(doc, &path, pane, None);
                    collapse(doc, parent)?;
                } else {
                    let fields = target_mut(doc, layout, target)?
                        .as_object_mut()
                        .ok_or_else(|| invalid("expected root block"))?;
                    fields.remove("content");
                    fields.insert("type".into(), "row".into());
                    fields.insert("children".into(), json!([]));
                }
                Ok(())
            })
            .await?;
        kill_unplaced(&client, HashSet::from([address])).await?;
        Ok(version)
    }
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

// Strip only known presentation fields at schema-defined locations. Never
// descend into a block's opaque content or arbitrary extension objects.
fn selection(doc: &Value, layout: &Layout, target: Target<'_>) -> Result<Value> {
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
        .pointer(&layout.path(target)?)
        .ok_or_else(|| invalid("target missing"))?
        .clone();
    strip(
        &mut selected,
        match target {
            Target::Space(_) => "space",
            Target::Tab(_) => "tab",
            Target::Pane(_) => "node",
        },
    );
    Ok(selected)
}

async fn kill_unplaced(client: &Client, addresses: HashSet<String>) -> Result<()> {
    let mut failure = None;
    // Document strings are untrusted selectors. Kill only exact, live addresses.
    for record in client.list(false).await?.terminals {
        if record.state == "live" && addresses.contains(&record.address) {
            let mut shared = false;
            Layout::parse(&client.doc_get(LAYOUT).await?.value)?
                .visit(|n| shared |= n.terminal() == Some(&record.address));
            if !shared && let Err(source) = client.kill(&record.address).await {
                failure = Some(Error::CloseFailed {
                    address: record.address,
                    source: Box::new(source),
                });
            }
        }
    }
    failure.map_or(Ok(()), Err)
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
    fn projects_unknown_leaves_but_edits_fail_closed() {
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
