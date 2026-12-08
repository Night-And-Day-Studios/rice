use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct Config {
    #[serde(skip)]
    pub root: PathBuf,
    pub project: ProjectConfig,
    pub server: ServerConfig,
    pub aliases: BTreeMap<String, String>,
    pub studio_to_disk: StudioToDiskConfig,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    pub name: String,
    pub source: PathBuf,
    pub rojo_project: Option<PathBuf>,
    pub default_destination: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct ServerConfig {
    pub port: u16,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(default)]
pub struct StudioToDiskConfig {
    pub default_root: PathBuf,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            root: PathBuf::new(),
            project: ProjectConfig::default(),
            server: ServerConfig::default(),
            aliases: BTreeMap::new(),
            studio_to_disk: StudioToDiskConfig::default(),
        }
    }
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            name: "roblox-game".to_owned(),
            source: PathBuf::from("src"),
            rojo_project: None,
            default_destination: "ReplicatedStorage/Shared".to_owned(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self { port: 37621 }
    }
}

impl Default for StudioToDiskConfig {
    fn default() -> Self {
        Self {
            default_root: PathBuf::from("Studio"),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        let contents = fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut config: Self =
            toml::from_str(&contents).with_context(|| format!("parsing {}", path.display()))?;
        let root = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()
            .with_context(|| format!("resolving config directory for {}", path.display()))?;
        config.root = root.clone();
        config.project.source = resolve_from(&root, &config.project.source);
        config.studio_to_disk.default_root =
            resolve_from(&root, &config.studio_to_disk.default_root);
        config.project.rojo_project = config
            .project
            .rojo_project
            .as_ref()
            .map(|project| resolve_from(&root, project));

        if config.server.port == 0 {
            bail!("server.port must be between 1 and 65535");
        }
        if config.project.name.trim().is_empty() {
            bail!("project.name cannot be empty");
        }

        Ok(config)
    }

    pub fn route_aliases(&self) -> BTreeMap<String, String> {
        let mut aliases = BTreeMap::from([
            ("server".to_owned(), "ServerScriptService".to_owned()),
            (
                "client".to_owned(),
                "StarterPlayer/StarterPlayerScripts".to_owned(),
            ),
        ]);
        aliases.extend(self.aliases.clone());
        aliases
    }
}

fn resolve_from(root: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    }
}
