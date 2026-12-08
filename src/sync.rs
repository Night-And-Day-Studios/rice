use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex;
use uuid::Uuid;

use crate::config::Config;
use crate::routing::{validate_segments, DataPath, FileKind, FileMapping, PathRegistry};

const MAX_SNAPSHOT_CHUNKS: usize = 100_000;
const MAX_QUEUED_OPERATIONS: usize = 4_096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Origin {
    Studio,
    FileSystem,
}

#[derive(Clone, Debug)]
struct HashRecord {
    digest: Option<String>,
    origin: Origin,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceSnapshot {
    pub id: String,
    pub path: Vec<String>,
    pub class_name: String,
    #[serde(default)]
    pub properties: BTreeMap<String, Value>,
    #[serde(default)]
    pub source: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum StudioOperation {
    Upsert { instance: InstanceSnapshot },
    Delete { id: String, path: Vec<String> },
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectRequest {
    pub plugin_id: String,
    pub chunks: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectResponse {
    pub session_id: String,
    pub chunk_size: usize,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SnapshotChunk {
    pub session_id: String,
    pub index: usize,
    pub instances: Vec<InstanceSnapshot>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReadyRequest {
    pub session_id: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StudioBatch {
    pub session_id: String,
    pub plugin_id: String,
    pub revision: u64,
    pub changes: Vec<StudioOperation>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum DiskOperation {
    Upsert {
        path: Vec<String>,
        class_name: String,
        #[serde(default)]
        properties: BTreeMap<String, Value>,
        #[serde(skip_serializing_if = "Option::is_none")]
        source: Option<String>,
    },
    Delete {
        path: Vec<String>,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuedOperation {
    pub cursor: u64,
    pub operation: DiskOperation,
    pub expected: Option<InstanceSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PollResponse {
    pub session_id: String,
    pub cursor: u64,
    pub reset: bool,
    pub operations: Vec<QueuedOperation>,
}

#[derive(Default)]
struct Core {
    registry: PathRegistry,
    session_id: Option<String>,
    plugin_id: Option<String>,
    ready: bool,
    expected_chunks: usize,
    snapshot_chunks: BTreeMap<usize, Vec<InstanceSnapshot>>,
    last_plugin_revision: u64,
    next_cursor: u64,
    expired_before: u64,
    commands: VecDeque<QueuedOperation>,
    studio_by_id: HashMap<String, InstanceSnapshot>,
    hashes: HashMap<PathBuf, HashRecord>,
}

pub struct SyncEngine {
    config: Config,
    core: Mutex<Core>,
}

impl SyncEngine {
    pub fn new(config: Config) -> Result<Self> {
        let registry = PathRegistry::scan(&config)?;
        Ok(Self {
            config,
            core: Mutex::new(Core {
                registry,
                ..Core::default()
            }),
        })
    }

    pub async fn begin_connect(&self, request: ConnectRequest) -> Result<ConnectResponse> {
        if request.plugin_id.is_empty() || request.plugin_id.len() > 128 {
            bail!("pluginId must contain between 1 and 128 characters");
        }
        if request.chunks > MAX_SNAPSHOT_CHUNKS {
            bail!("snapshot contains too many chunks");
        }

        let session_id = Uuid::new_v4().to_string();
        let mut core = self.core.lock().await;
        core.session_id = Some(session_id.clone());
        core.plugin_id = Some(request.plugin_id);
        core.ready = false;
        core.expected_chunks = request.chunks;
        core.snapshot_chunks.clear();
        core.last_plugin_revision = 0;
        core.next_cursor = 0;
        core.expired_before = 0;
        core.commands.clear();

        Ok(ConnectResponse {
            session_id,
            chunk_size: 40,
        })
    }

    pub async fn add_snapshot_chunk(&self, chunk: SnapshotChunk) -> Result<()> {
        let mut core = self.core.lock().await;
        require_session(&core, &chunk.session_id)?;
        if chunk.index >= core.expected_chunks {
            bail!("snapshot chunk index is outside the announced range");
        }
        if core.snapshot_chunks.contains_key(&chunk.index) {
            bail!("duplicate snapshot chunk {}", chunk.index);
        }
        core.snapshot_chunks.insert(chunk.index, chunk.instances);
        Ok(())
    }

    pub async fn finish_snapshot(&self, request: ReadyRequest) -> Result<u64> {
        let mut core = self.core.lock().await;
        require_session(&core, &request.session_id)?;
        if core.snapshot_chunks.len() != core.expected_chunks {
            bail!(
                "incomplete Studio snapshot: received {} of {} chunks",
                core.snapshot_chunks.len(),
                core.expected_chunks
            );
        }

        let mut instances = Vec::new();
        for (_, chunk) in std::mem::take(&mut core.snapshot_chunks) {
            instances.extend(chunk);
        }
        validate_snapshot(&instances)?;

        let present_paths = instances
            .iter()
            .map(|instance| DataPath(instance.path.clone()))
            .collect::<HashSet<_>>();
        let children = child_paths(&present_paths);

        let existing_mappings = core.registry.files.values().cloned().collect::<Vec<_>>();
        for mapping in existing_mappings {
            if !present_paths.contains(&mapping.data_path) {
                remove_mapping_files(&mut core, &mapping)?;
                core.registry.files.remove(&mapping.data_path);
            }
        }

        core.studio_by_id = instances
            .iter()
            .cloned()
            .map(|instance| (instance.id.clone(), instance))
            .collect();
        instances.sort_by(|left, right| {
            left.path
                .len()
                .cmp(&right.path.len())
                .then_with(|| left.path.cmp(&right.path))
        });
        for instance in &instances {
            write_studio_instance(&self.config, &mut core, instance, &children)?;
        }

        core.last_plugin_revision = 0;
        core.next_cursor = 0;
        core.expired_before = 0;
        core.commands.clear();
        core.ready = true;
        Ok(0)
    }

    pub async fn apply_studio_batch(&self, batch: StudioBatch) -> Result<()> {
        let mut core = self.core.lock().await;
        require_session(&core, &batch.session_id)?;
        if !core.ready {
            bail!("Studio snapshot handshake is not complete");
        }
        if core.plugin_id.as_deref() != Some(&batch.plugin_id) {
            bail!("pluginId does not match the active Studio session");
        }
        if batch.revision <= core.last_plugin_revision {
            return Ok(());
        }

        let mut all_paths = core
            .studio_by_id
            .values()
            .map(|instance| DataPath(instance.path.clone()))
            .collect::<HashSet<_>>();
        for change in &batch.changes {
            if let StudioOperation::Upsert { instance } = change {
                all_paths.insert(checked_path(&instance.path)?);
            }
        }
        let children = child_paths(&all_paths);
        let mut changed_paths = Vec::new();

        for change in batch.changes {
            match change {
                StudioOperation::Upsert { instance } => {
                    validate_instance(&instance)?;
                    if let Some(previous) = core.studio_by_id.get(&instance.id).cloned() {
                        if previous.path != instance.path {
                            changed_paths.push(checked_path(&previous.path)?);
                            invalidate_pending(&mut core, &previous.path);
                            remove_instance_disk(&mut core, &previous)?;
                            core.studio_by_id.remove(&instance.id);
                        }
                    }
                    invalidate_pending(&mut core, &instance.path);
                    if let Some(existing_id) = core
                        .studio_by_id
                        .iter()
                        .find(|(_, existing)| existing.path == instance.path)
                        .map(|(id, _)| id.clone())
                    {
                        if existing_id != instance.id {
                            if let Some(existing) = core.studio_by_id.remove(&existing_id) {
                                remove_instance_disk(&mut core, &existing)?;
                            }
                        }
                    }
                    core.studio_by_id
                        .insert(instance.id.clone(), instance.clone());
                    write_studio_instance(&self.config, &mut core, &instance, &children)?;
                    changed_paths.push(checked_path(&instance.path)?);
                }
                StudioOperation::Delete { id, path } => {
                    let path = checked_path(&path)?;
                    invalidate_pending(&mut core, &path.0);
                    if let Some(previous) = core.studio_by_id.remove(&id) {
                        remove_instance_disk(&mut core, &previous)?;
                    } else if let Some(mapping) = core.registry.files.get(&path).cloned() {
                        remove_mapping_files(&mut core, &mapping)?;
                        core.registry.files.remove(&path);
                    }
                    changed_paths.push(path);
                }
            }
        }
        rewrite_affected_models(&mut core, &changed_paths)?;
        core.last_plugin_revision = batch.revision;
        Ok(())
    }

    pub async fn poll(&self, session_id: &str, cursor: u64) -> Result<PollResponse> {
        let core = self.core.lock().await;
        require_session(&core, session_id)?;
        if !core.ready {
            bail!("Studio snapshot handshake is not complete");
        }
        let reset = cursor < core.expired_before;
        let operations = if reset {
            Vec::new()
        } else {
            core.commands
                .iter()
                .filter(|message| message.cursor > cursor)
                .take(256)
                .cloned()
                .collect()
        };
        let latest_cursor = operations
            .last()
            .map(|operation| operation.cursor)
            .unwrap_or(cursor);
        Ok(PollResponse {
            session_id: session_id.to_owned(),
            cursor: latest_cursor,
            reset,
            operations,
        })
    }

    pub async fn on_fs_path(&self, event_path: &Path) -> Result<()> {
        let path = absolute_path(&self.config.root, event_path);
        if !path.starts_with(&self.config.root) || ignored_path(&self.config.root, &path) {
            return Ok(());
        }
        if path.is_dir() {
            return Ok(());
        }

        let mut core = self.core.lock().await;
        if !core.ready {
            return Ok(());
        }
        let current_hash = hash_if_file(&path)?;
        if let Some(record) = core.hashes.get(&path) {
            if record.digest == current_hash {
                if record.origin == Origin::Studio {
                    tracing::trace!(
                        "suppressing Rice-originated filesystem echo for {}",
                        path.display()
                    );
                }
                return Ok(());
            }
        }
        core.hashes.insert(
            path.clone(),
            HashRecord {
                digest: current_hash,
                origin: Origin::FileSystem,
            },
        );

        let old_registry = core.registry.clone();
        let new_registry = PathRegistry::scan(&self.config)?;
        core.registry = new_registry;

        if !path.exists() {
            if let Some(owner) = find_sidecar_owner(&old_registry, &path).cloned() {
                for operation in load_disk_operations(&owner)? {
                    enqueue(&mut core, operation);
                }
                return Ok(());
            }
            if let Some(mapping) = old_registry.find_disk_path(&path).cloned() {
                if mapping.kind == FileKind::Metadata {
                    enqueue(
                        &mut core,
                        DiskOperation::Upsert {
                            path: mapping.data_path.0.clone(),
                            class_name: "Folder".to_owned(),
                            properties: BTreeMap::new(),
                            source: None,
                        },
                    );
                    core.registry.files.remove(&mapping.data_path);
                    return Ok(());
                }
                enqueue(
                    &mut core,
                    DiskOperation::Delete {
                        path: mapping.data_path.0.clone(),
                    },
                );
                return Ok(());
            }
            let removed = old_registry
                .files
                .values()
                .filter(|mapping| mapping.disk_path.starts_with(&path))
                .map(|mapping| mapping.data_path.clone())
                .collect::<Vec<_>>();
            for data_path in removed {
                enqueue(&mut core, DiskOperation::Delete { path: data_path.0 });
            }
            return Ok(());
        }

        if self
            .config
            .project
            .rojo_project
            .as_ref()
            .is_some_and(|project| project == &path)
        {
            let mappings = core.registry.files.values().cloned().collect::<Vec<_>>();
            for mapping in mappings {
                for operation in load_disk_operations(&mapping)? {
                    enqueue(&mut core, operation);
                }
            }
            return Ok(());
        }

        let mapping = core
            .registry
            .find_disk_path(&path)
            .cloned()
            .or_else(|| find_sidecar_owner(&core.registry, &path).cloned())
            .or_else(|| old_registry.find_disk_path(&path).cloned());
        if let Some(mapping) = mapping {
            for operation in load_disk_operations(&mapping)? {
                enqueue(&mut core, operation);
            }
        }
        Ok(())
    }
}

fn require_session(core: &Core, session_id: &str) -> Result<()> {
    if core.session_id.as_deref() != Some(session_id) {
        bail!("unknown or expired sync session");
    }
    Ok(())
}

fn validate_snapshot(instances: &[InstanceSnapshot]) -> Result<()> {
    let mut ids = HashSet::new();
    let mut paths = HashSet::new();
    for instance in instances {
        validate_instance(instance)?;
        if !ids.insert(instance.id.clone()) {
            bail!("duplicate Studio instance id {}", instance.id);
        }
        if !paths.insert(checked_path(&instance.path)?) {
            bail!("multiple Studio instances have the same DataModel path");
        }
    }
    Ok(())
}

fn validate_instance(instance: &InstanceSnapshot) -> Result<()> {
    if instance.id.is_empty() || instance.id.len() > 128 {
        bail!("Studio instance id must contain between 1 and 128 characters");
    }
    if instance.class_name.is_empty() || instance.class_name.len() > 128 {
        bail!("Studio className must contain between 1 and 128 characters");
    }
    checked_path(&instance.path)?;
    Ok(())
}

fn checked_path(path: &[String]) -> Result<DataPath> {
    if path.is_empty() {
        bail!("DataModel paths must contain at least one segment");
    }
    validate_segments(path)?;
    Ok(DataPath(path.to_vec()))
}

fn child_paths(paths: &HashSet<DataPath>) -> HashSet<DataPath> {
    let mut children = HashSet::new();
    for path in paths {
        for parent_len in 1..path.0.len() {
            children.insert(DataPath(path.0[..parent_len].to_vec()));
        }
    }
    children
}

fn model_json_ancestor(registry: &PathRegistry, data_path: &DataPath) -> Option<FileMapping> {
    (1..data_path.0.len()).rev().find_map(|length| {
        let ancestor = DataPath(data_path.0[..length].to_vec());
        registry
            .get(&ancestor)
            .filter(|mapping| mapping.kind == FileKind::ModelJson)
            .cloned()
    })
}

fn rewrite_affected_models(core: &mut Core, changed_paths: &[DataPath]) -> Result<()> {
    let mappings = core
        .registry
        .files
        .values()
        .filter(|mapping| mapping.kind == FileKind::ModelJson)
        .cloned()
        .collect::<Vec<_>>();
    for mapping in mappings {
        if !changed_paths
            .iter()
            .any(|path| mapping.data_path.is_prefix_of(path))
        {
            continue;
        }
        if let Some(instance) = core
            .studio_by_id
            .values()
            .find(|instance| instance.path == mapping.data_path.0)
            .cloned()
        {
            write_mapped_instance(core, &mapping, &instance)?;
        }
    }
    Ok(())
}

fn write_studio_instance(
    config: &Config,
    core: &mut Core,
    instance: &InstanceSnapshot,
    parents_with_children: &HashSet<DataPath>,
) -> Result<()> {
    let data_path = checked_path(&instance.path)?;
    if data_path.0.len() == 1 && core.registry.get(&data_path).is_none() {
        return Ok(());
    }
    if model_json_ancestor(&core.registry, &data_path).is_some() {
        return Ok(());
    }

    let has_children = parents_with_children.contains(&data_path);
    let target = choose_disk_path(
        config,
        &core.registry,
        &data_path,
        &instance.class_name,
        has_children,
    );
    if let Some(old) = core.registry.get(&data_path).cloned() {
        if old.kind != FileKind::BinaryModel {
            let old_extension_matches = class_matches_mapping(&instance.class_name, &old);
            if old_extension_matches {
                write_mapped_instance(core, &old, instance)?;
                return Ok(());
            }
            remove_mapping_files(core, &old)?;
            core.registry.files.remove(&data_path);
        } else {
            tracing::warn!(
                "live serialization of binary Rojo model {} is unavailable; retaining {}",
                data_path.display(),
                old.disk_path.display()
            );
            return Ok(());
        }
    }

    let (disk_path, kind) = target;
    let mapping = FileMapping {
        data_path: data_path.clone(),
        disk_path,
        class_name: instance.class_name.clone(),
        kind,
        routed: false,
    };
    write_mapped_instance(core, &mapping, instance)?;
    if has_children {
        if let Some(directory) = mapping.disk_path.parent() {
            core.registry.mounts.push(crate::routing::Mount {
                data_path: data_path.clone(),
                disk_root: directory.to_path_buf(),
                routed: false,
            });
        }
    }
    core.registry.files.insert(data_path, mapping);
    Ok(())
}

fn choose_disk_path(
    config: &Config,
    registry: &PathRegistry,
    data_path: &DataPath,
    class_name: &str,
    has_children: bool,
) -> (PathBuf, FileKind) {
    let name = data_path.0.last().expect("checked non-empty path");
    let parent_path = DataPath(data_path.0[..data_path.0.len() - 1].to_vec());
    let base = registry
        .resolve_disk_parent(&parent_path)
        .unwrap_or_else(|| {
            let mut path = config.root.join(&config.studio_to_disk.default_root);
            for segment in &parent_path.0 {
                path.push(segment);
            }
            path
        });

    match class_name {
        "Script" | "LocalScript" | "ModuleScript" => {
            let suffix = match class_name {
                "Script" => ".server.luau",
                "LocalScript" => ".client.luau",
                _ => ".luau",
            };
            if has_children {
                (
                    base.join(name).join(format!("init{suffix}")),
                    FileKind::Script,
                )
            } else {
                (base.join(format!("{name}{suffix}")), FileKind::Script)
            }
        }
        _ if has_children => (base.join(name).join("init.meta.json"), FileKind::Metadata),
        _ => (base.join(format!("{name}.model.json")), FileKind::ModelJson),
    }
}

fn class_matches_mapping(class_name: &str, mapping: &FileMapping) -> bool {
    match (&mapping.kind, class_name) {
        (FileKind::Script, "Script" | "LocalScript" | "ModuleScript") => true,
        (FileKind::ModelJson | FileKind::Metadata, _) => true,
        (FileKind::Text, "StringValue") => true,
        (FileKind::JsonModule, "ModuleScript") => true,
        (FileKind::Csv, "LocalizationTable") => true,
        (FileKind::BinaryModel, _) => true,
        _ => false,
    }
}

fn write_mapped_instance(
    core: &mut Core,
    mapping: &FileMapping,
    instance: &InstanceSnapshot,
) -> Result<()> {
    match mapping.kind {
        FileKind::Script => {
            if let Some(source) = &instance.source {
                write_tracked(core, &mapping.disk_path, source.as_bytes())?;
            }
            let meta_path = script_meta_path(&mapping.disk_path);
            write_meta_properties(core, &meta_path, &instance.properties)?;
        }
        FileKind::ModelJson => {
            let model = model_json_value(core, instance, false);
            write_tracked(
                core,
                &mapping.disk_path,
                &serde_json::to_vec_pretty(&model)?,
            )?;
        }
        FileKind::Metadata => {
            write_instance_metadata(
                core,
                &mapping.disk_path,
                &instance.class_name,
                &instance.properties,
            )?;
        }
        FileKind::Text => {
            let value = instance
                .properties
                .get("Value")
                .and_then(Value::as_str)
                .unwrap_or_default();
            write_tracked(core, &mapping.disk_path, value.as_bytes())?;
        }
        FileKind::JsonModule => {
            tracing::warn!(
                "Studio edits to generated JSON/TOML ModuleScript source cannot be losslessly written to {}; preserving the source file",
                mapping.disk_path.display()
            );
        }
        FileKind::Csv | FileKind::BinaryModel => {
            tracing::warn!(
                "live serialization for {} at {} is not supported",
                mapping.class_name,
                mapping.disk_path.display()
            );
        }
    }
    Ok(())
}

fn model_json_value(core: &Core, instance: &InstanceSnapshot, include_name: bool) -> Value {
    let path = DataPath(instance.path.clone());
    let mut children = core
        .studio_by_id
        .values()
        .filter(|child| {
            child.path.len() == path.0.len() + 1
                && path
                    .0
                    .iter()
                    .zip(&child.path)
                    .all(|(parent, child)| parent == child)
        })
        .cloned()
        .collect::<Vec<_>>();
    children.sort_by(|left, right| left.path.last().cmp(&right.path.last()));
    let child_values = children
        .iter()
        .map(|child| model_json_value(core, child, true))
        .collect::<Vec<_>>();

    let mut model = serde_json::Map::new();
    if include_name {
        model.insert(
            "Name".to_owned(),
            Value::String(instance.path.last().cloned().unwrap_or_default()),
        );
    }
    model.insert(
        "ClassName".to_owned(),
        Value::String(instance.class_name.clone()),
    );
    model.insert(
        "Properties".to_owned(),
        properties_for_rojo(&instance.properties),
    );
    if let Some(source) = &instance.source {
        model
            .get_mut("Properties")
            .and_then(Value::as_object_mut)
            .expect("properties map")
            .insert("Source".to_owned(), Value::String(source.clone()));
    }
    model.insert("Children".to_owned(), Value::Array(child_values));
    Value::Object(model)
}

fn properties_for_rojo(properties: &BTreeMap<String, Value>) -> Value {
    Value::Object(
        properties
            .iter()
            .map(|(name, value)| (name.clone(), to_rojo_property(value)))
            .collect(),
    )
}

fn to_rojo_property(value: &Value) -> Value {
    let Some(kind) = value.get("__riceType").and_then(Value::as_str) else {
        return value.clone();
    };
    match kind {
        "Vector2" => json!([value["x"], value["y"]]),
        "Vector3" => json!([value["x"], value["y"], value["z"]]),
        "Color3" => json!([value["r"], value["g"], value["b"]]),
        "UDim" => json!([value["scale"], value["offset"]]),
        "UDim2" => json!([
            value["xScale"],
            value["xOffset"],
            value["yScale"],
            value["yOffset"]
        ]),
        "CFrame" => value
            .get("components")
            .cloned()
            .unwrap_or_else(|| Value::Array(Vec::new())),
        "BrickColor" => json!({ "BrickColor": value["number"] }),
        "EnumItem" => json!({ "Enum": value["number"] }),
        _ => value.clone(),
    }
}

fn write_meta_properties(
    core: &mut Core,
    path: &Path,
    properties: &BTreeMap<String, Value>,
) -> Result<()> {
    let mut metadata = if path.is_file() {
        serde_json::from_slice::<Value>(&fs::read(path)?)
            .with_context(|| format!("parsing metadata {}", path.display()))?
    } else {
        json!({})
    };
    if !metadata.is_object() {
        bail!("metadata at {} must be a JSON object", path.display());
    }
    let object = metadata.as_object_mut().expect("metadata object");
    if properties.is_empty() {
        object.remove("properties");
    } else {
        object.insert("properties".to_owned(), properties_for_rojo(properties));
    }
    if object.is_empty() {
        if path.is_file() {
            fs::remove_file(path).with_context(|| format!("removing {}", path.display()))?;
            mark_studio_write(core, path)?;
        }
        return Ok(());
    }
    write_tracked(core, path, &serde_json::to_vec_pretty(&metadata)?)
}

fn write_instance_metadata(
    core: &mut Core,
    path: &Path,
    class_name: &str,
    properties: &BTreeMap<String, Value>,
) -> Result<()> {
    let mut metadata = if path.is_file() {
        serde_json::from_slice::<Value>(&fs::read(path)?)
            .with_context(|| format!("parsing metadata {}", path.display()))?
    } else {
        json!({})
    };
    if !metadata.is_object() {
        bail!("metadata at {} must be a JSON object", path.display());
    }
    let object = metadata.as_object_mut().expect("metadata object");
    object.insert("className".to_owned(), Value::String(class_name.to_owned()));
    if properties.is_empty() {
        object.remove("properties");
    } else {
        object.insert("properties".to_owned(), properties_for_rojo(properties));
    }
    write_tracked(core, path, &serde_json::to_vec_pretty(&metadata)?)
}

fn write_tracked(core: &mut Core, path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    fs::write(path, bytes).with_context(|| format!("writing {}", path.display()))?;
    mark_studio_write(core, path)
}

fn mark_studio_write(core: &mut Core, path: &Path) -> Result<()> {
    core.hashes.insert(
        path.to_path_buf(),
        HashRecord {
            digest: hash_if_file(path)?,
            origin: Origin::Studio,
        },
    );
    Ok(())
}

fn remove_mapping_files(core: &mut Core, mapping: &FileMapping) -> Result<()> {
    if mapping.disk_path.is_file() {
        fs::remove_file(&mapping.disk_path)
            .with_context(|| format!("removing {}", mapping.disk_path.display()))?;
    }
    mark_studio_write(core, &mapping.disk_path)?;
    if mapping.kind == FileKind::Script {
        let sidecar = script_meta_path(&mapping.disk_path);
        if sidecar.is_file() {
            fs::remove_file(&sidecar).with_context(|| format!("removing {}", sidecar.display()))?;
        }
        mark_studio_write(core, &sidecar)?;
    }
    Ok(())
}

fn remove_instance_disk(core: &mut Core, instance: &InstanceSnapshot) -> Result<()> {
    let path = checked_path(&instance.path)?;
    if let Some(mapping) = core.registry.files.remove(&path) {
        remove_mapping_files(core, &mapping)?;
    }
    core.registry.mounts.retain(|mount| mount.data_path != path);
    Ok(())
}

fn script_meta_path(script_path: &Path) -> PathBuf {
    let file_name = script_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut stem = file_name.to_owned();
    for suffix in [
        ".server.luau",
        ".client.luau",
        ".server.lua",
        ".client.lua",
        ".luau",
        ".lua",
    ] {
        if let Some(without_suffix) = stem.strip_suffix(suffix) {
            stem = without_suffix.to_owned();
            break;
        }
    }
    if stem == "init" {
        script_path.with_file_name("init.meta.json")
    } else {
        script_path.with_file_name(format!("{stem}.meta.json"))
    }
}

fn find_sidecar_owner<'a>(registry: &'a PathRegistry, sidecar: &Path) -> Option<&'a FileMapping> {
    registry.files.values().find(|mapping| {
        mapping.kind == FileKind::Script && script_meta_path(&mapping.disk_path) == sidecar
    })
}

fn load_disk_operations(mapping: &FileMapping) -> Result<Vec<DiskOperation>> {
    if !mapping.disk_path.is_file() {
        return Ok(Vec::new());
    }
    let path = mapping.data_path.0.clone();
    let properties = read_properties(mapping)?;

    if mapping.kind == FileKind::ModelJson {
        let model: Value = serde_json::from_slice(&fs::read(&mapping.disk_path)?)
            .with_context(|| format!("parsing model {}", mapping.disk_path.display()))?;
        let mut operations = Vec::new();
        append_model_operations(&model, &path, &mapping.class_name, &mut operations)?;
        return Ok(operations);
    }

    let (class_name, source) = match &mapping.kind {
        FileKind::Script => (
            script_class_from_path(&mapping.disk_path, &mapping.class_name),
            Some(
                fs::read_to_string(&mapping.disk_path)
                    .with_context(|| format!("reading {}", mapping.disk_path.display()))?,
            ),
        ),
        FileKind::Metadata => {
            let metadata: Value = serde_json::from_slice(&fs::read(&mapping.disk_path)?)
                .with_context(|| format!("parsing metadata {}", mapping.disk_path.display()))?;
            (
                metadata
                    .get("className")
                    .and_then(Value::as_str)
                    .unwrap_or(&mapping.class_name)
                    .to_owned(),
                None,
            )
        }
        FileKind::Text => ("StringValue".to_owned(), None),
        FileKind::JsonModule => {
            let extension = mapping
                .disk_path
                .extension()
                .and_then(|extension| extension.to_str())
                .unwrap_or_default();
            let value = if extension == "toml" {
                let text = fs::read_to_string(&mapping.disk_path)?;
                let value: toml::Value = toml::from_str(&text)
                    .with_context(|| format!("parsing TOML {}", mapping.disk_path.display()))?;
                serde_json::to_value(value)?
            } else {
                serde_json::from_slice(&fs::read(&mapping.disk_path)?).with_context(|| {
                    format!("parsing JSON module {}", mapping.disk_path.display())
                })?
            };
            (
                "ModuleScript".to_owned(),
                Some(format!("return {}", to_luau(&value)?)),
            )
        }
        FileKind::Csv => {
            bail!(
                "live Studio sync for CSV/LocalizationTable files is not supported: {}",
                mapping.disk_path.display()
            );
        }
        FileKind::BinaryModel => {
            bail!(
                "live Studio sync for binary/XML models is not supported; use `rice build`: {}",
                mapping.disk_path.display()
            );
        }
        FileKind::ModelJson => unreachable!("model files handled above"),
    };

    let mut properties = properties;
    if mapping.kind == FileKind::Text {
        properties.insert(
            "Value".to_owned(),
            Value::String(fs::read_to_string(&mapping.disk_path)?),
        );
    }

    Ok(vec![DiskOperation::Upsert {
        path,
        class_name,
        properties,
        source,
    }])
}

fn read_properties(mapping: &FileMapping) -> Result<BTreeMap<String, Value>> {
    let meta = match mapping.kind {
        FileKind::Script => script_meta_path(&mapping.disk_path),
        FileKind::Metadata => mapping.disk_path.clone(),
        _ => return Ok(BTreeMap::new()),
    };
    if !meta.is_file() {
        return Ok(BTreeMap::new());
    }
    let value: Value = serde_json::from_slice(&fs::read(&meta)?)
        .with_context(|| format!("parsing metadata {}", meta.display()))?;
    let properties = value
        .get("properties")
        .and_then(Value::as_object)
        .map(|properties| {
            properties
                .iter()
                .map(|(key, value)| {
                    (
                        key.clone(),
                        from_rojo_property(&mapping.class_name, key, value),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(properties)
}

fn append_model_operations(
    model: &Value,
    path: &[String],
    fallback_class: &str,
    operations: &mut Vec<DiskOperation>,
) -> Result<()> {
    let class_name = model
        .get("ClassName")
        .and_then(Value::as_str)
        .unwrap_or(fallback_class)
        .to_owned();
    let property_object = model.get("Properties").and_then(Value::as_object);
    let source = property_object
        .and_then(|properties| properties.get("Source"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let properties = property_object
        .map(|properties| {
            properties
                .iter()
                .filter(|(name, _)| name.as_str() != "Source")
                .map(|(name, value)| (name.clone(), from_rojo_property(&class_name, name, value)))
                .collect::<BTreeMap<_, _>>()
        })
        .unwrap_or_default();

    operations.push(DiskOperation::Upsert {
        path: path.to_vec(),
        class_name,
        properties,
        source,
    });

    if let Some(children) = model.get("Children").and_then(Value::as_array) {
        for child in children {
            let name = child
                .get("Name")
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("model.json child is missing its Name"))?;
            let child_path = DataPath(path.to_vec()).child(name.to_owned())?;
            append_model_operations(child, &child_path.0, "Folder", operations)?;
        }
    }
    Ok(())
}

fn from_rojo_property(class_name: &str, property_name: &str, value: &Value) -> Value {
    if let Some(object) = value.as_object() {
        if object.len() == 1 {
            let (kind, inner) = object.iter().next().expect("single-entry object");
            if matches!(
                kind.as_str(),
                "Vector2" | "Vector3" | "Color3" | "UDim" | "UDim2" | "CFrame"
            ) {
                return from_rojo_property(class_name, property_name, inner);
            }
            if matches!(
                kind.as_str(),
                "Bool" | "String" | "Float32" | "Float64" | "Int32" | "Int64" | "Content"
            ) {
                return inner.clone();
            }
        }
    }
    if let Some(number) = value
        .get("Enum")
        .and_then(Value::as_i64)
        .filter(|_| !enum_for_property(property_name).is_empty())
    {
        return json!({
            "__riceType": "EnumItem",
            "enum": enum_for_property(property_name),
            "number": number
        });
    }
    if let Some(name) = value.as_str() {
        let enum_name = enum_for_property(property_name);
        if !enum_name.is_empty() {
            return json!({
                "__riceType": "EnumItem",
                "enum": enum_name,
                "name": name
            });
        }
    }
    if let Some(number) = value.get("BrickColor").and_then(Value::as_i64) {
        return json!({
            "__riceType": "BrickColor",
            "number": number
        });
    }
    if let Some(values) = value.as_array() {
        match values.len() {
            2 if matches!(property_name, "Padding" | "CornerRadius") => {
                return json!({
                    "__riceType": "UDim",
                    "scale": values[0],
                    "offset": values[1]
                });
            }
            2 => {
                return json!({
                    "__riceType": "Vector2",
                    "x": values[0],
                    "y": values[1]
                });
            }
            3 if is_color_property(class_name, property_name) => {
                return json!({
                    "__riceType": "Color3",
                    "r": values[0],
                    "g": values[1],
                    "b": values[2]
                });
            }
            3 => {
                return json!({
                    "__riceType": "Vector3",
                    "x": values[0],
                    "y": values[1],
                    "z": values[2]
                });
            }
            4 => {
                return json!({
                    "__riceType": "UDim2",
                    "xScale": values[0],
                    "xOffset": values[1],
                    "yScale": values[2],
                    "yOffset": values[3]
                });
            }
            12 if property_name == "CFrame" => {
                return json!({
                    "__riceType": "CFrame",
                    "components": values
                });
            }
            _ => {}
        }
    }
    value.clone()
}

fn is_color_property(class_name: &str, property_name: &str) -> bool {
    matches!(
        property_name,
        "Color"
            | "Ambient"
            | "OutdoorAmbient"
            | "TextColor3"
            | "BackgroundColor3"
            | "BorderColor3"
            | "ImageColor3"
    ) || class_name == "Color3Value" && property_name == "Value"
}

fn enum_for_property(property_name: &str) -> &'static str {
    match property_name {
        "Material" => "Material",
        "Shape" => "PartType",
        "RunContext" => "RunContext",
        "TopSurface" | "BottomSurface" => "SurfaceType",
        "Font" => "Font",
        "ZIndexBehavior" => "ZIndexBehavior",
        "TextTruncate" => "TextTruncate",
        "TextXAlignment" => "TextXAlignment",
        "TextYAlignment" => "TextYAlignment",
        _ => "",
    }
}

fn script_class_from_path(path: &Path, fallback: &str) -> String {
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if file_name.ends_with(".server.luau") || file_name.ends_with(".server.lua") {
        "Script".to_owned()
    } else if file_name.ends_with(".client.luau") || file_name.ends_with(".client.lua") {
        "LocalScript".to_owned()
    } else if fallback == "Script" || fallback == "LocalScript" || fallback == "ModuleScript" {
        fallback.to_owned()
    } else {
        "ModuleScript".to_owned()
    }
}

fn to_luau(value: &Value) -> Result<String> {
    match value {
        Value::Null => Ok("nil".to_owned()),
        Value::Bool(value) => Ok(value.to_string()),
        Value::Number(value) => Ok(value.to_string()),
        Value::String(value) => Ok(serde_json::to_string(value)?),
        Value::Array(values) => Ok(format!(
            "{{{}}}",
            values
                .iter()
                .map(to_luau)
                .collect::<Result<Vec<_>>>()?
                .join(", ")
        )),
        Value::Object(values) => {
            let mut entries = values
                .iter()
                .map(|(key, value)| {
                    Ok(format!(
                        "[{}] = {}",
                        serde_json::to_string(key)?,
                        to_luau(value)?
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            entries.sort();
            Ok(format!("{{{}}}", entries.join(", ")))
        }
    }
}

fn enqueue(core: &mut Core, operation: DiskOperation) {
    core.next_cursor = core.next_cursor.saturating_add(1);
    let path = operation_path(&operation);
    let expected = core
        .studio_by_id
        .values()
        .find(|instance| instance.path == path)
        .cloned();
    core.commands.push_back(QueuedOperation {
        cursor: core.next_cursor,
        operation,
        expected,
    });
    while core.commands.len() > MAX_QUEUED_OPERATIONS {
        if let Some(expired) = core.commands.pop_front() {
            core.expired_before = expired.cursor;
        }
    }
}

fn operation_path(operation: &DiskOperation) -> &[String] {
    match operation {
        DiskOperation::Upsert { path, .. } | DiskOperation::Delete { path } => path,
    }
}

fn invalidate_pending(core: &mut Core, changed_path: &[String]) {
    let changed = DataPath(changed_path.to_vec());
    core.commands.retain(|queued| {
        let target = DataPath(operation_path(&queued.operation).to_vec());
        !changed.is_prefix_of(&target) && !target.is_prefix_of(&changed)
    });
}

fn hash_if_file(path: &Path) -> Result<Option<String>> {
    if !path.is_file() {
        return Ok(None);
    }
    let bytes = fs::read(path).with_context(|| format!("hashing {}", path.display()))?;
    let hash = Sha256::digest(bytes);
    Ok(Some(format!("{hash:x}")))
}

fn absolute_path(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}

fn ignored_path(root: &Path, path: &Path) -> bool {
    let relative = path.strip_prefix(root).unwrap_or(path);
    relative.components().any(|component| {
        matches!(
            component.as_os_str().to_str(),
            Some(".git" | ".rice" | "target" | "node_modules")
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn test_config(root: &Path) -> Config {
        Config {
            root: root.to_path_buf(),
            project: crate::config::ProjectConfig {
                name: "test".to_owned(),
                source: root.join("src"),
                rojo_project: None,
                default_destination: "ReplicatedStorage/Shared".to_owned(),
            },
            studio_to_disk: crate::config::StudioToDiskConfig {
                default_root: root.join("Studio"),
            },
            ..Config::default()
        }
    }

    #[tokio::test]
    async fn studio_snapshot_overwrites_disk_before_filesystem_sync_is_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        let script_path = source.join("Main.luau");
        fs::create_dir_all(script_path.parent().unwrap()).unwrap();
        fs::write(&script_path, "return 'stale disk'").unwrap();

        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![InstanceSnapshot {
                    id: "module-1".to_owned(),
                    path: vec![
                        "ReplicatedStorage".to_owned(),
                        "Shared".to_owned(),
                        "Main".to_owned(),
                    ],
                    class_name: "ModuleScript".to_owned(),
                    properties: BTreeMap::new(),
                    source: Some("return 'studio canonical'".to_owned()),
                }],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id,
            })
            .await
            .unwrap();

        assert_eq!(
            fs::read_to_string(script_path).unwrap(),
            "return 'studio canonical'"
        );
    }

    #[tokio::test]
    async fn studio_written_hash_is_suppressed_by_file_watcher() {
        let temp = tempfile::tempdir().unwrap();
        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![InstanceSnapshot {
                    id: "module-1".to_owned(),
                    path: vec![
                        "ReplicatedStorage".to_owned(),
                        "Shared".to_owned(),
                        "Main".to_owned(),
                    ],
                    class_name: "ModuleScript".to_owned(),
                    properties: BTreeMap::new(),
                    source: Some("return true".to_owned()),
                }],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id.clone(),
            })
            .await
            .unwrap();

        let disk_path = temp.path().join("src").join("Main.luau");
        engine.on_fs_path(&disk_path).await.unwrap();
        let poll = engine.poll(&connection.session_id, 0).await.unwrap();
        assert!(poll.operations.is_empty());
    }

    #[tokio::test]
    async fn studio_updates_an_existing_at_routed_file_in_place() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src").join("Features");
        fs::create_dir_all(&source).unwrap();
        let routed_file = source.join("PlayerHandler@server.server.luau");
        fs::write(&routed_file, "print('old')").unwrap();

        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![InstanceSnapshot {
                    id: "server-module".to_owned(),
                    path: vec![
                        "ServerScriptService".to_owned(),
                        "Features".to_owned(),
                        "PlayerHandler".to_owned(),
                    ],
                    class_name: "Script".to_owned(),
                    properties: BTreeMap::new(),
                    source: Some("print('studio')".to_owned()),
                }],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id,
            })
            .await
            .unwrap();

        assert_eq!(fs::read_to_string(&routed_file).unwrap(), "print('studio')");
        assert!(!source.join("PlayerHandler.server.luau").exists());
    }

    #[tokio::test]
    async fn filesystem_edits_are_queued_for_studio() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        let script_path = source.join("Main.luau");
        fs::write(&script_path, "return 'disk'").unwrap();

        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![InstanceSnapshot {
                    id: "module-1".to_owned(),
                    path: vec![
                        "ReplicatedStorage".to_owned(),
                        "Shared".to_owned(),
                        "Main".to_owned(),
                    ],
                    class_name: "ModuleScript".to_owned(),
                    properties: BTreeMap::new(),
                    source: Some("return 'studio'".to_owned()),
                }],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id.clone(),
            })
            .await
            .unwrap();

        fs::write(&script_path, "return 'edited in IDE'").unwrap();
        engine.on_fs_path(&script_path).await.unwrap();
        let poll = engine.poll(&connection.session_id, 0).await.unwrap();
        assert_eq!(poll.operations.len(), 1);
        let operation = serde_json::to_value(&poll.operations[0].operation).unwrap();
        assert_eq!(operation["action"], "upsert");
        assert_eq!(operation["className"], "ModuleScript");
        assert_eq!(operation["source"], "return 'edited in IDE'");
    }

    #[tokio::test]
    async fn concurrent_studio_edit_invalidates_a_pending_filesystem_write() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        let script_path = source.join("Main.luau");
        fs::write(&script_path, "return 'disk'").unwrap();

        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        let canonical = InstanceSnapshot {
            id: "module-1".to_owned(),
            path: vec![
                "ReplicatedStorage".to_owned(),
                "Shared".to_owned(),
                "Main".to_owned(),
            ],
            class_name: "ModuleScript".to_owned(),
            properties: BTreeMap::new(),
            source: Some("return 'studio initial'".to_owned()),
        };
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![canonical.clone()],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id.clone(),
            })
            .await
            .unwrap();

        fs::write(&script_path, "return 'pending IDE update'").unwrap();
        engine.on_fs_path(&script_path).await.unwrap();
        let pending = engine.poll(&connection.session_id, 0).await.unwrap();
        assert_eq!(pending.operations.len(), 1);

        engine
            .apply_studio_batch(StudioBatch {
                session_id: connection.session_id.clone(),
                plugin_id: "studio".to_owned(),
                revision: 1,
                changes: vec![StudioOperation::Upsert {
                    instance: InstanceSnapshot {
                        source: Some("return 'new Studio value'".to_owned()),
                        ..canonical
                    },
                }],
            })
            .await
            .unwrap();

        let after_conflict = engine.poll(&connection.session_id, 0).await.unwrap();
        assert!(after_conflict.operations.is_empty());
        assert_eq!(
            fs::read_to_string(script_path).unwrap(),
            "return 'new Studio value'"
        );
    }

    #[tokio::test]
    async fn model_json_sync_preserves_children_and_rojo_property_shapes() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        let model_path = source.join("Assembly.model.json");
        fs::write(
            &model_path,
            r#"{"ClassName":"Model","Properties":{},"Children":[]}"#,
        )
        .unwrap();

        let engine = SyncEngine::new(test_config(temp.path())).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![
                    InstanceSnapshot {
                        id: "model".to_owned(),
                        path: vec![
                            "ReplicatedStorage".to_owned(),
                            "Shared".to_owned(),
                            "Assembly".to_owned(),
                        ],
                        class_name: "Model".to_owned(),
                        properties: BTreeMap::new(),
                        source: None,
                    },
                    InstanceSnapshot {
                        id: "part".to_owned(),
                        path: vec![
                            "ReplicatedStorage".to_owned(),
                            "Shared".to_owned(),
                            "Assembly".to_owned(),
                            "Root".to_owned(),
                        ],
                        class_name: "Part".to_owned(),
                        properties: BTreeMap::from([(
                            "Size".to_owned(),
                            json!({
                                "__riceType": "Vector3",
                                "x": 1.0,
                                "y": 2.0,
                                "z": 3.0
                            }),
                        )]),
                        source: None,
                    },
                ],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id,
            })
            .await
            .unwrap();

        let model: Value = serde_json::from_slice(&fs::read(model_path).unwrap()).unwrap();
        assert_eq!(model["Children"][0]["Name"], "Root");
        assert_eq!(
            model["Children"][0]["Properties"]["Size"],
            json!([1.0, 2.0, 3.0])
        );
    }

    #[tokio::test]
    async fn new_studio_instances_use_default_root_and_merge_into_rojo_tree() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src")).unwrap();
        let config = test_config(temp.path());
        let engine = SyncEngine::new(config.clone()).unwrap();
        let connection = engine
            .begin_connect(ConnectRequest {
                plugin_id: "studio".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        engine
            .add_snapshot_chunk(SnapshotChunk {
                session_id: connection.session_id.clone(),
                index: 0,
                instances: vec![
                    InstanceSnapshot {
                        id: "workspace".to_owned(),
                        path: vec!["Workspace".to_owned()],
                        class_name: "Workspace".to_owned(),
                        properties: BTreeMap::new(),
                        source: None,
                    },
                    InstanceSnapshot {
                        id: "part".to_owned(),
                        path: vec!["Workspace".to_owned(), "Marker".to_owned()],
                        class_name: "Part".to_owned(),
                        properties: BTreeMap::new(),
                        source: None,
                    },
                ],
            })
            .await
            .unwrap();
        engine
            .finish_snapshot(ReadyRequest {
                session_id: connection.session_id,
            })
            .await
            .unwrap();

        let generated_asset = temp
            .path()
            .join("Studio")
            .join("Workspace")
            .join("Marker.model.json");
        assert!(generated_asset.is_file());
        let registry = PathRegistry::scan(&config).unwrap();
        let merged = crate::tree::create_merged_project(&config, &registry).unwrap();
        let project: Value =
            serde_json::from_slice(&fs::read(&merged.manifest_path).unwrap()).unwrap();
        assert_eq!(
            project["tree"]["Workspace"]["Marker"]["$path"],
            "Studio/Workspace/Marker.model.json"
        );
        merged.cleanup();
    }
}
