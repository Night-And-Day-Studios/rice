use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde_json::json;

const CONFIG_FILE: &str = "sync.toml";
const PROJECT_FILE: &str = "default.project.json";

/// Initialize a Rice project using the same layout as the documented example.
pub fn initialize_project(root: &Path) -> Result<()> {
    let config_path = root.join(CONFIG_FILE);
    let project_path = root.join(PROJECT_FILE);

    for path in [&config_path, &project_path] {
        if path.exists() {
            bail!(
                "{} already exists; refusing to overwrite it",
                path.display()
            );
        }
    }

    let name = project_name(root);
    let config = format!(
        r#"[project]
name = {}
source = "src"
rojo_project = "default.project.json"
default_destination = "ReplicatedStorage/Shared"

[server]
port = 37621

[aliases]
server = "ServerScriptService"
client = "StarterPlayer/StarterPlayerScripts"

[studio_to_disk]
default_root = "Studio"
"#,
        toml::Value::String(name.clone())
    );
    let project = serde_json::to_vec_pretty(&json!({
        "name": name,
        "tree": {
            "$className": "DataModel",
            "ReplicatedStorage": {
                "$className": "ReplicatedStorage",
                "Shared": {
                    "$className": "Folder",
                    "$path": "src/Shared"
                }
            },
            "ServerScriptService": {
                "$className": "ServerScriptService"
            },
            "StarterPlayer": {
                "$className": "StarterPlayer",
                "StarterPlayerScripts": {
                    "$className": "StarterPlayerScripts"
                }
            }
        }
    }))?;

    fs::create_dir_all(root.join("src").join("Shared"))
        .with_context(|| format!("creating source directory under {}", root.display()))?;
    write_new_file(&config_path, config.as_bytes())?;
    write_new_file(&project_path, &project)?;

    Ok(())
}

fn write_new_file(path: &Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("creating {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("writing {}", path.display()))
}

fn project_name(root: &Path) -> String {
    let raw_name = root
        .canonicalize()
        .ok()
        .and_then(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .or_else(|| {
            root.file_name()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "roblox-game".to_owned());
    let mut name = String::new();
    let mut pending_separator = false;

    for character in raw_name.chars() {
        if character.is_ascii_alphanumeric() {
            if pending_separator && !name.is_empty() {
                name.push('-');
            }
            name.push(character.to_ascii_lowercase());
            pending_separator = false;
        } else {
            pending_separator = true;
        }
    }

    if name.is_empty() {
        "roblox-game".to_owned()
    } else {
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn initializes_example_layout_and_loadable_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("My Game");

        initialize_project(&root).unwrap();

        let config_path = root.join(CONFIG_FILE);
        let config = Config::load(&config_path).unwrap();
        assert_eq!(config.project.name, "my-game");
        assert_eq!(
            config.project.source,
            root.join("src").canonicalize().unwrap()
        );
        assert_eq!(
            config.project.rojo_project,
            Some(root.canonicalize().unwrap().join(PROJECT_FILE))
        );
        assert_eq!(
            config.project.default_destination,
            "ReplicatedStorage/Shared"
        );
        assert_eq!(config.server.port, 37621);
        assert_eq!(config.route_aliases()["server"], "ServerScriptService");
        assert!(root.join("src/Shared").is_dir());

        let project: serde_json::Value =
            serde_json::from_slice(&fs::read(root.join(PROJECT_FILE)).unwrap()).unwrap();
        assert_eq!(project["name"], "my-game");
        assert_eq!(
            project["tree"]["ReplicatedStorage"]["Shared"]["$path"],
            "src/Shared"
        );
    }

    #[test]
    fn refuses_to_overwrite_existing_project_files() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(CONFIG_FILE);
        fs::write(&config_path, "keep me").unwrap();

        let error = initialize_project(temp.path()).unwrap_err();

        assert!(error.to_string().contains("already exists"));
        assert_eq!(fs::read_to_string(config_path).unwrap(), "keep me");
        assert!(!temp.path().join(PROJECT_FILE).exists());
    }
}
