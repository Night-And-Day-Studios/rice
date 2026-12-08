use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Map, Value};
use uuid::Uuid;

use crate::config::Config;
use crate::routing::{FileMapping, PathRegistry};

pub struct MergedProject {
    pub manifest_path: PathBuf,
    pub cleanup_path: Option<PathBuf>,
}

impl MergedProject {
    pub fn cleanup(self) {
        if let Some(path) = self.cleanup_path {
            let _ = fs::remove_file(path);
        }
    }
}

pub fn create_merged_project(config: &Config, registry: &PathRegistry) -> Result<MergedProject> {
    let (mut project, base_dir) = if let Some(path) = &config.project.rojo_project {
        let bytes =
            fs::read(path).with_context(|| format!("reading Rojo project {}", path.display()))?;
        (
            serde_json::from_slice::<Value>(&bytes)
                .with_context(|| format!("parsing Rojo project {}", path.display()))?,
            path.parent().unwrap_or(&config.root).to_path_buf(),
        )
    } else {
        (
            json!({
                "name": config.project.name,
                "tree": { "$className": "DataModel" }
            }),
            config.root.clone(),
        )
    };

    let tree = project
        .get_mut("tree")
        .and_then(Value::as_object_mut)
        .ok_or_else(|| anyhow::anyhow!("Rojo project `tree` must be an object"))?;

    let include_all_files = config.project.rojo_project.is_none();
    for mapping in registry
        .files
        .values()
        .filter(|mapping| include_all_files || mapping.routed)
    {
        insert_route(tree, mapping, &base_dir)?;
    }

    let generated = base_dir.join(format!(".rice.generated-{}.project.json", Uuid::new_v4()));
    fs::write(&generated, serde_json::to_vec_pretty(&project)?)
        .with_context(|| format!("writing generated Rojo project {}", generated.display()))?;

    Ok(MergedProject {
        manifest_path: generated.clone(),
        cleanup_path: Some(generated),
    })
}

fn insert_route(
    tree: &mut Map<String, Value>,
    mapping: &FileMapping,
    base_dir: &Path,
) -> Result<()> {
    if mapping.data_path.0.is_empty() {
        bail!("cannot route a file directly to the DataModel root");
    }
    let mut current = tree;
    for (index, segment) in mapping.data_path.0.iter().enumerate() {
        let is_leaf = index + 1 == mapping.data_path.0.len();
        if is_leaf {
            let relative = pathdiff::diff_paths(&mapping.disk_path, base_dir)
                .unwrap_or_else(|| mapping.disk_path.clone());
            let path_value = relative.to_string_lossy().replace('\\', "/");
            match current.get(segment) {
                Some(existing)
                    if existing.get("$path").and_then(Value::as_str) == Some(&path_value) =>
                {
                    return Ok(());
                }
                Some(existing)
                    if existing.get("$path").is_some()
                        || existing.get("$className").is_some()
                        || existing.as_object().is_some_and(|object| {
                            object.keys().any(|key| !key.starts_with('$'))
                        }) =>
                {
                    bail!(
                        "route for {} conflicts with an existing Rojo tree node",
                        mapping.data_path.display()
                    );
                }
                _ => {
                    current.insert(segment.clone(), json!({ "$path": path_value }));
                }
            }
        } else {
            let default_node = if index == 0 && is_service(segment) {
                json!({})
            } else if let Some(class_name) = implicit_class(segment) {
                json!({ "$className": class_name })
            } else {
                json!({ "$className": "Folder" })
            };
            let child = current.entry(segment.clone()).or_insert(default_node);
            let child_object = child.as_object_mut().ok_or_else(|| {
                anyhow::anyhow!("Rojo tree node `{segment}` is not an instance description")
            })?;
            current = child_object;
        }
    }
    Ok(())
}

fn is_service(name: &str) -> bool {
    matches!(
        name,
        "Workspace"
            | "Players"
            | "ReplicatedFirst"
            | "ReplicatedStorage"
            | "ServerScriptService"
            | "ServerStorage"
            | "StarterGui"
            | "StarterPack"
            | "StarterPlayer"
            | "Lighting"
            | "SoundService"
            | "Teams"
            | "Chat"
            | "TextChatService"
            | "LocalizationService"
            | "HttpService"
            | "CollectionService"
    )
}

fn implicit_class(name: &str) -> Option<&'static str> {
    match name {
        "StarterPlayerScripts" => Some("StarterPlayerScripts"),
        "StarterCharacterScripts" => Some("StarterCharacterScripts"),
        "PlayerScripts" => Some("PlayerScripts"),
        "PlayerGui" => Some("PlayerGui"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing::{DataPath, FileKind, FileMapping};

    #[test]
    fn routed_files_are_merged_into_existing_rojo_tree() {
        let temp = tempfile::tempdir().unwrap();
        let config = Config {
            root: temp.path().to_path_buf(),
            ..Config::default()
        };
        let project_path = temp.path().join("default.project.json");
        fs::write(
            &project_path,
            r#"{"name":"test","tree":{"$className":"DataModel","ReplicatedStorage":{"$className":"ReplicatedStorage"}}}"#,
        )
        .unwrap();
        let mut config = config;
        config.project.rojo_project = Some(project_path);

        let source = temp.path().join("Handler.server.luau");
        fs::write(&source, "print('server')").unwrap();
        let mut registry = PathRegistry::default();
        registry
            .insert_mapping(FileMapping {
                data_path: DataPath(vec!["ServerScriptService".to_owned(), "Handler".to_owned()]),
                disk_path: source,
                class_name: "Script".to_owned(),
                kind: FileKind::Script,
                routed: true,
            })
            .unwrap();

        let merged = create_merged_project(&config, &registry).unwrap();
        let value: Value =
            serde_json::from_slice(&fs::read(&merged.manifest_path).unwrap()).unwrap();
        assert_eq!(
            value["tree"]["ServerScriptService"]["Handler"]["$path"],
            "Handler.server.luau"
        );
        merged.cleanup();
    }

    #[test]
    fn no_project_build_includes_unmarked_shared_modules() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("src");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("Inventory.luau"), "return {}").unwrap();
        let config = Config {
            root: temp.path().to_path_buf(),
            project: crate::config::ProjectConfig {
                name: "test".to_owned(),
                source,
                rojo_project: None,
                default_destination: "ReplicatedStorage/Shared".to_owned(),
            },
            studio_to_disk: crate::config::StudioToDiskConfig {
                default_root: temp.path().join("Studio"),
            },
            ..Config::default()
        };
        let registry = PathRegistry::scan(&config).unwrap();
        let merged = create_merged_project(&config, &registry).unwrap();
        let project: Value =
            serde_json::from_slice(&fs::read(&merged.manifest_path).unwrap()).unwrap();

        assert_eq!(
            project["tree"]["ReplicatedStorage"]["Shared"]["Inventory"]["$path"],
            "src/Inventory.luau"
        );
        merged.cleanup();
    }
}
