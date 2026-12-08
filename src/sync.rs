//! Bidirectional sync between a Rice project and Roblox Studio.
//!
//! Rice's native manifest maps source files to DataModel paths. The plugin applies that manifest
//! to Studio and sends Studio-created changes back through the same route configuration.
//!
//! Protocol (localhost HTTP, JSON):
//!   GET  /snapshot        -> { name, seq, mounts, changes }   (disk wins on connect)
//!   GET  /poll?since=N    -> { seq, mounts, changes }         (long-poll, disk -> Studio)
//!   POST /push {changes}  -> { ok, errors }                   (Studio -> disk)
//!   POST /sourcemap {tree} -> { ok, errors }                  (Studio DataModel -> sourcemap.json)

use crate::SourceTree::{ProjectEntry, RiceProject, ScriptClass, SourcemapNode};
use notify::RecursiveMode;
use notify_debouncer_mini::{new_debouncer, DebounceEventResult};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use std::{fs, thread};
use tiny_http::{Header, Method, Request, Response, Server};

const SOURCE_FOLDER_NAME: &str = "Source";
const STARTUP_FOLDER_NAME: &str = "Startup";
const CONFIG_FILE_NAME: &str = "rice.json";
const DEFAULT_ROUTE: &str = "*";
/// Rice renames these to <ParentFolder><Name>, so Studio-created scripts must not use them.
const GENERIC_NAMES: &[&str] = &["server", "client", "utils", "types", "init"];

// ───────────────────────── kinds & wire types ─────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Server,
    Client,
    Module,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Server => "server",
            Kind::Client => "client",
            Kind::Module => "module",
        }
    }
    fn parse(s: &str) -> Option<Kind> {
        match s {
            "server" => Some(Kind::Server),
            "client" => Some(Kind::Client),
            "module" => Some(Kind::Module),
            _ => None,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
struct Change {
    /// "write" | "delete" | "mkdir"
    op: String,
    /// Instance path from DataModel
    path: Vec<String>,
    /// "server" | "client" | "module" | "folder"
    kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<String>,
    #[serde(default, rename = "hasChildren")]
    has_children: bool,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct StudioNode {
    name: String,
    class_name: String,
    #[serde(default)]
    children: Vec<StudioNode>,
}

fn sourcemap_node(
    node: &StudioNode,
    path: &mut Vec<String>,
    state: &State,
) -> Result<SourcemapNode, String> {
    let is_root = node.name == "game" && node.class_name == "DataModel";
    if !is_root && !validSegment(&node.name) {
        return Err(format!("invalid Studio instance name `{}`", node.name));
    }

    if !is_root {
        path.push(node.name.clone());
    }
    let file_paths = state
        .i2f
        .get(path)
        .filter(|_| {
            matches!(
                node.class_name.as_str(),
                "Script" | "LocalScript" | "ModuleScript"
            )
        })
        .map(|file| -> Result<Vec<String>, String> {
            let relative = file
                .strip_prefix(&state.root)
                .map_err(|error| format!("source path is outside project root: {error}"))?;
            let source_path = relative
                .iter()
                .map(|segment| segment.to_string_lossy().to_string())
                .collect::<Vec<_>>()
                .join("/");
            Ok(vec![source_path])
        })
        .transpose()?
        .unwrap_or_default();
    let children = node
        .children
        .iter()
        .map(|child| sourcemap_node(child, path, state))
        .collect::<Result<Vec<_>, _>>()?;
    if !is_root {
        path.pop();
    }

    Ok(SourcemapNode {
        name: node.name.clone(),
        class_name: node.class_name.clone(),
        file_paths,
        children,
    })
}

fn change(op: &str, path: Vec<String>, kind: &str, source: Option<String>) -> Change {
    Change {
        op: op.into(),
        path,
        kind: kind.into(),
        source,
        has_children: false,
    }
}

fn orderChanges(changes: &mut [Change]) {
    changes.sort_by(|left, right| {
        let leftIsDelete = left.op == "delete";
        let rightIsDelete = right.op == "delete";
        if leftIsDelete != rightIsDelete {
            return rightIsDelete.cmp(&leftIsDelete);
        }
        let depthOrder = if leftIsDelete {
            right.path.len().cmp(&left.path.len())
        } else {
            left.path.len().cmp(&right.path.len())
        };
        depthOrder.then_with(|| {
            let leftPriority = if left.op == "mkdir" { 0 } else { 1 };
            let rightPriority = if right.op == "mkdir" { 0 } else { 1 };
            leftPriority
                .cmp(&rightPriority)
                .then_with(|| left.path.cmp(&right.path))
        })
    });
}

// ───────────────────────── Rice naming rules ─────────────────────────

fn is_script_source(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|extension| extension.to_str()),
        Some("lua" | "luau")
    )
}

/// Canonicalize, falling back to canonical(parent)/name for files that no longer exist.
fn norm(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    if let (Some(parent), Some(name)) = (p.parent(), p.file_name()) {
        if let Ok(c) = fs::canonicalize(parent) {
            return c.join(name);
        }
    }
    p.to_path_buf()
}

fn to_pascal(s: &str) -> String {
    if s.eq_ignore_ascii_case("ui") {
        return "UI".into();
    }
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
    }
}

fn lower_first(s: &str) -> String {
    if s == "UI" {
        return "ui".into();
    }
    let mut c = s.chars();
    match c.next() {
        None => String::new(),
        Some(f) => f.to_lowercase().collect::<String>() + c.as_str(),
    }
}

fn find_dir(base: &Path, segment: &str) -> Option<PathBuf> {
    for entry in fs::read_dir(base).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() && to_pascal(&entry.file_name().to_string_lossy()) == segment {
            return Some(path);
        }
    }
    None
}

/// `@server` / `@client` tags only route files; native suffixes determine script class.
fn file_kind(path: &Path) -> Kind {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let stem = name
        .strip_suffix(".luau")
        .or_else(|| name.strip_suffix(".lua"))
        .unwrap_or(&name);
    let base = stem.rsplit_once('@').map(|(base, _)| base).unwrap_or(stem);
    let base = base.trim_end();
    if base.ends_with(".server") || base == "init.server" {
        Kind::Server
    } else if base.ends_with(".client") || base == "init.client" {
        Kind::Client
    } else {
        Kind::Module
    }
}

// ───────────────────────── project mapping ─────────────────────────

#[derive(Default)]
struct Maps {
    f2i: HashMap<PathBuf, Vec<String>>,
    i2f: HashMap<Vec<String>, PathBuf>,
    folders: HashSet<Vec<String>>,
    roots: Vec<Vec<String>>,
}

impl Maps {
    fn add_file(&mut self, file: PathBuf, inst: Vec<String>) -> Result<(), String> {
        let f = norm(&file);
        if self.f2i.contains_key(&f) {
            return Err(format!(
                "source file {} is mapped more than once",
                f.display()
            ));
        }
        if self.i2f.contains_key(&inst) {
            return Err(format!(
                "instance path `{}` is mapped more than once",
                inst.join(".")
            ));
        }
        self.f2i.insert(f.clone(), inst.clone());
        self.i2f.insert(inst, f);
        Ok(())
    }
}

fn validSegment(segment: &str) -> bool {
    !segment.is_empty() && segment != "." && segment != ".." && !segment.contains(['/', '\\'])
}

fn collectEntries(
    entries: &[ProjectEntry],
    parent: &[String],
    root: &Path,
    maps: &mut Maps,
) -> Result<(), String> {
    let mut siblingNames = HashSet::new();
    for entry in entries {
        let (name, children) = match entry {
            ProjectEntry::Folder { name, children }
            | ProjectEntry::Script { name, children, .. } => (name, children),
        };
        if !validSegment(name) {
            return Err(format!("invalid project entry name `{name}`"));
        }
        if !siblingNames.insert(name) {
            return Err(format!("duplicate project entry `{name}`"));
        }
        let mut path = parent.to_vec();
        path.push(name.clone());

        match entry {
            ProjectEntry::Folder { .. } => {
                maps.folders.insert(path.clone());
            }
            ProjectEntry::Script { source, class, .. } => {
                let relativePath = Path::new(source);
                if relativePath.is_absolute()
                    || relativePath
                        .components()
                        .any(|component| !matches!(component, std::path::Component::Normal(_)))
                    || !is_script_source(relativePath)
                {
                    return Err(format!("invalid script source path `{source}`"));
                }
                let file = root.join(relativePath);
                if !file.is_file() {
                    return Err(format!("script source `{source}` does not exist"));
                }
                let expectedKind = match class {
                    ScriptClass::Module => "module",
                    ScriptClass::Server => "server",
                    ScriptClass::Client => "client",
                };
                if file_kind(&file).as_str() != expectedKind {
                    return Err(format!(
                        "script class for `{source}` does not match its filename"
                    ));
                }
                maps.add_file(file, path.clone())?;
            }
        }
        collectEntries(children, &path, root, maps)?;
    }
    Ok(())
}

fn buildMaps(project: &RiceProject, root: &Path) -> Result<Maps, String> {
    if project.format_version != 1 {
        return Err(format!(
            "unsupported Rice project format version {}",
            project.format_version
        ));
    }

    let mut maps = Maps::default();
    for mount in &project.mounts {
        if mount.at.len() < 2 || mount.at.iter().any(|segment| !validSegment(segment)) {
            return Err(format!("invalid mount path `{}`", mount.at.join(".")));
        }
        if maps.roots.contains(&mount.at) {
            return Err(format!(
                "mount `{}` is declared more than once",
                mount.at.join(".")
            ));
        }
        if mount.at.last().map(String::as_str) == Some(SOURCE_FOLDER_NAME) {
            maps.roots.push(mount.at.clone());
        }
        maps.folders.insert(mount.at.clone());
        collectEntries(&mount.entries, &mount.at, root, &mut maps)?;
    }
    Ok(maps)
}

fn load_routes(root: &Path) -> BTreeMap<String, String> {
    let mut routes = BTreeMap::from([
        (DEFAULT_ROUTE.to_string(), "ReplicatedStorage".to_string()),
        ("server".to_string(), "ServerScriptService".to_string()),
        (
            "client".to_string(),
            "StarterPlayer/StarterPlayerScripts".to_string(),
        ),
    ]);
    if let Ok(text) = fs::read_to_string(root.join(CONFIG_FILE_NAME)) {
        if let Ok(v) = serde_json::from_str::<Value>(&text) {
            if let Some(obj) = v.get("routes").and_then(|r| r.as_object()) {
                for (k, d) in obj {
                    if let Some(d) = d.as_str() {
                        let dest: Vec<&str> = d
                            .split('/')
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect();
                        routes.insert(k.trim().to_lowercase(), dest.join("/"));
                    }
                }
            }
        }
    }
    routes
}

// ───────────────────────── shared state ─────────────────────────

struct State {
    root: PathBuf,
    project_file: PathBuf,
    src: PathBuf,
    routes: BTreeMap<String, String>,
    f2i: HashMap<PathBuf, Vec<String>>,
    i2f: HashMap<Vec<String>, PathBuf>,
    folders: HashSet<Vec<String>>,
    roots: Vec<Vec<String>>,
    /// instance path -> hash of last synced source (echo suppression)
    known: HashMap<Vec<String>, u64>,
    known_dirs: HashSet<Vec<String>>,
    studio_tree: Option<StudioNode>,
    outbox: Vec<(u64, Change)>,
    seq: u64,
}

struct Shared {
    state: Mutex<State>,
    cv: Condvar,
    name: String,
}

fn hash(s: &str) -> u64 {
    let mut h = DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn read_src(p: &Path) -> Option<String> {
    fs::read_to_string(p).ok().map(|s| s.replace("\r\n", "\n"))
}

impl State {
    fn write_sourcemap(&self, tree: &StudioNode) -> Result<(), String> {
        let mut path = Vec::new();
        let sourcemap = sourcemap_node(tree, &mut path, self)?;
        let mut serialized = serde_json::to_string_pretty(&sourcemap)
            .map_err(|error| format!("could not serialize sourcemap: {error}"))?;
        serialized.push('\n');

        let output = self.root.join("sourcemap.json");
        let temporary = self.root.join("sourcemap.json.tmp");
        fs::write(&temporary, serialized)
            .map_err(|error| format!("could not write {}: {error}", temporary.display()))?;
        if let Err(error) = fs::rename(&temporary, &output) {
            let _ = fs::remove_file(&temporary);
            return Err(format!("could not replace {}: {error}", output.display()));
        }
        Ok(())
    }

    fn update_sourcemap(&mut self, tree: StudioNode) -> Result<(), String> {
        if tree.name != "game" || tree.class_name != "DataModel" {
            return Err("Studio sourcemap root must be game (DataModel)".into());
        }
        self.write_sourcemap(&tree)?;
        self.studio_tree = Some(tree);
        Ok(())
    }

    fn emit(&mut self, c: Change) {
        self.seq += 1;
        let seq = self.seq;
        self.outbox.push((seq, c));
        if self.outbox.len() > 5000 {
            self.outbox.drain(0..1000);
        }
    }

    /// Reload the native Rice manifest and route settings atomically.
    fn reload(&mut self) -> Result<(), String> {
        let text = fs::read_to_string(&self.project_file).map_err(|e| e.to_string())?;
        let project: RiceProject = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        let m = buildMaps(&project, &self.root)?;
        self.routes = load_routes(&self.root);
        self.f2i = m.f2i;
        self.i2f = m.i2f;
        self.folders = m.folders;
        self.roots = m.roots;
        if let Some(tree) = self.studio_tree.as_ref() {
            self.write_sourcemap(tree)?;
        }
        Ok(())
    }

    fn sorted_entries(&self) -> Vec<(Vec<String>, PathBuf)> {
        let mut v: Vec<_> = self
            .i2f
            .iter()
            .map(|(a, b)| (a.clone(), b.clone()))
            .collect();
        v.sort();
        v
    }

    fn sorted_folders(&self) -> Vec<Vec<String>> {
        let mut v: Vec<_> = self.folders.iter().cloned().collect();
        v.sort_by(|a, b| a.len().cmp(&b.len()).then_with(|| a.cmp(b)));
        v
    }

    fn scan_inst(
        &mut self,
        ipath: &[String],
        file: &Path,
        out: &mut Vec<Change>,
        only_changed: bool,
    ) {
        let Some(src) = read_src(file) else { return };
        let h = hash(&src);
        if only_changed && self.known.get(ipath) == Some(&h) {
            return;
        }
        self.known.insert(ipath.to_vec(), h);
        out.push(change(
            "write",
            ipath.to_vec(),
            file_kind(file).as_str(),
            Some(src),
        ));
    }

    fn snapshot(&mut self) -> Vec<Change> {
        let _ = self.reload();
        self.known.clear();
        self.known_dirs.clear();
        let mut out = Vec::new();
        for f in self.sorted_folders() {
            self.known_dirs.insert(f.clone());
            out.push(change("mkdir", f, "folder", None));
        }
        for (inst, file) in self.sorted_entries() {
            self.scan_inst(&inst, &file, &mut out, false);
        }
        orderChanges(&mut out);
        out
    }

    fn on_project_changed(&mut self) {
        let old: HashSet<Vec<String>> = self.i2f.keys().cloned().collect();
        if self.reload().is_err() {
            return; // The project generator will write the complete file again.
        }
        let mut out = Vec::new();
        for inst in old {
            if !self.i2f.contains_key(&inst) && self.known.remove(&inst).is_some() {
                out.push(change("delete", inst, "module", None));
            }
        }
        for f in self.sorted_folders() {
            if self.known_dirs.insert(f.clone()) {
                out.push(change("mkdir", f, "folder", None));
            }
        }
        for (inst, file) in self.sorted_entries() {
            self.scan_inst(&inst, &file, &mut out, true);
        }
        orderChanges(&mut out);
        for c in out {
            self.emit(c);
        }
    }

    fn on_fs_path(&mut self, p: &Path) {
        let np = norm(p);
        if np == norm(&self.project_file)
            || np.file_name().and_then(|n| n.to_str()) == Some(CONFIG_FILE_NAME)
        {
            self.on_project_changed();
            return;
        }
        let mut out = Vec::new();
        if let Some(inst) = self.f2i.get(&np).cloned() {
            if np.is_file() {
                self.scan_inst(&inst, &np, &mut out, true);
            } else if self.known.remove(&inst).is_some() {
                out.push(change("delete", inst, "module", None));
            }
        } else if !p.exists() {
            // a directory (or a file we never mapped) disappeared: drop everything under it
            let gone: Vec<Vec<String>> = self
                .f2i
                .iter()
                .filter(|(f, _)| f.starts_with(&np))
                .map(|(_, i)| i.clone())
                .collect();
            for inst in gone {
                if self.known.remove(&inst).is_some() {
                    out.push(change("delete", inst, "module", None));
                }
            }
        }
        orderChanges(&mut out);
        for c in out {
            self.emit(c);
        }
    }

    // ── reverse routing: where does a Studio-created instance live on disk? ──

    /// (destination like "ServerScriptService", path below the Source folder)
    fn locate(&self, path: &[String]) -> Result<(String, Vec<String>), String> {
        let root = self
            .roots
            .iter()
            .filter(|r| path.starts_with(r))
            .max_by_key(|r| r.len())
            .ok_or("outside the synced Source folders")?;
        Ok((
            root[..root.len() - 1].join("/"),
            path[root.len()..].to_vec(),
        ))
    }

    /// Put the file under `src/<route>/` when the destination isn't the `*` route's.
    fn base_dir(
        &self,
        dest: &str,
        folders: &[String],
        use_prefix: bool,
    ) -> Result<PathBuf, String> {
        let mut dir = self.src.clone();
        if use_prefix && self.routes.get(DEFAULT_ROUTE).map(String::as_str) != Some(dest) {
            let route = self
                .routes
                .iter()
                .find(|(k, v)| k.as_str() != DEFAULT_ROUTE && v.as_str() == dest)
                .map(|(k, _)| k.clone())
                .ok_or("no Rice route targets this service (see rice.json)")?;
            dir.push(route);
        }
        for f in folders {
            dir = find_dir(&dir, f).unwrap_or_else(|| dir.join(lower_first(f)));
        }
        Ok(dir)
    }

    fn route_for_dest(&self, dest: &str) -> Option<String> {
        self.routes
            .iter()
            .find(|(name, route_dest)| {
                name.as_str() != DEFAULT_ROUTE && route_dest.as_str() == dest
            })
            .map(|(name, _)| name.clone())
    }

    fn new_file_path(&self, path: &[String], kind: Kind) -> Result<PathBuf, String> {
        let (dest, rest) = self.locate(path)?;
        let (name, folders) = rest
            .split_last()
            .ok_or("cannot write the Source folder itself")?;
        if folders.first().map(String::as_str) == Some(STARTUP_FOLDER_NAME) {
            return Err("Startup scripts are managed through rice.json".into());
        }
        if name.contains('@') || GENERIC_NAMES.contains(&name.to_lowercase().as_str()) {
            return Err(format!(
                "`{name}` would be renamed or re-routed by Rice (generic name or contains @)"
            ));
        }
        let route = if self.routes.get(DEFAULT_ROUTE).map(String::as_str) == Some(dest.as_str()) {
            None
        } else {
            Some(
                self.route_for_dest(&dest)
                    .ok_or("no Rice route targets this service (see rice.json)")?,
            )
        };
        let dir = self.base_dir(&dest, folders, false)?;
        let script_name = match kind {
            Kind::Module => name.to_string(),
            Kind::Server => format!("{name}.server"),
            Kind::Client => format!("{name}.client"),
        };
        let file = match route {
            Some(route) => format!("{script_name}@{route}.luau"),
            None => format!("{script_name}.luau"),
        };
        Ok(dir.join(file))
    }
}

// ───────────────────────── Studio -> disk ─────────────────────────

fn apply_push(st: &mut State, ch: &Change) -> Result<(), String> {
    if ch.path.is_empty()
        || ch
            .path
            .iter()
            .any(|s| s.is_empty() || s == "." || s == ".." || s.contains(['/', '\\']))
    {
        return Err("invalid instance path".into());
    }

    match ch.op.as_str() {
        "write" => {
            let src = ch.source.clone().unwrap_or_default();
            let file = match st.i2f.get(&ch.path) {
                Some(f) => f.clone(),
                None => {
                    let kind = Kind::parse(&ch.kind).ok_or("bad kind")?;
                    let target = st.new_file_path(&ch.path, kind)?;
                    if target.exists() {
                        return Err(format!("{} already exists", target.display()));
                    }
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                    }
                    let n = norm(&target);
                    if st.f2i.contains_key(&n) {
                        return Err("file is already mapped to another instance".into());
                    }
                    st.f2i.insert(n.clone(), ch.path.clone());
                    st.i2f.insert(ch.path.clone(), n.clone());
                    n
                }
            };
            // Record the hash BEFORE writing so the watcher ignores our own echo.
            st.known.insert(ch.path.clone(), hash(&src));
            fs::write(&file, src).map_err(|e| e.to_string())?;
        }
        "mkdir" => {
            if st.folders.contains(&ch.path) {
                return Ok(());
            }
            // Directories are created lazily when a script is written into them; empty
            // Empty directories are not represented in Rice's project tree.
            st.locate(&ch.path)?;
            st.folders.insert(ch.path.clone());
            st.known_dirs.insert(ch.path.clone());
        }
        "delete" => {
            if ch.kind == "folder" {
                // Files go through their own delete ops; only an empty directory is removed here.
                if let Ok((dest, rest)) = st.locate(&ch.path) {
                    if !rest.is_empty() {
                        for use_prefix in [false, true] {
                            if let Ok(dir) = st.base_dir(&dest, &rest, use_prefix) {
                                let _ = fs::remove_dir(dir); // only succeeds if empty
                            }
                        }
                    }
                }
                st.folders.remove(&ch.path);
                st.known_dirs.remove(&ch.path);
            } else if let Some(f) = st.i2f.remove(&ch.path) {
                st.f2i.remove(&f);
                st.known.remove(&ch.path);
                let _ = fs::remove_file(&f);
            }
        }
        other => return Err(format!("unknown op {other}")),
    }
    Ok(())
}

// ───────────────────────── HTTP ─────────────────────────

type Resp = Response<Cursor<Vec<u8>>>;

fn json_resp<T: Serialize>(v: &T) -> Resp {
    let body = serde_json::to_vec(v).unwrap_or_else(|_| b"{}".to_vec());
    Response::from_data(body)
        .with_header(Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap())
}

fn handle(mut req: Request, sh: &Shared) {
    let url = req.url().to_string();
    let (route, query) = url.split_once('?').unwrap_or((url.as_str(), ""));
    let method = req.method().clone();

    let resp: Resp = match (&method, route) {
        (&Method::Get, "/snapshot") => {
            let mut st = sh.state.lock().unwrap();
            let changes = st.snapshot();
            json_resp(&serde_json::json!({
                "name": sh.name,
                "seq": st.seq,
                "mounts": st.roots,
                "changes": changes,
            }))
        }
        (&Method::Get, "/poll") => {
            let since: u64 = query
                .split('&')
                .find_map(|kv| kv.strip_prefix("since="))
                .and_then(|v| v.parse().ok())
                .unwrap_or(0);
            let st = sh.state.lock().unwrap();
            let (st, _) = sh
                .cv
                .wait_timeout_while(st, Duration::from_secs(15), |s| s.seq <= since)
                .unwrap();
            let changes: Vec<&Change> = st
                .outbox
                .iter()
                .filter(|(s, _)| *s > since)
                .map(|(_, c)| c)
                .collect();
            json_resp(&serde_json::json!({ "seq": st.seq, "mounts": st.roots, "changes": changes }))
        }
        (&Method::Post, "/push") => {
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);

            #[derive(Deserialize)]
            struct Push {
                changes: Vec<Change>,
            }

            match serde_json::from_str::<Push>(&body) {
                Ok(p) => {
                    let mut st = sh.state.lock().unwrap();
                    let mut errors = Vec::new();
                    for c in &p.changes {
                        if let Err(e) = apply_push(&mut st, c) {
                            errors.push(format!("{}: {e}", c.path.join("/")));
                        }
                    }
                    json_resp(&serde_json::json!({ "ok": errors.is_empty(), "errors": errors }))
                }
                Err(e) => json_resp(&serde_json::json!({ "ok": false, "errors": [e.to_string()] })),
            }
        }
        (&Method::Post, "/sourcemap") => {
            let mut body = String::new();
            #[derive(Deserialize)]
            struct SourcemapSnapshot {
                tree: StudioNode,
            }

            match req.as_reader().read_to_string(&mut body) {
                Ok(_) => match serde_json::from_str::<SourcemapSnapshot>(&body) {
                    Ok(snapshot) => {
                        let mut state = sh.state.lock().unwrap();
                        match state.update_sourcemap(snapshot.tree) {
                            Ok(()) => json_resp(&serde_json::json!({ "ok": true })),
                            Err(error) => {
                                json_resp(&serde_json::json!({ "ok": false, "errors": [error] }))
                            }
                        }
                    }
                    Err(error) => json_resp(
                        &serde_json::json!({ "ok": false, "errors": [error.to_string()] }),
                    ),
                },
                Err(error) => json_resp(&serde_json::json!({
                    "ok": false,
                    "errors": [format!("could not read sourcemap request: {error}")]
                })),
            }
        }
        _ => Response::from_data(b"not found".to_vec()).with_status_code(404),
    };

    let _ = req.respond(resp);
}

// ───────────────────────── main ─────────────────────────

pub fn run(
    project: PathBuf,
    port: u16,
    ready: std::sync::mpsc::Sender<Result<(), String>>,
) -> Result<(), String> {
    let project_file = project.canonicalize().map_err(|error| {
        format!(
            "{} not found; generate the project file first: {error}",
            project.display()
        )
    })?;
    let root = project_file
        .parent()
        .ok_or_else(|| "project file has no parent directory".to_string())?
        .to_path_buf();
    let src = norm(&root.join("src"));

    let text = fs::read_to_string(&project_file)
        .map_err(|error| format!("cannot read project file: {error}"))?;
    let project: RiceProject = serde_json::from_str(&text)
        .map_err(|error| format!("invalid Rice project manifest: {error}"))?;
    let name = project.name.clone();

    let mut state = State {
        root: root.clone(),
        project_file: project_file.clone(),
        src: src.clone(),
        routes: load_routes(&root),
        f2i: HashMap::new(),
        i2f: HashMap::new(),
        folders: HashSet::new(),
        roots: Vec::new(),
        known: HashMap::new(),
        known_dirs: HashSet::new(),
        studio_tree: None,
        outbox: Vec::new(),
        seq: 0,
    };
    state
        .reload()
        .map_err(|error| format!("could not load Rice project manifest: {error}"))?;
    if state.roots.is_empty() {
        return Err("Rice project manifest has no sync mounts".to_string());
    }
    for r in &state.roots {
        println!("synced root: {}", r.join("."));
    }
    println!("{} mapped script(s)", state.i2f.len());

    let shared = Arc::new(Shared {
        state: Mutex::new(state),
        cv: Condvar::new(),
        name,
    });

    // filesystem watcher (disk -> Studio)
    let sh2 = shared.clone();
    let mut debouncer = new_debouncer(
        Duration::from_millis(250),
        move |res: DebounceEventResult| {
            if let Ok(events) = res {
                let mut st = sh2.state.lock().unwrap();
                // project file first, so new files are mapped before their own events are handled
                let (proj, rest): (Vec<_>, Vec<_>) = events.iter().partition(|e| {
                    let n = norm(&e.path);
                    n == st.project_file
                        || n.file_name().and_then(|f| f.to_str()) == Some(CONFIG_FILE_NAME)
                });
                for e in proj.into_iter().chain(rest) {
                    st.on_fs_path(&e.path);
                }
                drop(st);
                sh2.cv.notify_all();
            }
        },
    )
    .map_err(|error| format!("failed to create filesystem watcher: {error}"))?;
    debouncer
        .watcher()
        .watch(&src, RecursiveMode::Recursive)
        .map_err(|error| format!("failed to watch src/: {error}"))?;
    debouncer
        .watcher()
        .watch(&root, RecursiveMode::NonRecursive)
        .map_err(|error| format!("failed to watch project root: {error}"))?;

    // HTTP server (Studio plugin talks to this)
    let server = Arc::new(
        Server::http(("127.0.0.1", port))
            .map_err(|error| format!("cannot bind sync server to 127.0.0.1:{port}: {error}"))?,
    );
    println!("Rice Studio sync listening on http://127.0.0.1:{port}");
    let _ = ready.send(Ok(()));

    let mut workers = Vec::new();
    for _ in 0..4 {
        let s = server.clone();
        let sh = shared.clone();
        workers.push(thread::spawn(move || {
            for req in s.incoming_requests() {
                handle(req, &sh);
            }
        }));
    }
    for w in workers {
        w.join()
            .map_err(|_| "sync server worker panicked".to_string())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_loads_configured_routes_from_rice_config() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-sync-config-{}-{unique_id}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        fs::write(
            root.join(CONFIG_FILE_NAME),
            r#"{ "routes": { "server": "ServerStorage" } }"#,
        )
        .unwrap();

        assert_eq!(
            load_routes(&root).get("server").map(String::as_str),
            Some("ServerStorage")
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn studio_sourcemap_keeps_the_full_tree_and_adds_rice_source_paths() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-sync-sourcemap-{}-{unique_id}",
            std::process::id()
        ));
        let source = root.join("src").join("functions").join("Test@server.luau");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "return true").unwrap();

        let script_path = vec![
            "ServerScriptService".into(),
            SOURCE_FOLDER_NAME.into(),
            "Functions".into(),
            "Test".into(),
        ];
        let mut state = State {
            root: root.clone(),
            project_file: root.join("rice.project.json"),
            src: root.join("src"),
            routes: BTreeMap::new(),
            f2i: HashMap::new(),
            i2f: HashMap::from([(script_path.clone(), source)]),
            folders: HashSet::new(),
            roots: Vec::new(),
            known: HashMap::new(),
            known_dirs: HashSet::new(),
            studio_tree: None,
            outbox: Vec::new(),
            seq: 0,
        };
        let tree = StudioNode {
            name: "game".into(),
            class_name: "DataModel".into(),
            children: vec![
                StudioNode {
                    name: "ServerScriptService".into(),
                    class_name: "ServerScriptService".into(),
                    children: vec![StudioNode {
                        name: SOURCE_FOLDER_NAME.into(),
                        class_name: "Folder".into(),
                        children: vec![StudioNode {
                            name: "Functions".into(),
                            class_name: "Folder".into(),
                            children: vec![StudioNode {
                                name: "Test".into(),
                                class_name: "ModuleScript".into(),
                                children: Vec::new(),
                            }],
                        }],
                    }],
                },
                StudioNode {
                    name: "Workspace".into(),
                    class_name: "Workspace".into(),
                    children: vec![StudioNode {
                        name: "Baseplate".into(),
                        class_name: "Part".into(),
                        children: Vec::new(),
                    }],
                },
            ],
        };

        state.update_sourcemap(tree.clone()).unwrap();
        state.update_sourcemap(tree).unwrap();

        let json: Value =
            serde_json::from_slice(&fs::read(root.join("sourcemap.json")).unwrap()).unwrap();
        assert_eq!(
            json["children"][0]["children"][0]["children"][0]["children"][0]["filePaths"][0],
            "src/functions/Test@server.luau"
        );
        assert_eq!(json["children"][1]["children"][0]["name"], "Baseplate");
        assert_eq!(json["children"][1]["children"][0]["className"], "Part");

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_manifest_maps_scripts_under_its_mount() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-sync-manifest-{}-{unique_id}",
            std::process::id()
        ));
        let source = root.join("src").join("features").join("Combat.server.luau");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "print('ready')").unwrap();

        let project = RiceProject {
            format_version: 1,
            name: "test".to_string(),
            mounts: vec![crate::SourceTree::ProjectMount {
                at: vec!["ReplicatedStorage".into(), SOURCE_FOLDER_NAME.into()],
                entries: vec![ProjectEntry::Folder {
                    name: "Features".into(),
                    children: vec![ProjectEntry::Script {
                        name: "Combat".into(),
                        class: ScriptClass::Server,
                        source: "src/features/Combat.server.luau".into(),
                        children: Vec::new(),
                    }],
                }],
            }],
        };
        let maps = buildMaps(&project, &root).unwrap();
        assert_eq!(
            maps.i2f.get(&vec![
                "ReplicatedStorage".into(),
                SOURCE_FOLDER_NAME.into(),
                "Features".into(),
                "Combat".into(),
            ]),
            Some(&norm(&source))
        );
        assert!(maps.folders.contains(&vec![
            "ReplicatedStorage".into(),
            SOURCE_FOLDER_NAME.into(),
            "Features".into(),
        ]));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn package_mounts_map_lua_modules_without_enabling_studio_writeback() {
        let unique_id = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-sync-package-map-{}-{unique_id}",
            std::process::id()
        ));
        let source = root.join("Packages").join("Networking.lua");
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::write(&source, "return {}").unwrap();

        let project = RiceProject {
            format_version: 1,
            name: "test".to_string(),
            mounts: vec![crate::SourceTree::ProjectMount {
                at: vec!["ReplicatedStorage".into(), "Packages".into()],
                entries: vec![ProjectEntry::Script {
                    name: "Networking".into(),
                    class: ScriptClass::Module,
                    source: "Packages/Networking.lua".into(),
                    children: Vec::new(),
                }],
            }],
        };
        let maps = buildMaps(&project, &root).unwrap();
        assert!(maps.roots.is_empty());
        assert_eq!(
            maps.i2f.get(&vec![
                "ReplicatedStorage".into(),
                "Packages".into(),
                "Networking".into()
            ]),
            Some(&norm(&source))
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn native_manifest_rejects_source_path_traversal() {
        let root = std::env::temp_dir();
        let project = RiceProject {
            format_version: 1,
            name: "test".to_string(),
            mounts: vec![crate::SourceTree::ProjectMount {
                at: vec!["ReplicatedStorage".into(), SOURCE_FOLDER_NAME.into()],
                entries: vec![ProjectEntry::Script {
                    name: "Escape".into(),
                    class: ScriptClass::Module,
                    source: "../outside.luau".into(),
                    children: Vec::new(),
                }],
            }],
        };
        assert!(buildMaps(&project, &root).is_err());
    }

    #[test]
    fn snapshot_changes_create_script_parents_before_their_children() {
        let parentScript = change(
            "write",
            vec![
                "ReplicatedStorage".into(),
                "Source".into(),
                "Package".into(),
            ],
            "module",
            Some(String::new()),
        );
        let childFolder = change(
            "mkdir",
            vec![
                "ReplicatedStorage".into(),
                "Source".into(),
                "Package".into(),
                "Helpers".into(),
            ],
            "folder",
            None,
        );
        let mut changes = vec![childFolder, parentScript];

        orderChanges(&mut changes);

        assert_eq!(changes[0].op, "write");
        assert_eq!(changes[1].op, "mkdir");
    }

    #[test]
    fn route_tags_do_not_change_script_class() {
        assert!(file_kind(Path::new("test@server.luau")) == Kind::Module);
        assert!(file_kind(Path::new("test@client.luau")) == Kind::Module);
        assert!(file_kind(Path::new("test.server.luau")) == Kind::Server);
        assert!(file_kind(Path::new("test.client.luau")) == Kind::Client);
        assert!(file_kind(Path::new("test.server@server.luau")) == Kind::Server);
    }

    #[test]
    fn studio_scripts_use_route_tags_in_the_matching_source_folder() {
        let src = PathBuf::from("project").join("src");
        let state = State {
            root: PathBuf::from("project"),
            project_file: PathBuf::from("project").join("rice.project.json"),
            src: src.clone(),
            routes: BTreeMap::from([
                (DEFAULT_ROUTE.to_string(), "ReplicatedStorage".to_string()),
                ("server".to_string(), "ServerScriptService".to_string()),
                (
                    "client".to_string(),
                    "StarterPlayer/StarterPlayerScripts".to_string(),
                ),
            ]),
            f2i: HashMap::new(),
            i2f: HashMap::new(),
            folders: HashSet::new(),
            roots: vec![vec![
                "ServerScriptService".into(),
                SOURCE_FOLDER_NAME.into(),
            ]],
            known: HashMap::new(),
            known_dirs: HashSet::new(),
            studio_tree: None,
            outbox: Vec::new(),
            seq: 0,
        };

        assert_eq!(
            state
                .new_file_path(
                    &[
                        "ServerScriptService".into(),
                        SOURCE_FOLDER_NAME.into(),
                        "Functions".into(),
                        "Combat".into(),
                    ],
                    Kind::Module,
                )
                .unwrap(),
            src.join("functions").join("Combat@server.luau")
        );
        assert_eq!(
            state
                .new_file_path(
                    &[
                        "ServerScriptService".into(),
                        SOURCE_FOLDER_NAME.into(),
                        "Functions".into(),
                        "CombatScript".into(),
                    ],
                    Kind::Server,
                )
                .unwrap(),
            src.join("functions")
                .join("CombatScript.server@server.luau")
        );
    }
}
