use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::Config;

#[derive(Clone, Debug, Default, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(transparent)]
pub struct DataPath(pub Vec<String>);

impl DataPath {
    pub fn from_slash(value: &str) -> Result<Self> {
        let parts = value
            .split('/')
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        validate_segments(&parts)?;
        Ok(Self(parts))
    }

    pub fn child(&self, name: impl Into<String>) -> Result<Self> {
        let mut parts = self.0.clone();
        parts.push(name.into());
        validate_segments(&parts)?;
        Ok(Self(parts))
    }

    pub fn is_prefix_of(&self, other: &Self) -> bool {
        self.0.len() <= other.0.len() && self.0.iter().zip(&other.0).all(|(a, b)| a == b)
    }

    pub fn display(&self) -> String {
        self.0.join("/")
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileKind {
    Script,
    ModelJson,
    BinaryModel,
    Text,
    JsonModule,
    Csv,
    Metadata,
}

#[derive(Clone, Debug)]
pub struct FileMapping {
    pub data_path: DataPath,
    pub disk_path: PathBuf,
    pub class_name: String,
    pub kind: FileKind,
    pub routed: bool,
}

#[derive(Clone, Debug)]
pub struct Mount {
    pub data_path: DataPath,
    pub disk_root: PathBuf,
    pub routed: bool,
}

#[derive(Clone, Debug, Default)]
pub struct PathRegistry {
    pub files: BTreeMap<DataPath, FileMapping>,
    pub mounts: Vec<Mount>,
}

#[derive(Clone, Debug)]
pub struct ParsedFileName {
    pub instance_name: Option<String>,
    pub class_name: String,
    pub kind: FileKind,
    pub route: Option<String>,
}

impl PathRegistry {
    pub fn scan(config: &Config) -> Result<Self> {
        let mut registry = Self::default();
        let aliases = config.route_aliases();

        if let Some(project_path) = &config.project.rojo_project {
            if project_path.is_file() {
                let project: Value =
                    serde_json::from_slice(&fs::read(project_path).with_context(|| {
                        format!("reading Rojo project {}", project_path.display())
                    })?)
                    .with_context(|| format!("parsing Rojo project {}", project_path.display()))?;
                let tree = project
                    .get("tree")
                    .ok_or_else(|| anyhow::anyhow!("Rojo project has no `tree` field"))?;
                scan_project_node(
                    tree,
                    &DataPath::default(),
                    project_path.parent().unwrap_or(&config.root),
                    &aliases,
                    &mut registry,
                )?;

                let source = &config.project.source;
                if source.is_dir() {
                    scan_dir(
                        source,
                        &DataPath::default(),
                        false,
                        false,
                        Vec::new(),
                        &aliases,
                        &mut registry,
                    )?;
                }
            } else {
                bail!(
                    "configured Rojo project does not exist: {}",
                    project_path.display()
                );
            }
        } else {
            let source = &config.project.source;
            let default_destination = DataPath::from_slash(&config.project.default_destination)?;
            if source.is_dir() {
                registry.add_mount(default_destination.clone(), source.to_path_buf(), false);
                scan_dir(
                    source,
                    &default_destination,
                    true,
                    false,
                    Vec::new(),
                    &aliases,
                    &mut registry,
                )?;
            }
        }

        let default_root = &config.studio_to_disk.default_root;
        if !registry
            .mounts
            .iter()
            .any(|mount| mount.data_path.0.is_empty())
        {
            registry.add_mount(DataPath::default(), default_root.clone(), false);
        }
        if default_root.is_dir() {
            scan_dir(
                default_root,
                &DataPath::default(),
                true,
                false,
                Vec::new(),
                &aliases,
                &mut registry,
            )?;
            for mapping in registry
                .files
                .values_mut()
                .filter(|mapping| mapping.disk_path.starts_with(default_root))
            {
                mapping.routed = true;
            }
        }

        registry.mounts.sort_by(|left, right| {
            right
                .data_path
                .0
                .len()
                .cmp(&left.data_path.0.len())
                .then_with(|| left.disk_root.cmp(&right.disk_root))
        });
        Ok(registry)
    }

    pub fn get(&self, path: &DataPath) -> Option<&FileMapping> {
        self.files.get(path)
    }

    pub fn find_disk_path(&self, path: &Path) -> Option<&FileMapping> {
        self.files.values().find(|entry| entry.disk_path == path)
    }

    pub fn resolve_disk_parent(&self, data_path: &DataPath) -> Option<PathBuf> {
        let mount = self
            .mounts
            .iter()
            .filter(|mount| mount.data_path.is_prefix_of(data_path))
            .max_by_key(|mount| (mount.data_path.0.len(), mount.routed))?;
        let mut disk_path = mount.disk_root.clone();
        for segment in &data_path.0[mount.data_path.0.len()..] {
            disk_path.push(segment);
        }
        Some(disk_path)
    }

    pub fn insert_mapping(&mut self, mapping: FileMapping) -> Result<()> {
        if let Some(existing) = self.files.get(&mapping.data_path) {
            if existing.disk_path == mapping.disk_path {
                return Ok(());
            }
            bail!(
                "two files map to {}: {} and {}",
                mapping.data_path.display(),
                existing.disk_path.display(),
                mapping.disk_path.display()
            );
        }
        self.files.insert(mapping.data_path.clone(), mapping);
        Ok(())
    }

    fn add_mount(&mut self, data_path: DataPath, disk_root: PathBuf, routed: bool) {
        if !self
            .mounts
            .iter()
            .any(|mount| mount.data_path == data_path && mount.disk_root == disk_root)
        {
            self.mounts.push(Mount {
                data_path,
                disk_root,
                routed,
            });
        }
    }
}

pub fn parse_file_name(file_name: &str) -> Option<ParsedFileName> {
    if file_name.ends_with(".meta.json") || file_name.ends_with(".project.json") {
        return None;
    }

    let suffixes = [
        (".server.luau", "Script", FileKind::Script),
        (".client.luau", "LocalScript", FileKind::Script),
        (".server.lua", "Script", FileKind::Script),
        (".client.lua", "LocalScript", FileKind::Script),
        (".luau", "ModuleScript", FileKind::Script),
        (".lua", "ModuleScript", FileKind::Script),
        (".model.json", "Model", FileKind::ModelJson),
        (".rbxm", "Model", FileKind::BinaryModel),
        (".rbxmx", "Model", FileKind::BinaryModel),
        (".txt", "StringValue", FileKind::Text),
        (".json", "ModuleScript", FileKind::JsonModule),
        (".toml", "ModuleScript", FileKind::JsonModule),
        (".csv", "LocalizationTable", FileKind::Csv),
    ];

    for (suffix, class_name, kind) in suffixes {
        if let Some(stem) = file_name.strip_suffix(suffix) {
            let (instance_name, route) = match stem.rsplit_once('@') {
                Some((name, route)) if !route.is_empty() => {
                    (Some(name.to_owned()), Some(route.to_owned()))
                }
                _ if stem.starts_with('@') => (None, Some(stem.trim_start_matches('@').to_owned())),
                _ => (Some(stem.to_owned()), None),
            };
            if instance_name.as_deref() == Some("init") {
                return Some(ParsedFileName {
                    instance_name: None,
                    class_name: class_name.to_owned(),
                    kind,
                    route,
                });
            }
            return Some(ParsedFileName {
                instance_name,
                class_name: class_name.to_owned(),
                kind,
                route,
            });
        }
    }
    None
}

pub fn route_target(route: &str, aliases: &BTreeMap<String, String>) -> Result<DataPath> {
    if let Some(target) = aliases.get(route) {
        return DataPath::from_slash(target);
    }
    DataPath::from_slash(route)
}

fn scan_project_node(
    node: &Value,
    data_path: &DataPath,
    project_dir: &Path,
    aliases: &BTreeMap<String, String>,
    registry: &mut PathRegistry,
) -> Result<()> {
    let Some(object) = node.as_object() else {
        bail!(
            "Rojo instance description at {} must be an object",
            data_path.display()
        );
    };

    if let Some(source) = object.get("$path").and_then(Value::as_str) {
        let disk_path = project_dir.join(source);
        if disk_path.is_dir() {
            registry.add_mount(data_path.clone(), disk_path.clone(), false);
            scan_dir(
                &disk_path,
                data_path,
                true,
                false,
                Vec::new(),
                aliases,
                registry,
            )?;
        } else if disk_path.is_file() {
            if let Some(parsed) = parse_file_name(
                disk_path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or_default(),
            ) {
                let (target, routed) = if let Some(route) = &parsed.route {
                    (route_target(route, aliases)?, true)
                } else {
                    (data_path.clone(), false)
                };
                let target = if parsed.instance_name.is_none() && !routed {
                    data_path.clone()
                } else {
                    target
                };
                registry.insert_mapping(FileMapping {
                    data_path: target,
                    disk_path,
                    class_name: parsed.class_name,
                    kind: parsed.kind,
                    routed,
                })?;
            }
        } else {
            bail!("Rojo `$path` does not exist: {}", disk_path.display());
        }
    }

    for (name, child) in object {
        if name.starts_with('$') {
            continue;
        }
        let child_path = data_path.child(name.clone())?;
        scan_project_node(child, &child_path, project_dir, aliases, registry)?;
    }
    Ok(())
}

fn scan_dir(
    disk_dir: &Path,
    data_base: &DataPath,
    include_unrouted: bool,
    route_active: bool,
    logical_dirs: Vec<String>,
    aliases: &BTreeMap<String, String>,
    registry: &mut PathRegistry,
) -> Result<()> {
    let mut entries = fs::read_dir(disk_dir)
        .with_context(|| format!("reading source directory {}", disk_dir.display()))?
        .collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let disk_path = entry.path();
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.starts_with('.') || file_name == "node_modules" {
            continue;
        }
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            if let Some((prefix, route)) = parse_route_dir(&file_name) {
                if route_active {
                    let nested_name = if prefix.is_empty() {
                        route.clone()
                    } else {
                        prefix
                    };
                    let nested_dirs = append_segment(&logical_dirs, nested_name)?;
                    if include_unrouted || route_active {
                        add_directory_mount(
                            data_base,
                            &nested_dirs,
                            &disk_path,
                            route_active,
                            registry,
                        )?;
                    }
                    scan_dir(
                        &disk_path,
                        data_base,
                        include_unrouted,
                        true,
                        nested_dirs,
                        aliases,
                        registry,
                    )?;
                } else {
                    let mut target = route_target(&route, aliases)?;
                    for segment in &logical_dirs {
                        target = target.child(segment.clone())?;
                    }
                    if !prefix.is_empty() {
                        target = target.child(prefix)?;
                    }
                    registry.add_mount(target.clone(), disk_path.clone(), true);
                    scan_dir(
                        &disk_path,
                        &target,
                        true,
                        true,
                        Vec::new(),
                        aliases,
                        registry,
                    )?;
                }
                continue;
            }

            let child_dirs = append_segment(&logical_dirs, file_name.clone())?;
            if include_unrouted || route_active {
                add_directory_mount(data_base, &child_dirs, &disk_path, route_active, registry)?;
            }
            scan_dir(
                &disk_path,
                data_base,
                include_unrouted,
                route_active,
                child_dirs,
                aliases,
                registry,
            )?;
            continue;
        }

        if !file_type.is_file() {
            continue;
        }
        let Some(parsed) = parse_file_name(&file_name) else {
            if file_name == "init.meta.json" && (route_active || include_unrouted) {
                let target = data_path_with(data_base, &logical_dirs)?;
                registry.insert_mapping(FileMapping {
                    data_path: target,
                    disk_path,
                    class_name: "Folder".to_owned(),
                    kind: FileKind::Metadata,
                    routed: route_active,
                })?;
            }
            continue;
        };

        let mut target = if route_active {
            data_path_with(data_base, &logical_dirs)?
        } else if let Some(route) = &parsed.route {
            let mut routed = route_target(route, aliases)?;
            for segment in &logical_dirs {
                routed = routed.child(segment.clone())?;
            }
            routed
        } else if include_unrouted {
            data_path_with(data_base, &logical_dirs)?
        } else {
            continue;
        };
        if let Some(instance_name) = &parsed.instance_name {
            target = target.child(instance_name.clone())?;
        }

        registry.insert_mapping(FileMapping {
            data_path: target,
            disk_path,
            class_name: parsed.class_name,
            kind: parsed.kind,
            routed: parsed.route.is_some() || route_active,
        })?;
    }
    Ok(())
}

fn add_directory_mount(
    data_base: &DataPath,
    logical_dirs: &[String],
    disk_path: &Path,
    routed: bool,
    registry: &mut PathRegistry,
) -> Result<()> {
    let mut data_path = data_base.clone();
    for segment in logical_dirs {
        data_path = data_path.child(segment.clone())?;
    }
    registry.add_mount(data_path, disk_path.to_path_buf(), routed);
    Ok(())
}

fn data_path_with(base: &DataPath, segments: &[String]) -> Result<DataPath> {
    let mut result = base.clone();
    for segment in segments {
        result = result.child(segment.clone())?;
    }
    Ok(result)
}

fn append_segment(segments: &[String], name: String) -> Result<Vec<String>> {
    validate_segments(std::slice::from_ref(&name))?;
    let mut result = segments.to_vec();
    result.push(name);
    Ok(result)
}

fn parse_route_dir(name: &str) -> Option<(String, String)> {
    if let Some(route) = name.strip_prefix('@') {
        return Some((String::new(), route.to_owned()));
    }
    name.rsplit_once('@')
        .filter(|(prefix, route)| !prefix.is_empty() && !route.is_empty())
        .map(|(prefix, route)| (prefix.to_owned(), route.to_owned()))
}

pub fn validate_segments(segments: &[String]) -> Result<()> {
    for segment in segments {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.contains('/')
            || segment.contains('\\')
            || segment.chars().any(char::is_control)
        {
            bail!("invalid DataModel path segment: {segment:?}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rojo_scripts_and_route_suffixes() {
        let server = parse_file_name("PlayerHandler@server.server.luau").unwrap();
        assert_eq!(server.instance_name.as_deref(), Some("PlayerHandler"));
        assert_eq!(server.class_name, "Script");
        assert_eq!(server.route.as_deref(), Some("server"));

        let init = parse_file_name("init.client.luau").unwrap();
        assert_eq!(init.instance_name, None);
        assert_eq!(init.class_name, "LocalScript");
    }

    #[test]
    fn resolves_default_server_and_client_aliases() {
        let config = Config::default();
        let aliases = config.route_aliases();
        assert_eq!(
            route_target("server", &aliases).unwrap(),
            DataPath(vec!["ServerScriptService".to_owned()])
        );
        assert_eq!(
            route_target("client", &aliases).unwrap(),
            DataPath(vec![
                "StarterPlayer".to_owned(),
                "StarterPlayerScripts".to_owned()
            ])
        );
    }

    #[test]
    fn shared_modules_stay_in_replicated_tree_while_server_routes_override_it() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Inventory.luau"), "return {}").unwrap();
        fs::write(
            source.join("PlayerHandler@server.server.luau"),
            "print('server')",
        )
        .unwrap();
        let config = Config {
            root: temp.path().to_path_buf(),
            project: crate::config::ProjectConfig {
                name: "test".to_owned(),
                source,
                rojo_project: None,
                default_destination: "ReplicatedStorage/Shared".to_owned(),
            },
            ..Config::default()
        };

        let registry = PathRegistry::scan(&config).unwrap();
        assert_eq!(
            registry
                .get(&DataPath(vec![
                    "ReplicatedStorage".to_owned(),
                    "Shared".to_owned(),
                    "Inventory".to_owned(),
                ]))
                .unwrap()
                .class_name,
            "ModuleScript"
        );
        assert_eq!(
            registry
                .get(&DataPath(vec![
                    "ServerScriptService".to_owned(),
                    "PlayerHandler".to_owned(),
                ]))
                .unwrap()
                .class_name,
            "Script"
        );
    }

    #[test]
    fn rejects_path_traversal_segments() {
        assert!(DataPath::from_slash("ReplicatedStorage/../Workspace").is_err());
    }
}
