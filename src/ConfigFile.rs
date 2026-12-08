use crate::Routing::{CLIENT_ROUTE_NAME, SERVER_ROUTE_NAME};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

pub const CONFIG_FILE_NAME: &str = "rice.json";
pub const DEFAULT_ROUTE_NAME: &str = "*";
pub const DEFAULT_MOUNT_UI_PATH: &str = "src/startup/MountUI.luau";
pub const DEFAULT_CLIENT_ENTRY_PATH: &str = "src/startup/Client.client.luau";
pub const DEFAULT_SERVER_ENTRY_PATH: &str = "src/startup/Server.server.luau";

const PATH_SEPARATOR: char = '/';
const TAG_DELIMITER: char = '@';
const KNOWN_SERVICES: &[&str] = &[
    "ReplicatedStorage",
    "ReplicatedFirst",
    "ServerScriptService",
    "ServerStorage",
    "StarterGui",
    "StarterPack",
    "StarterPlayer",
    "Workspace",
    "Lighting",
    "SoundService",
    "Teams",
    "TextChatService",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartupScript {
    pub name: String,
    pub path: String,
    pub route: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projectName: Option<String>,
    #[serde(default = "defaultWatch")]
    pub watch: bool,
    #[serde(default, alias = "emitLegacyScripts", skip_serializing)]
    _legacyEmitScriptsFlag: bool,
    #[serde(default = "defaultRoutes")]
    pub routes: BTreeMap<String, String>,
    #[serde(default = "defaultFolders")]
    pub folders: Vec<String>,
    #[serde(default = "defaultPackages")]
    pub packages: BTreeMap<String, String>,
    #[serde(default = "defaultStartup")]
    pub startup: Vec<StartupScript>,
}

fn defaultWatch() -> bool {
    true
}

fn defaultRoutes() -> BTreeMap<String, String> {
    BTreeMap::from([
        (
            DEFAULT_ROUTE_NAME.to_string(),
            "ReplicatedStorage".to_string(),
        ),
        (
            SERVER_ROUTE_NAME.to_string(),
            "ServerScriptService".to_string(),
        ),
        (
            CLIENT_ROUTE_NAME.to_string(),
            "StarterPlayer/StarterPlayerScripts".to_string(),
        ),
    ])
}

fn defaultFolders() -> Vec<String> {
    ["Features", "Core", "Game"]
        .iter()
        .map(|name| name.to_string())
        .collect()
}

fn defaultPackages() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("Packages".to_string(), DEFAULT_ROUTE_NAME.to_string()),
        ("ServerPackages".to_string(), SERVER_ROUTE_NAME.to_string()),
    ])
}

fn defaultStartup() -> Vec<StartupScript> {
    vec![
        StartupScript {
            name: "MountUI".to_string(),
            path: DEFAULT_MOUNT_UI_PATH.to_string(),
            route: DEFAULT_ROUTE_NAME.to_string(),
        },
        StartupScript {
            name: "Server".to_string(),
            path: DEFAULT_SERVER_ENTRY_PATH.to_string(),
            route: SERVER_ROUTE_NAME.to_string(),
        },
        StartupScript {
            name: "Client".to_string(),
            path: DEFAULT_CLIENT_ENTRY_PATH.to_string(),
            route: CLIENT_ROUTE_NAME.to_string(),
        },
    ]
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            projectName: None,
            watch: defaultWatch(),
            _legacyEmitScriptsFlag: false,
            routes: defaultRoutes(),
            folders: defaultFolders(),
            packages: defaultPackages(),
            startup: defaultStartup(),
        }
    }
}

pub fn defaultSettingsJson() -> String {
    let mut json = serde_json::to_string_pretty(&Settings::default()).unwrap_or_default();
    json.push('\n');
    json
}

pub fn destinationSegments(destination: &str) -> Vec<String> {
    destination
        .split(PATH_SEPARATOR)
        .map(str::trim)
        .filter(|segment| !segment.is_empty())
        .map(String::from)
        .collect()
}

fn validateDestination(destination: &str) -> Result<(), String> {
    let segments = destinationSegments(destination);
    let Some(service) = segments.first() else {
        return Err("destination is empty".to_string());
    };
    if !KNOWN_SERVICES.contains(&service.as_str()) {
        return Err(format!("unknown service `{service}`"));
    }
    Ok(())
}

fn normalizeRouteName(name: &str) -> String {
    name.trim().to_lowercase()
}

fn isValidRouteName(name: &str) -> bool {
    name == DEFAULT_ROUTE_NAME
        || (!name.is_empty()
            && !name.contains(TAG_DELIMITER)
            && !name.chars().any(char::is_whitespace))
}

fn normalizeRoutes(settings: &Settings, errors: &mut Vec<String>) -> BTreeMap<String, String> {
    let mut routes: BTreeMap<String, String> = BTreeMap::new();
    for (name, destination) in &settings.routes {
        let key = normalizeRouteName(name);
        if !isValidRouteName(&key) {
            errors.push(format!("routes: invalid route name `{name}`"));
            continue;
        }
        if routes.insert(key.clone(), destination.clone()).is_some() {
            errors.push(format!(
                "routes: `{key}` is declared twice (names are case-insensitive)"
            ));
        }
    }

    for (name, destination) in defaultRoutes() {
        routes.entry(name).or_insert(destination);
    }

    for (name, destination) in &routes {
        if let Err(message) = validateDestination(destination) {
            errors.push(format!("routes.{name}: {message}"));
        }
    }
    routes
}

fn validate(settings: Settings) -> Result<Settings, Vec<String>> {
    let mut errors: Vec<String> = Vec::new();
    let routes = normalizeRoutes(&settings, &mut errors);

    let mut packages = BTreeMap::new();
    for (directory, route) in &settings.packages {
        let key = normalizeRouteName(route);
        if !routes.contains_key(&key) {
            errors.push(format!("packages.{directory}: unknown route `{route}`"));
        }
        packages.insert(directory.clone(), key);
    }

    let mut startup = Vec::new();
    for script in &settings.startup {
        let key = normalizeRouteName(&script.route);
        if !routes.contains_key(&key) {
            errors.push(format!(
                "startup.{}: unknown route `{}`",
                script.name, script.route
            ));
        }
        startup.push(StartupScript {
            name: script.name.clone(),
            path: script.path.replace('\\', "/"),
            route: key,
        });
    }

    for folder in &settings.folders {
        let isInvalid = folder.trim().is_empty() || folder.contains('/') || folder.contains('\\');
        if isInvalid {
            errors.push(format!("folders: invalid folder name `{folder}`"));
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(Settings {
        projectName: settings.projectName,
        watch: settings.watch,
        _legacyEmitScriptsFlag: false,
        routes,
        folders: settings.folders,
        packages,
        startup,
    })
}

pub fn parseSettings(text: &str) -> Result<Settings, Vec<String>> {
    let settings: Settings = serde_json::from_str(text)
        .map_err(|parseError| vec![format!("{CONFIG_FILE_NAME}: {parseError}")])?;
    validate(settings)
}

pub fn loadSettings(root: &Path) -> Result<Settings, Vec<String>> {
    let text = match fs::read_to_string(root.join(CONFIG_FILE_NAME)) {
        Ok(text) => text,
        Err(readError) if readError.kind() == ErrorKind::NotFound => {
            return validate(Settings::default());
        }
        Err(readError) => return Err(vec![format!("{CONFIG_FILE_NAME}: {readError}")]),
    };
    parseSettings(&text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaultsValidate() {
        assert!(validate(Settings::default()).is_ok());
    }

    #[test]
    fn customRouteMergesWithDefaults() {
        let settings = parseSettings(r#"{ "routes": { "Gui": "StarterGui" } }"#).unwrap();
        assert_eq!(
            settings.routes.get("gui").map(String::as_str),
            Some("StarterGui")
        );
        assert!(settings.routes.contains_key("server"));
        assert!(settings.routes.contains_key("*"));
    }

    #[test]
    fn unknownServiceIsRejected() {
        assert!(parseSettings(r#"{ "routes": { "server": "NotAService" } }"#).is_err());
    }

    #[test]
    fn unknownFieldIsRejected() {
        assert!(parseSettings(r#"{ "wach": true }"#).is_err());
    }

    #[test]
    fn packageWithUnknownRouteIsRejected() {
        assert!(parseSettings(r#"{ "packages": { "Packages": "nowhere" } }"#).is_err());
    }

    #[test]
    fn watchCanBeDisabled() {
        assert!(!parseSettings(r#"{ "watch": false }"#).unwrap().watch);
    }

    #[test]
    fn legacyScriptSettingIsIgnoredAndNotWritten() {
        assert!(parseSettings(r#"{ "emitLegacyScripts": true }"#).is_ok());
        assert!(!defaultSettingsJson().contains("emitLegacyScripts"));
    }
}
