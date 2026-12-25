//! Read, validate and edit config.toml. Edits keep comments, ordering and
//! any change made by hand since startup, and never save a file that the
//! next start would refuse.
use crate::backend::Address;
use anyhow::{Context, Result, bail, ensure};
use nix::libc;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, HashSet},
    env, fs,
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
};
use toml_edit::{Array, Decor, DocumentMut, InlineTable, Item, Key, Value};

pub const WIDTHS: std::ops::RangeInclusive<u16> = 12..=60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Accent {
    #[default]
    Cyan,
    Blue,
    Green,
    Magenta,
    Yellow,
    Red,
    Plain,
}
impl Accent {
    pub const ALL: [Self; 7] = [
        Self::Cyan,
        Self::Blue,
        Self::Green,
        Self::Magenta,
        Self::Yellow,
        Self::Red,
        Self::Plain,
    ];
    pub fn name(self) -> &'static str {
        match self {
            Self::Cyan => "cyan",
            Self::Blue => "blue",
            Self::Green => "green",
            Self::Magenta => "magenta",
            Self::Yellow => "yellow",
            Self::Red => "red",
            Self::Plain => "plain",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Kind {
    #[default]
    Rex,
    Herdr,
}
impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Self::Rex => "rex",
            Self::Herdr => "herdr-core",
        }
    }
    /// Short enough for the sidebar, next to a machine name.
    pub fn short(self) -> &'static str {
        match self {
            Self::Rex => "rex",
            Self::Herdr => "herdr",
        }
    }
    /// How a connection is shown: the server first, then the machine it is on.
    /// The name can already say which server it is, as in mba-herdr.
    pub fn title(self, name: &str) -> String {
        if name == self.name() || name == self.short() {
            return name.into();
        }
        let machine = [self.name(), self.short()]
            .iter()
            .find_map(|kind| name.strip_suffix(kind)?.strip_suffix('-'))
            .filter(|rest| !rest.is_empty())
            .unwrap_or(name);
        format!("{} · {machine}", self.short())
    }
    fn parse(name: &str) -> Option<Self> {
        [Self::Rex, Self::Herdr]
            .into_iter()
            .find(|k| k.name() == name)
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub update_check: bool,
    pub prefix: String,
    pub sidebar: bool,
    pub sidebar_width: u16,
    pub accent: Accent,
    pub backends: Vec<String>,
    pub sockets: BTreeMap<String, String>,
    pub ssh: BTreeMap<String, String>,
    pub log: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            prefix: "ctrl-b".into(),
            sidebar: true,
            sidebar_width: 24,
            accent: Accent::default(),
            backends: vec!["herdr-core".into(), "rex".into()],
            sockets: Default::default(),
            ssh: Default::default(),
            update_check: true,
            log: false,
        }
    }
}

/// One connection as written in the file, before resolving its address.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Machine {
    pub name: String,
    pub kind: Kind,
    pub host: Option<String>,
    pub socket: Option<String>,
}

/// Connection options from the command line. They win over the file.
#[derive(Clone, Debug, Default)]
pub struct Overrides {
    pub backends: Vec<String>,
    pub sockets: Vec<(String, String)>,
    pub ssh: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connection {
    pub name: String,
    pub kind: Kind,
    pub address: Address,
}

pub fn xdg(var: &str, default: &str) -> Result<PathBuf> {
    let base = env::var_os(var)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(default)))
        .context("Set HOME or an XDG path")?;
    Ok(base.join("corral"))
}
pub fn path() -> Result<PathBuf> {
    Ok(xdg("XDG_CONFIG_HOME", ".config")?.join("config.toml"))
}

pub fn prefix(value: &str) -> Result<char> {
    let value = value.to_ascii_lowercase();
    let Some(c) = value
        .strip_prefix("ctrl-")
        .or_else(|| value.strip_prefix("c-"))
        .filter(|s| s.len() == 1)
        .and_then(|s| s.chars().next())
        .filter(|c| c.is_ascii_lowercase() || *c == '[')
    else {
        bail!("prefix must be ctrl- followed by a letter")
    };
    if matches!(c, 'i' | 'm' | '[') {
        bail!(
            "Ctrl-{c} is indistinguishable from Tab, Enter or Esc on legacy terminals and tmux. Choose another prefix, such as ctrl-b"
        )
    }
    Ok(c)
}

fn raw(path: &Path) -> Result<String> {
    let mut file = match fs::File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        // A dangling symlink is a broken configuration, not a request for defaults.
        Err(e)
            if e.kind() == io::ErrorKind::NotFound
                && fs::symlink_metadata(path)
                    .is_err_and(|e| e.kind() == io::ErrorKind::NotFound) =>
        {
            return Ok(String::new());
        }
        Err(e) => return Err(e.into()),
    };
    ensure!(file.metadata()?.is_file(), "expected a regular file");
    let mut raw = String::new();
    file.read_to_string(&mut raw)?;
    Ok(raw)
}

fn split(spec: &str) -> (&str, &str) {
    spec.split_once('=').unwrap_or((spec, spec))
}

impl Config {
    pub fn read(path: &Path) -> Result<Self> {
        raw(path)
            .and_then(|raw| Ok(toml::from_str(&raw)?))
            .with_context(|| format!("Invalid configuration at {}", path.display()))
    }
    /// Read and check everything the next start with these options would.
    pub fn load(path: &Path, cli: &Overrides) -> Result<Self> {
        let config = Self::read(path)?;
        config
            .key()
            .and_then(|_| config.connections(cli))
            .with_context(|| format!("Invalid configuration at {}", path.display()))?;
        Ok(config)
    }
    pub fn key(&self) -> Result<char> {
        prefix(&self.prefix)
    }
    /// A configuration with a single machine, for testing it before saving.
    pub fn only(machine: &Machine) -> Self {
        let entry = |value: &Option<String>| {
            value
                .iter()
                .map(|v| (machine.name.clone(), v.clone()))
                .collect()
        };
        Self {
            backends: vec![format!("{}={}", machine.name, machine.kind.name())],
            ssh: entry(&machine.host),
            sockets: entry(&machine.socket),
            ..Self::default()
        }
    }
    pub fn machines(&self) -> Vec<Machine> {
        self.backends
            .iter()
            .map(|spec| {
                let (name, kind) = split(spec);
                Machine {
                    name: name.into(),
                    kind: Kind::parse(kind).unwrap_or_default(),
                    host: self.ssh.get(name).cloned(),
                    socket: self.sockets.get(name).cloned(),
                }
            })
            .collect()
    }
    /// Validate each source against its own list before applying overrides.
    pub fn connections(&self, cli: &Overrides) -> Result<Vec<Connection>> {
        let mut specs = parse(&self.backends)?;
        validate(&specs, "[ssh]", &self.ssh)?;
        validate(&specs, "[sockets]", &self.sockets)?;
        if !cli.backends.is_empty() {
            specs = parse(&cli.backends)?;
        }
        validate(&specs, "--ssh", cli.ssh.iter().map(|(k, v)| (k, v)))?;
        validate(&specs, "--socket", cli.sockets.iter().map(|(k, v)| (k, v)))?;
        let mut sockets = self.sockets.clone();
        sockets.extend(cli.sockets.iter().cloned());
        let mut ssh = self.ssh.clone();
        ssh.extend(cli.ssh.iter().cloned());
        specs
            .into_iter()
            .map(|(name, kind)| {
                Ok(Connection {
                    name: name.into(),
                    kind,
                    address: address(
                        name,
                        ssh.get(name).map(String::as_str),
                        sockets.get(name).map(String::as_str),
                    )?,
                })
            })
            .collect()
    }
}

fn address(name: &str, host: Option<&str>, socket: Option<&str>) -> Result<Address> {
    Ok(match (host, socket) {
        (Some(host), socket) => {
            ensure!(
                socket.is_none_or(|p| p.starts_with('/') && !p.contains(':')),
                "The remote socket for {name:?} must be an absolute path without a colon. Leave it out to find it automatically"
            );
            Address::Ssh {
                host: host.into(),
                socket: socket.map(Into::into),
            }
        }
        (None, Some(path)) => Address::Socket(match path.strip_prefix("~/") {
            Some(rest) => env::home_dir()
                .context("Cannot expand ~/ without a home directory")?
                .join(rest.trim_start_matches('/')),
            None => path.into(),
        }),
        (None, None) => Address::Local,
    })
}

fn parse(specs: &[String]) -> Result<Vec<(&str, Kind)>> {
    ensure!(!specs.is_empty(), "Expected at least one backend");
    let mut names = HashSet::new();
    let mut connections = Vec::new();
    for spec in specs {
        let (key, kind) = split(spec);
        if key.is_empty() || key.trim() != key || crate::clean(key) != key || !names.insert(key) {
            bail!("Empty, invalid or duplicate connection name {key:?}")
        }
        let Some(kind) = Kind::parse(kind) else {
            bail!("Unknown backend {kind:?}, expected herdr-core or rex")
        };
        connections.push((key, kind));
    }
    Ok(connections)
}

fn validate<'a>(
    connections: &[(&str, Kind)],
    source: &str,
    settings: impl IntoIterator<Item = (&'a String, &'a String)>,
) -> Result<()> {
    let mut seen = HashSet::new();
    for (key, value) in settings {
        if !connections.iter().any(|(name, _)| *name == key) {
            let (closest, _) = connections
                .iter()
                .min_by_key(|(name, _)| strsim::osa_distance(key, name))
                .unwrap();
            bail!("No backend named {key:?} in {source}. Did you mean {closest:?}?")
        }
        if !seen.insert(key) {
            bail!("Duplicate {source} setting for {key:?}")
        }
        if value.trim().is_empty() || value.contains(char::is_control) {
            bail!("Empty or invalid {source} value for {key:?}")
        }
        if matches!(source, "[ssh]" | "--ssh")
            && (value.starts_with('-') || value.contains(char::is_whitespace))
        {
            bail!("Invalid SSH host for {key}")
        }
    }
    Ok(())
}

pub enum Edit {
    /// Replace this machine, or append a new one. Refused if the machine
    /// no longer matches the file, so an outside change is never undone.
    Save(Option<Machine>, Machine),
    Remove(Machine),
    Set(&'static str, Value),
}

/// Set or clear a machine's entry. A rename carries over its comments.
fn assign(
    doc: &mut DocumentMut,
    table: &str,
    old: Option<&str>,
    name: &str,
    value: Option<&str>,
) -> Result<()> {
    if value.is_none() && doc.get(table).is_none() {
        return Ok(());
    }
    let item = doc.entry(table).or_insert_with(toml_edit::table);
    let key = |name: &str, old: &Key| Key::new(name).with_leaf_decor(old.leaf_decor().clone());
    if let Some(old) = old.filter(|old| *old != name) {
        // Rebuild in the same order, so that comments between entries stay put.
        if let Some(items) = item.as_table_mut() {
            let names: Vec<String> = items.iter().map(|(k, _)| k.into()).collect();
            let entries: Vec<_> = names.iter().filter_map(|k| items.remove_entry(k)).collect();
            for (k, entry) in entries {
                let k = if k.get() == old { key(name, &k) } else { k };
                items.insert_formatted(&k, entry);
            }
        } else if let Some(items) = item.as_inline_table_mut() {
            let names: Vec<String> = items.iter().map(|(k, _)| k.into()).collect();
            let entries: Vec<_> = names.iter().filter_map(|k| items.remove_entry(k)).collect();
            for (k, entry) in entries {
                let k = if k.get() == old { key(name, &k) } else { k };
                items.insert_formatted(&k, entry);
            }
        }
    }
    let items = item
        .as_table_like_mut()
        .with_context(|| format!("[{table}] is not a table"))?;
    if let Some(entry) = items.get_mut(name).and_then(Item::as_value_mut)
        && let Some(value) = value
    {
        let decor = entry.decor().clone();
        *entry = value.into();
        *entry.decor_mut() = decor;
        return Ok(());
    }
    if let Some(items) = item.as_inline_table_mut() {
        match value {
            Some(value) => append_inline(items, name, value),
            None => remove_inline(items, name),
        }
    } else if let Some(items) = item.as_table_mut() {
        match value {
            Some(value) => {
                items.insert(name, toml_edit::value(value));
            }
            None => remove_line(items, name),
        }
        // Take an empty header away, unless it carries a comment.
        let decor = text(items.decor().prefix()) + &text(items.decor().suffix());
        if items.is_empty() && !decor.contains('#') {
            doc.remove(table);
        }
    }
    Ok(())
}

// TOML keeps a comment that follows a comma with the next entry, or with the
// end of the list. These work out who owns the text around an entry, given
// its own prefix and suffix and the text before the closing bracket.

fn text(raw: Option<&toml_edit::RawString>) -> String {
    raw.and_then(|r| r.as_str()).unwrap_or_default().to_owned()
}

/// The prefix of a new last entry and the new end, or None for a plain list.
fn appended(before: &str, suffix: &str, end: &str) -> Option<(String, String)> {
    let end = format!("{suffix}{end}");
    let indent = before.rsplit_once('\n').map(|(_, indent)| indent);
    // Notes on their own lines before the bracket stay at the end.
    match (end.split_once('\n'), indent) {
        (Some((head, tail)), indent) => Some((
            format!("{head}\n{}", indent.unwrap_or("  ")),
            format!("\n{tail}"),
        )),
        (None, Some(indent)) => Some((format!("\n{indent}"), end)),
        (None, None) => None,
    }
}

/// The text left between the neighbours of a removed entry.
fn joined(before: String, suffix: String, after: String, last: bool) -> String {
    let after = if last { suffix + &after } else { after };
    match (before.split_once('\n'), after.find('\n')) {
        // The rest of the previous line, then everything from the next one.
        (Some((previous, _)), Some(at)) => format!("{previous}{}", &after[at..]),
        (Some((previous, _)), None) => format!("{previous}\n"),
        // On a shared line, a comment right behind the entry belongs to it.
        (None, Some(at)) => after[at..].into(),
        (None, None) if last => after,
        (None, None) => before,
    }
}

fn append(list: &mut Array, spec: String) {
    let end = text(Some(list.trailing()));
    let last = list.len().wrapping_sub(1);
    if let Some(old) = list.get_mut(last)
        && let decor = old.decor_mut()
        && let Some((prefix, end)) = appended(&text(decor.prefix()), &text(decor.suffix()), &end)
    {
        decor.set_suffix("");
        list.push_formatted(Value::from(spec).decorated(prefix, ""));
        list.set_trailing(end);
    } else {
        list.push(spec);
    }
}
fn append_inline(items: &mut InlineTable, name: &str, value: &str) {
    let end = text(Some(items.trailing()));
    let last = items.iter().last().map(|(key, _)| key.to_owned());
    let around = last.as_ref().and_then(|last| {
        let before = text(items.key(last)?.leaf_decor().prefix());
        let suffix = text(items.get(last)?.decor().suffix());
        appended(&before, &suffix, &end)
    });
    if let (Some((prefix, end)), Some(last)) = (around, last) {
        items.get_mut(&last).unwrap().decor_mut().set_suffix("");
        let key = Key::new(name).with_leaf_decor(Decor::new(prefix, " "));
        items.insert_formatted(&key, Value::from(value).decorated(" ", ""));
        items.set_trailing(end);
    } else {
        items.insert(name, value.into());
    }
}

fn remove(list: &mut Array, i: usize) {
    let decor = list.get(i).unwrap().decor().clone();
    let last = i + 1 == list.len();
    let after = match list.get(i + 1) {
        Some(next) => text(next.decor().prefix()),
        None => text(Some(list.trailing())),
    };
    let rest = joined(text(decor.prefix()), text(decor.suffix()), after, last);
    list.remove(i);
    match list.get_mut(i) {
        Some(next) => next.decor_mut().set_prefix(rest),
        None => list.set_trailing(rest),
    }
}
/// A comment set apart by a blank line is about the section, not this entry.
fn remove_line(items: &mut toml_edit::Table, name: &str) {
    let names: Vec<String> = items.iter().map(|(key, _)| key.into()).collect();
    let Some((key, _)) = items.remove_entry(name) else {
        return;
    };
    let before = text(key.leaf_decor().prefix());
    let next = names.iter().skip_while(|key| *key != name).nth(1);
    if let Some((section, _)) = before.rsplit_once("\n\n")
        && section.contains('#')
        && let Some(mut next) = next.and_then(|next| items.key_mut(next))
    {
        let own = text(next.leaf_decor().prefix());
        next.leaf_decor_mut()
            .set_prefix(format!("{section}\n\n{}", own.trim_start_matches('\n')));
    }
}
fn remove_inline(items: &mut InlineTable, name: &str) {
    let names: Vec<String> = items.iter().map(|(key, _)| key.into()).collect();
    let Some(i) = names.iter().position(|key| key == name) else {
        return;
    };
    let next = names.get(i + 1);
    let after = match next.and_then(|next| items.key(next)) {
        Some(next) => text(next.leaf_decor().prefix()),
        None => text(Some(items.trailing())),
    };
    let Some((key, value)) = items.remove_entry(name) else {
        return;
    };
    let before = text(key.leaf_decor().prefix());
    let rest = joined(before, text(value.decor().suffix()), after, next.is_none());
    match next.and_then(|next| items.key_mut(next)) {
        Some(mut next) => next.leaf_decor_mut().set_prefix(rest),
        None => items.set_trailing(rest),
    }
}

/// Comments at the top that are set apart from the first setting by a blank
/// line, or the whole file if it holds nothing else.
fn header(raw: &str) -> &str {
    let mut end = 0;
    let mut at = 0;
    for line in raw.split_inclusive('\n') {
        at += line.len();
        match line.trim() {
            "" => end = at,
            line if line.starts_with('#') => {}
            _ => return &raw[..end],
        }
    }
    raw
}

/// Apply one edit to the current file and return the resulting settings.
pub fn edit(path: &Path, cli: &Overrides, edit: Edit) -> Result<Config> {
    let before = raw(path)?;
    let config: Config = toml::from_str(&before)?;
    // The editor works with plain newlines. Restore the file's own at the end.
    let windows = before.contains("\r\n");
    let raw = before.replace("\r\n", "\n");
    // Repairing a file by hand is safer than editing around what is wrong.
    config.key()?;
    parse(&config.backends)?;
    // An option can stand in for a value that would not work without it.
    let standalone = config.connections(&Overrides::default()).is_ok();
    let mut doc: DocumentMut = raw.parse()?;
    match edit {
        Edit::Set(key, mut value) => {
            if let Some(old) = doc.get(key).and_then(Item::as_value) {
                *value.decor_mut() = old.decor().clone();
            }
            doc[key] = Item::Value(value);
        }
        Edit::Save(..) | Edit::Remove(_) => {
            let (original, machine) = match edit {
                Edit::Save(original, machine) => (original, Some(machine)),
                Edit::Remove(original) => (Some(original), None),
                Edit::Set(..) => unreachable!(),
            };
            let index = match &original {
                Some(old) => {
                    let machines = config.machines();
                    let index = machines
                        .iter()
                        .position(|m| m.name == old.name)
                        .with_context(|| format!("{} is no longer in the config file", old.name))?;
                    ensure!(
                        machines[index] == *old,
                        "{} was changed outside this menu. Go back and open it again",
                        old.name
                    );
                    Some(index)
                }
                None => None,
            };
            let list = doc
                .entry("backends")
                .or_insert_with(|| {
                    toml_edit::value(
                        config
                            .backends
                            .iter()
                            .map(String::as_str)
                            .collect::<Array>(),
                    )
                })
                .as_array_mut()
                .context("backends is not a list")?;
            if let Some(machine) = &machine {
                ensure!(
                    !machine.name.contains('='),
                    "A machine name cannot contain ="
                );
                let spec = if machine.name == machine.kind.name() {
                    machine.name.clone()
                } else {
                    format!("{}={}", machine.name, machine.kind.name())
                };
                match index {
                    Some(i) => {
                        list.replace(i, spec);
                    }
                    None => append(list, spec),
                }
            } else if let Some(i) = index {
                ensure!(list.len() > 1, "Keep at least one machine");
                remove(list, i);
            }
            let old = original.as_ref().map(|m| m.name.as_str());
            let (name, host, socket) = match &machine {
                Some(m) => (m.name.as_str(), m.host.as_deref(), m.socket.as_deref()),
                None => (old.unwrap_or_default(), None, None),
            };
            assign(&mut doc, "ssh", old, name, host)?;
            assign(&mut doc, "sockets", old, name, socket)?;
        }
    }
    let mut text = doc.to_string();
    // New settings go before the first table. Keep the file's header first.
    let header = header(&raw);
    if header.contains('#') && !text.starts_with(header) {
        // It moved along with a table, or left with a removed first entry.
        if let Some(at) = text.find(header) {
            text.replace_range(at..at + header.len(), "");
        }
        let end = if header.ends_with('\n') { "" } else { "\n" };
        text.insert_str(0, &format!("{header}{end}"));
    }
    let config: Config = toml::from_str(&text)?;
    config.key()?;
    if standalone {
        config.connections(&Overrides::default())?;
    }
    let options = !(cli.backends.is_empty() && cli.sockets.is_empty() && cli.ssh.is_empty());
    config.connections(cli).map_err(|e| match options {
        true => e.context("Conflicts with the options this run was started with"),
        false => e,
    })?;
    if text != raw {
        if windows {
            text = text.replace('\n', "\r\n");
        }
        write(path, &before, &text)?;
    }
    Ok(config)
}

fn write(path: &Path, before: &str, text: &str) -> Result<()> {
    // Replace the target of a symlink, never the link kept in a dotfiles tree.
    let target = if fs::symlink_metadata(path).is_ok() {
        path.canonicalize()?
    } else {
        path.to_owned()
    };
    let dir = target.parent().context("missing config directory")?;
    fs::create_dir_all(dir)?;
    let mode = match fs::metadata(&target) {
        Ok(meta) => {
            // A rename would silently replace a file marked read-only.
            fs::File::options().write(true).open(&target)?;
            meta.permissions().mode() & 0o777
        }
        Err(_) => 0o600,
    };
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    file.write_all(text.as_bytes())?;
    file.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    file.as_file().sync_all()?;
    // Syncing can take long enough for an editor to save in the meantime.
    ensure!(
        raw(path)? == before,
        "The file changed at the same moment. Try again"
    );
    file.persist(&target)?;
    Ok(())
}

/// Aliases from the user's OpenSSH config, in file order. Patterns are skipped.
pub fn ssh_hosts(home: &Path) -> Vec<String> {
    let mut hosts = Vec::new();
    collect(&home.join(".ssh/config"), home, 0, &mut hosts);
    hosts
}
fn collect(path: &Path, home: &Path, depth: usize, hosts: &mut Vec<String>) {
    let Ok(text) = raw(path) else { return };
    for line in text.lines() {
        let line = line.trim();
        let Some((key, rest)) = line.split_once(|c: char| c.is_whitespace() || c == '=') else {
            continue;
        };
        let words = words(rest.trim_start_matches(|c: char| c.is_whitespace() || c == '='));
        if key.eq_ignore_ascii_case("host") {
            for host in words {
                if !host.is_empty()
                    && !host.starts_with(['!', '-'])
                    && !host.contains(['*', '?'])
                    && !host.contains(char::is_whitespace)
                    && crate::clean(&host) == host
                    && !hosts.contains(&host)
                {
                    hosts.push(host);
                }
            }
        } else if key.eq_ignore_ascii_case("include") && depth < 4 {
            for word in words {
                let path = match word.strip_prefix("~/") {
                    Some(rest) => home.join(rest),
                    None => home.join(".ssh").join(&word),
                };
                for file in expand(&path) {
                    collect(&file, home, depth + 1, hosts);
                }
            }
        }
    }
}
/// Split like OpenSSH: quotes group words and an unquoted # starts a comment.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() && !rest.starts_with('#') {
        let (word, after) = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').unwrap_or((quoted, "")),
            None => rest.split_at(rest.find(char::is_whitespace).unwrap_or(rest.len())),
        };
        words.push(word.into());
        rest = after.trim_start();
    }
    words
}
/// Include patterns almost always end in a single `*`, e.g. config.d/*.conf.
fn expand(path: &Path) -> Vec<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let Some((before, after)) = name.split_once('*') else {
        return vec![path.into()];
    };
    let mut files: Vec<_> = path
        .parent()
        .and_then(|dir| fs::read_dir(dir).ok())
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.len() >= before.len() + after.len()
                && name.starts_with(before)
                && name.ends_with(after)
                && (before.starts_with('.') || !name.starts_with('.'))
        })
        .map(|entry| entry.path())
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(name: &str, host: Option<&str>, socket: Option<&str>) -> Machine {
        Machine {
            name: name.into(),
            kind: Kind::Rex,
            host: host.map(Into::into),
            socket: socket.map(Into::into),
        }
    }
    fn apply(path: &Path, change: Edit) -> Result<Config> {
        edit(path, &Overrides::default(), change)
    }

    #[test]
    fn edits_keep_comments_and_unrelated_changes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("corral/config.toml");
        // The first edit creates the file and keeps the default machines.
        let config = apply(&path, Edit::Save(None, machine("mba", Some("mba"), None))).unwrap();
        assert_eq!(config.backends, ["herdr-core", "rex", "mba=rex"]);
        assert_eq!(config.ssh["mba"], "mba");
        fs::write(
            &path,
            "# mine\nprefix = 'ctrl-a' # keep\nbackends = [\n  'rex', # here\n  'old=rex',\n]\n[ssh]\nold = 'box' # why\n[sockets]\nold = '/x'\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
        apply(&path, Edit::Set("sidebar", false.into())).unwrap();
        apply(&path, Edit::Set("prefix", "ctrl-g".into())).unwrap();
        let config = apply(
            &path,
            Edit::Save(
                Some(machine("old", Some("box"), Some("/x"))),
                machine("old", Some("new"), None),
            ),
        )
        .unwrap();
        assert!(!config.sidebar && config.sockets.is_empty());
        let text = fs::read_to_string(&path).unwrap();
        for kept in ["# mine", "# keep", "# here", "# why", "ctrl-g"] {
            assert!(text.contains(kept), "{kept}: {text}");
        }
        let config = apply(
            &path,
            Edit::Save(
                Some(machine("old", Some("new"), None)),
                machine("lab", Some("new"), Some("/y")),
            ),
        )
        .unwrap();
        assert_eq!(config.backends, ["rex", "lab=rex"]);
        assert_eq!(
            config.machines()[1],
            machine("lab", Some("new"), Some("/y"))
        );
        assert!(!config.ssh.contains_key("old"));
        assert!(fs::read_to_string(&path).unwrap().contains("# why"));
        let lab = machine("lab", Some("new"), Some("/y"));
        let config = apply(&path, Edit::Remove(lab)).unwrap();
        assert!(config.ssh.is_empty() && config.sockets.is_empty());
        assert!(!fs::read_to_string(&path).unwrap().contains("[ssh]"));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn removal_takes_only_its_own_comment() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for (before, name, after) in [
            (
                "[ # all\n  'rex', # one\n  # above\n  'lab=rex', # two\n  'x=rex', # three\n]",
                "lab",
                "[ # all\n  'rex', # one\n  'x=rex', # three\n]",
            ),
            (
                "[\n  'rex', # one\n  'lab=rex', # two\n]",
                "lab",
                "[\n  'rex', # one\n]",
            ),
            (
                "[\n  'rex', # one\n  'lab=rex' # two\n]",
                "lab",
                "[\n  'rex' # one\n]",
            ),
            (
                "[\n  'rex', # one\n  'lab=rex', # two\n]",
                "rex",
                "[\n  'lab=rex', # two\n]",
            ),
            ("['rex', 'lab=rex', # two\n]", "lab", "['rex',\n]"),
            ("['lab=rex', # two\n  'rex']", "lab", "[\n  'rex']"),
            ("['rex', 'lab=rex' # two\n]", "lab", "['rex'\n]"),
            ("['rex', 'lab=rex']", "rex", "['lab=rex']"),
            ("['rex', 'lab=rex']", "lab", "['rex']"),
            ("['rex', 'lab=rex', 'x=rex']", "lab", "['rex', 'x=rex']"),
        ] {
            fs::write(&path, format!("backends = {before}\n")).unwrap();
            apply(&path, Edit::Remove(machine(name, None, None))).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text, format!("backends = {after}\n"), "{before}");
        }
    }

    #[test]
    fn additions_and_renames_leave_comments_with_their_entries() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for (before, after) in [
            ("['rex']", "['rex', \"x=rex\"]"),
            ("[\n  'rex', # one\n]", "[\n  'rex', # one\n  \"x=rex\",\n]"),
            ("[\n  'rex' # one\n]", "[\n  'rex', # one\n  \"x=rex\"\n]"),
            (
                "['rex', 'y=rex', # y\n]",
                "['rex', 'y=rex', # y\n  \"x=rex\",\n]",
            ),
            (
                "[\n  'rex',\n  'y=rex']",
                "[\n  'rex',\n  'y=rex',\n  \"x=rex\"]",
            ),
        ] {
            fs::write(&path, format!("backends = {before}\n")).unwrap();
            apply(&path, Edit::Save(None, machine("x", None, None))).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert_eq!(text, format!("backends = {after}\n"), "{before}");
        }
        fs::write(
            &path,
            "backends = ['lab=rex']\nssh = {\n  # about lab\n  lab = 'box'\n}\n",
        )
        .unwrap();
        let old = machine("lab", Some("box"), None);
        let new = machine("den", Some("box"), None);
        assert_eq!(
            apply(&path, Edit::Save(Some(old), new)).unwrap().ssh["den"],
            "box"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# about lab"), "{text}");
    }

    #[test]
    fn every_sequence_of_edits_keeps_each_comment_beside_its_entry() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        // Digits 0 to 3 remove that entry, 4 adds one and 5 renames the first.
        let run = |comma: bool, above: bool, mut steps: usize| {
            let mut names: Vec<String> = ["a", "b", "c"].map(Into::into).into();
            let mut comments = names.clone();
            let mut text = String::from("backends = [\n");
            for (i, name) in names.iter().enumerate() {
                if above {
                    text += &format!("  # above {name}\n");
                }
                let comma = if comma || i < 2 { "," } else { "" };
                text += &format!("  '{name}=rex'{comma} # note {name}\n");
            }
            text += "  # end of list\n]\nssh = {\n";
            for (i, name) in names.iter().enumerate() {
                if above {
                    text += &format!("  # above {name}\n");
                }
                let comma = if comma || i < 2 { "," } else { "" };
                text += &format!("  {name} = 'host'{comma} # note {name}\n");
            }
            fs::write(&path, text + "  # end of list\n}\n").unwrap();
            let machine = |name: &str| machine(name, Some("host"), None);
            for step in 0..4 {
                let op = steps % 6;
                steps /= 6;
                let edit = match op {
                    4 => {
                        let name = format!("new{step}");
                        names.push(name.clone());
                        comments.push(String::new());
                        Edit::Save(None, machine(&name))
                    }
                    5 => {
                        let old = std::mem::replace(&mut names[0], format!("re{step}"));
                        Edit::Save(Some(machine(&old)), machine(&names[0]))
                    }
                    i if i < names.len() && names.len() > 1 => {
                        comments.remove(i);
                        Edit::Remove(machine(&names.remove(i)))
                    }
                    _ => continue,
                };
                let config = apply(&path, edit).unwrap();
                let specs: Vec<_> = names.iter().map(|n| format!("{n}=rex")).collect();
                assert_eq!(config.backends, specs);
                assert!(
                    config
                        .ssh
                        .keys()
                        .eq(names.iter().collect::<std::collections::BTreeSet<_>>())
                );
                let text = fs::read_to_string(&path).unwrap();
                let lines: Vec<_> = text.lines().collect();
                let sections = ["=rex", " = "];
                for ((name, comment), after) in names
                    .iter()
                    .zip(&comments)
                    .flat_map(|entry| sections.map(|section| (entry, section)))
                {
                    let at = lines
                        .iter()
                        .position(|l| {
                            l.trim_start_matches([' ', '\'', '"'])
                                .starts_with(&format!("{name}{after}"))
                        })
                        .unwrap();
                    let note = lines[at].split_once("# ").map_or("", |(_, note)| note);
                    let expected = if comment.is_empty() {
                        String::new()
                    } else {
                        format!("note {comment}")
                    };
                    assert_eq!(note, expected, "{name} in\n{text}");
                    if above && !comment.is_empty() {
                        assert_eq!(lines[at - 1].trim(), format!("# above {comment}"), "{text}");
                    }
                }
                let kept = comments.iter().filter(|c| !c.is_empty()).count();
                let ends = ["  # end of list\n]", "  # end of list\n}"];
                assert!(ends.iter().all(|end| text.contains(end)), "{text}");
                let total = 2 * kept * (1 + usize::from(above)) + 2;
                assert_eq!(text.matches('#').count(), total, "{text}");
            }
        };
        for steps in 0..6usize.pow(4) {
            for style in 0..4 {
                run(style & 1 == 0, style & 2 == 0, steps);
            }
        }
    }

    #[test]
    fn a_file_header_stays_at_the_top() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        for (before, after) in [
            ("# mine", "# mine\nlog = true\n"),
            ("# mine\n\n# more\n", "# mine\n\n# more\nlog = true\n"),
            (
                "# mine\n\n# hosts\n[ssh]\nrex = 'x'\n",
                "# mine\n\nlog = true\n# hosts\n[ssh]\nrex = 'x'\n",
            ),
            ("# about log\nlog = false\n", "# about log\nlog = true\n"),
        ] {
            fs::write(&path, before).unwrap();
            apply(&path, Edit::Set("log", true.into())).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), after, "{before}");
        }
        for before in [
            "# mine\n\nsockets.rex = '/x'\n",
            "# mine\n\nsockets.rex = '/x'\nsockets.herdr-core = '/y'\n",
            "# mine\n\n[sockets]\nrex = '/x'\n",
            "# mine\n\nssh = {}\nsockets = { rex = '/x' }\n",
        ] {
            fs::write(&path, before).unwrap();
            apply(&path, Edit::Remove(machine("rex", None, Some("/x")))).unwrap();
            let text = fs::read_to_string(&path).unwrap();
            assert!(text.starts_with("# mine\n\n"), "{before} became {text}");
            assert_eq!(text.matches("# mine").count(), 1);
        }
        let before = "[ssh]\n# at home\n\n# box\nrex = 'x'\n# other\nherdr-core = 'y'\n";
        fs::write(&path, before).unwrap();
        apply(&path, Edit::Remove(machine("rex", Some("x"), None))).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(
            text.contains("[ssh]\n# at home\n\n# other\nherdr-core = 'y'\n")
                && !text.contains("# box"),
            "{text}"
        );
        // Windows line endings stay, and do not confuse the search for the header.
        fs::write(&path, "# mine\r\n\r\n[ssh]\r\nrex = 'x'\r\n").unwrap();
        apply(&path, Edit::Set("log", true.into())).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# mine\r\n\r\nlog = true\r\n[ssh]\r\nrex = 'x'\r\n"
        );
    }

    #[test]
    fn refused_edits_leave_the_file_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let text = "backends = ['rex', 'lab=rex']\n[ssh]\nlab = 'box'\n";
        fs::write(&path, text).unwrap();
        for change in [
            Edit::Save(None, machine("lab", None, None)),
            Edit::Save(None, machine("", None, None)),
            Edit::Save(None, machine("a=b", None, None)),
            Edit::Save(None, machine("x", Some("-oProxyCommand=x"), None)),
            Edit::Save(None, machine("x", Some("box"), Some("relative"))),
            Edit::Save(
                Some(machine("gone", None, None)),
                machine("gone", None, None),
            ),
            Edit::Remove(machine("gone", None, None)),
            // Changed by hand since the menu showed it.
            Edit::Save(
                Some(machine("lab", Some("old"), None)),
                machine("lab", None, None),
            ),
            Edit::Remove(machine("lab", None, None)),
            Edit::Set("prefix", "ctrl-i".into()),
        ] {
            assert!(apply(&path, change).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        // Removing it would make a restart with the same options fail.
        let cli = Overrides {
            ssh: vec![("lab".into(), "other".into())],
            ..Default::default()
        };
        assert!(edit(&path, &cli, Edit::Remove(machine("lab", Some("box"), None))).is_err());
        // An option can replace a saved value that is not valid on its own.
        fs::write(&path, format!("{text}[sockets]\nlab = '~/x'\n")).unwrap();
        assert!(edit(&path, &cli, Edit::Set("log", true.into())).is_err());
        let cli = Overrides {
            sockets: vec![("lab".into(), "/live".into())],
            ..Default::default()
        };
        assert!(
            edit(&path, &cli, Edit::Set("log", true.into()))
                .unwrap()
                .log
        );
        let (old, new) = (
            machine("lab", Some("box"), Some("~/x")),
            machine("lab", Some("box"), Some("/x")),
        );
        edit(&path, &cli, Edit::Save(Some(old), new)).unwrap();
        fs::write(&path, text).unwrap();
        apply(&path, Edit::Remove(machine("rex", None, None))).unwrap();
        assert!(apply(&path, Edit::Remove(machine("lab", Some("box"), None))).is_err());
        // An unknown server type must not pass for the one the menu showed.
        let unknown = "backends = ['rex', 'lab=bogus']\n";
        fs::write(&path, unknown).unwrap();
        let lab = machine("lab", None, None);
        assert!(apply(&path, Edit::Save(Some(lab.clone()), lab)).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), unknown);
        fs::write(&path, "broken = ").unwrap();
        assert!(apply(&path, Edit::Set("log", true.into())).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "broken = ");
    }

    #[test]
    fn symlinks_stay_links_and_read_only_files_are_respected() {
        let root = tempfile::tempdir().unwrap();
        let real = root.path().join("dotfiles.toml");
        let link = root.path().join("config.toml");
        fs::write(&real, "log = false\n").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        apply(&link, Edit::Set("log", true.into())).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
        assert_eq!(fs::read_to_string(&real).unwrap(), "log = true\n");
        fs::set_permissions(&real, fs::Permissions::from_mode(0o400)).unwrap();
        if fs::File::options().write(true).open(&real).is_err() {
            assert!(apply(&link, Edit::Set("log", false.into())).is_err());
        }
    }

    #[test]
    fn titles_name_the_server_and_the_machine() {
        for (kind, name, title) in [
            (Kind::Rex, "rex", "rex"),
            (Kind::Herdr, "herdr-core", "herdr-core"),
            (Kind::Rex, "mba", "rex · mba"),
            (Kind::Herdr, "mba-herdr", "herdr · mba"),
            (Kind::Herdr, "mba-herdr-core", "herdr · mba"),
            (Kind::Rex, "mba-herdr", "rex · mba-herdr"),
            (Kind::Rex, "-rex", "rex · -rex"),
        ] {
            assert_eq!(kind.title(name), title);
        }
    }

    #[test]
    fn a_change_during_the_save_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        fs::write(&path, "log = false\n").unwrap();
        assert!(write(&path, "log = true\n", "accent = 'red'\n").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "log = false\n");
        // Nothing temporary stays behind.
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn ssh_aliases_skip_patterns_and_follow_includes() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join(".ssh");
        fs::create_dir_all(dir.join("config.d")).unwrap();
        fs::write(
            dir.join("config"),
            "Include config.d/*.conf\nHost mba  studio # desk\n  HostName x\nhost=vm\nHost * !bad web-?\nHost mba\nInclude config\n",
        )
        .unwrap();
        fs::write(
            dir.join("config.d/work.conf"),
            "Host \"dev\" \"two words\"\n",
        )
        .unwrap();
        fs::write(dir.join("config.d/work.bak"), "Host stale\n").unwrap();
        assert_eq!(ssh_hosts(root.path()), ["dev", "mba", "studio", "vm"]);
        assert!(ssh_hosts(Path::new("/nonexistent")).is_empty());
    }
}
