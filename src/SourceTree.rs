use crate::ConfigFile::{destinationSegments, Settings, DEFAULT_ROUTE_NAME};
use crate::Routing::parseStem;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const LUAU_EXTENSION: &str = ".luau";
const LUA_EXTENSION: &str = ".lua";
const INIT_FILE_STEM: &str = "init";
const POSIX_SEPARATOR: &str = "/";
const NATIVE_SCRIPT_SUFFIXES: &[&str] = &[".server", ".client"];

const SOURCE_DIRECTORY_NAME: &str = "src";
const STARTUP_DIRECTORY_NAME: &str = "startup";

const NODE_TYPE_KEY: &str = "_rice_type";
const SOURCE_PATH_KEY: &str = "_rice_source";
const SOURCE_FOLDER_NAME: &str = "Source";
const STARTUP_FOLDER_NAME: &str = "Startup";
const GENERIC_FILE_NAMES: &[&str] = &["server", "client", "utils", "types"];
const UI_FOLDER_NAME: &str = "ui";
const UI_INSTANCE_NAME: &str = "UI";

pub struct TreeOptions {
    pub root: PathBuf,
    pub sourceDirectory: PathBuf,
    pub projectName: String,
    pub settings: Settings,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RiceProject {
    pub format_version: u32,
    pub name: String,
    pub mounts: Vec<ProjectMount>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SourcemapNode {
    pub name: String,
    pub class_name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<SourcemapNode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectMount {
    pub at: Vec<String>,
    pub entries: Vec<ProjectEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ProjectEntry {
    Folder {
        name: String,
        children: Vec<ProjectEntry>,
    },
    Script {
        name: String,
        class: ScriptClass,
        source: String,
        children: Vec<ProjectEntry>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ScriptClass {
    Module,
    Server,
    Client,
}

pub struct BuildOutput {
    pub project: RiceProject,
    pub warnings: Vec<String>,
}

struct SourceFile {
    projectPath: String,
    directories: Vec<String>,
    folders: Vec<String>,
    instanceName: String,
    isInit: bool,
    route: String,
    taggedRoute: Option<String>,
}

struct Trees {
    destinationByRoute: BTreeMap<String, String>,
    byDestination: BTreeMap<String, Value>,
}

impl Trees {
    fn treeFor(&mut self, route: &str) -> Result<&mut Value, String> {
        let destination = self
            .destinationByRoute
            .get(route)
            .ok_or_else(|| format!("no route named `{route}`"))?;
        self.byDestination
            .get_mut(destination)
            .ok_or_else(|| format!("no destination for route `{route}`"))
    }
}

fn objectNode(entries: Vec<(&str, Value)>) -> Value {
    let mut node = Map::new();
    for (key, child) in entries {
        node.insert(key.to_string(), child);
    }
    Value::Object(node)
}

fn folderNode() -> Value {
    objectNode(vec![(NODE_TYPE_KEY, Value::String("folder".to_string()))])
}

fn pathNode(targetPath: &str) -> Value {
    objectNode(vec![(
        SOURCE_PATH_KEY,
        Value::String(targetPath.to_string()),
    )])
}

fn toPascalCase(text: &str) -> String {
    if text.eq_ignore_ascii_case(UI_FOLDER_NAME) {
        return UI_INSTANCE_NAME.to_string();
    }

    let mut characters = text.chars();
    match characters.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
    }
}

fn stripNativeScriptSuffix(baseName: &str) -> String {
    for suffix in NATIVE_SCRIPT_SUFFIXES {
        if let Some(stripped) = baseName.strip_suffix(suffix) {
            if !stripped.is_empty() {
                return stripped.to_string();
            }
        }
    }
    baseName.to_string()
}

fn resolveInstanceName(baseName: &str, parentFolder: &str, isInit: bool) -> String {
    if isInit {
        return parentFolder.to_string();
    }

    let isGenericName = GENERIC_FILE_NAMES.contains(&baseName.to_lowercase().as_str());
    if isGenericName {
        format!("{parentFolder}{}", toPascalCase(baseName))
    } else {
        baseName.to_string()
    }
}

fn toProjectPath(relativePath: &Path) -> String {
    let parts: Vec<String> = relativePath
        .iter()
        .map(|pathPart| pathPart.to_string_lossy().to_string())
        .collect();
    format!(
        "{SOURCE_DIRECTORY_NAME}{POSIX_SEPARATOR}{}",
        parts.join(POSIX_SEPARATOR)
    )
}

fn findFolderRoute(directories: &[String], settings: &Settings) -> Option<String> {
    directories
        .first()
        .map(|directory| directory.to_lowercase())
        .filter(|name| name != DEFAULT_ROUTE_NAME && settings.routes.contains_key(name.as_str()))
}

fn parseSourceFile(
    relativePath: &Path,
    settings: &Settings,
    warnings: &mut Vec<String>,
) -> Option<SourceFile> {
    let projectPath = toProjectPath(relativePath);
    let mut directories: Vec<String> = relativePath
        .iter()
        .map(|pathPart| pathPart.to_string_lossy().to_string())
        .collect();

    let fileName = directories.pop()?;
    let fileStem = fileName.strip_suffix(LUAU_EXTENSION)?;

    let isKnownRoute = |tag: &str| tag != DEFAULT_ROUTE_NAME && settings.routes.contains_key(tag);
    let parsedStem = parseStem(fileStem, &isKnownRoute);
    if let Some(warning) = &parsedStem.warning {
        warnings.push(format!("{projectPath}: {warning}"));
    }
    if parsedStem.baseName.is_empty() {
        return None;
    }

    let baseName = stripNativeScriptSuffix(&parsedStem.baseName);
    let folderRoute = findFolderRoute(&directories, settings);
    let routeFolderCount = usize::from(folderRoute.is_some());
    let folders: Vec<String> = directories
        .iter()
        .skip(routeFolderCount)
        .map(|directory| toPascalCase(directory))
        .collect();

    let parentFolder = folders.last().cloned().unwrap_or_default();
    let isInit = baseName == INIT_FILE_STEM;
    let instanceName = resolveInstanceName(&baseName, &parentFolder, isInit);
    if instanceName.is_empty() {
        return None;
    }

    let route = parsedStem
        .route
        .clone()
        .or(folderRoute)
        .unwrap_or_else(|| DEFAULT_ROUTE_NAME.to_string());

    Some(SourceFile {
        projectPath,
        directories,
        folders,
        instanceName,
        isInit,
        route,
        taggedRoute: parsedStem.route,
    })
}

fn isMappableSourcePath(relativePath: &Path, startupPaths: &HashSet<&str>) -> bool {
    let topFolder = relativePath
        .iter()
        .next()
        .and_then(|pathPart| pathPart.to_str())
        .unwrap_or("");

    let isLuauFile = relativePath.to_string_lossy().ends_with(LUAU_EXTENSION);
    let isStartupFile = topFolder == STARTUP_DIRECTORY_NAME
        || startupPaths.contains(toProjectPath(relativePath).as_str());

    isLuauFile && !isStartupFile
}

fn compareSourceFiles(left: &SourceFile, right: &SourceFile) -> std::cmp::Ordering {
    right
        .isInit
        .cmp(&left.isInit)
        .then_with(|| left.directories.len().cmp(&right.directories.len()))
        .then_with(|| left.projectPath.cmp(&right.projectPath))
}

fn listSourceFiles(
    sourceDirectory: &Path,
    settings: &Settings,
    warnings: &mut Vec<String>,
) -> Vec<SourceFile> {
    if !sourceDirectory.exists() {
        return Vec::new();
    }

    let startupPaths: HashSet<&str> = settings
        .startup
        .iter()
        .map(|script| script.path.as_str())
        .collect();

    let relativePaths: Vec<PathBuf> = WalkDir::new(sourceDirectory)
        .into_iter()
        .flatten()
        .filter(|entry| entry.file_type().is_file())
        .filter_map(|entry| {
            entry
                .path()
                .strip_prefix(sourceDirectory)
                .ok()
                .map(Path::to_path_buf)
        })
        .filter(|relativePath| isMappableSourcePath(relativePath, &startupPaths))
        .collect();

    let mut files: Vec<SourceFile> = relativePaths
        .iter()
        .filter_map(|relativePath| parseSourceFile(relativePath, settings, warnings))
        .collect();

    files.sort_by(compareSourceFiles);
    files
}

fn ensureFolder<'a>(
    treeRoot: &'a mut Value,
    folderNames: &[String],
) -> Result<&'a mut Map<String, Value>, String> {
    let mut current = treeRoot;
    for folderName in folderNames {
        let children = current
            .as_object_mut()
            .expect("Rice node must be an object");
        let child = children
            .entry(folderName.clone())
            .or_insert_with(folderNode);
        if child.get(SOURCE_PATH_KEY).is_some() {
            return Err(format!(
                "folder `{folderName}` collides with a script of the same name"
            ));
        }
        current = child;
    }
    Ok(current
        .as_object_mut()
        .expect("Rice node must be an object"))
}

fn insertNode(
    folder: &mut Map<String, Value>,
    instanceName: &str,
    node: Value,
) -> Result<(), String> {
    if folder.contains_key(instanceName) {
        return Err(format!(
            "`{instanceName}` is already taken by another file or folder"
        ));
    }
    folder.insert(instanceName.to_string(), node);
    Ok(())
}

fn isInsideClaimedDirectory(directories: &[String], claimedDirectories: &HashSet<String>) -> bool {
    (1..=directories.len()).any(|depth| {
        let ancestorPath = directories[..depth].join(POSIX_SEPARATOR);
        claimedDirectories.contains(&ancestorPath)
    })
}

fn insertInitFile(
    file: &SourceFile,
    targetTree: &mut Value,
    claimedDirectories: &mut HashSet<String>,
) -> Result<(), String> {
    let parentFolders = &file.folders[..file.folders.len().saturating_sub(1)];
    let parentFolder = ensureFolder(targetTree, parentFolders)?;
    let directoryPath = file
        .projectPath
        .rsplit_once(POSIX_SEPARATOR)
        .map(|(directory, _)| directory)
        .unwrap_or(SOURCE_DIRECTORY_NAME);

    insertNode(parentFolder, &file.instanceName, pathNode(directoryPath))?;
    claimedDirectories.insert(file.directories.join(POSIX_SEPARATOR));
    Ok(())
}

fn insertPlainFile(file: &SourceFile, targetTree: &mut Value) -> Result<(), String> {
    let parentFolder = ensureFolder(targetTree, &file.folders)?;
    insertNode(
        parentFolder,
        &file.instanceName,
        pathNode(&file.projectPath),
    )
}

fn mapSourceFiles(
    files: &[SourceFile],
    trees: &mut Trees,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) {
    let mut claimedDirectories: HashSet<String> = HashSet::new();

    for file in files {
        if isInsideClaimedDirectory(&file.directories, &claimedDirectories) {
            if file.taggedRoute.is_some() {
                warnings.push(format!(
                    "{}: tag is not routed because an init file claims this directory",
                    file.projectPath
                ));
            }
            continue;
        }

        let outcome = match trees.treeFor(&file.route) {
            Ok(targetTree) if file.isInit => {
                insertInitFile(file, targetTree, &mut claimedDirectories)
            }
            Ok(targetTree) => insertPlainFile(file, targetTree),
            Err(message) => Err(message),
        };

        if let Err(message) = outcome {
            errors.push(format!("{}: {message}", file.projectPath));
        }
    }
}

fn buildSourceTree(folders: &[String], startupScripts: &[(&str, &str)]) -> Value {
    let mut treeEntries = vec![(NODE_TYPE_KEY, Value::String("folder".to_string()))];
    for folderName in folders {
        treeEntries.push((folderName.as_str(), folderNode()));
    }

    if !startupScripts.is_empty() {
        let mut startupEntries = vec![(NODE_TYPE_KEY, Value::String("folder".to_string()))];
        for (instanceName, scriptPath) in startupScripts {
            startupEntries.push((*instanceName, pathNode(scriptPath)));
        }
        treeEntries.push((STARTUP_FOLDER_NAME, objectNode(startupEntries)));
    }

    objectNode(treeEntries)
}

fn buildTrees(settings: &Settings) -> Trees {
    let destinationByRoute: BTreeMap<String, String> = settings
        .routes
        .iter()
        .map(|(route, destination)| {
            (
                route.clone(),
                destinationSegments(destination).join(POSIX_SEPARATOR),
            )
        })
        .collect();

    let mut byDestination: BTreeMap<String, Value> = BTreeMap::new();
    for destination in destinationByRoute.values() {
        if byDestination.contains_key(destination) {
            continue;
        }

        let startupScripts: Vec<(&str, &str)> = settings
            .startup
            .iter()
            .filter(|script| {
                destinationByRoute.get(&script.route).map(String::as_str)
                    == Some(destination.as_str())
            })
            .map(|script| (script.name.as_str(), script.path.as_str()))
            .collect();

        byDestination.insert(
            destination.clone(),
            buildSourceTree(&settings.folders, &startupScripts),
        );
    }

    Trees {
        destinationByRoute,
        byDestination,
    }
}

fn findInitFile(directory: &Path) -> Option<PathBuf> {
    ["init.luau", "init.server.luau", "init.client.luau"]
        .iter()
        .map(|name| directory.join(name))
        .find(|path| path.is_file())
}

fn scriptClass(path: &Path) -> ScriptClass {
    let fileName = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let stem = fileName
        .strip_suffix(LUAU_EXTENSION)
        .or_else(|| fileName.strip_suffix(LUA_EXTENSION))
        .unwrap_or(fileName);
    let stem = stem.rsplit_once('@').map(|(base, _)| base).unwrap_or(stem);
    if stem.ends_with(".server") {
        ScriptClass::Server
    } else if stem.ends_with(".client") {
        ScriptClass::Client
    } else {
        ScriptClass::Module
    }
}

fn relativeSourcePath(root: &Path, path: &Path) -> Result<String, String> {
    let relativePath = path
        .strip_prefix(root)
        .map_err(|error| format!("source path is outside project root: {error}"))?;
    Ok(relativePath
        .iter()
        .map(|segment| segment.to_string_lossy().to_string())
        .collect::<Vec<_>>()
        .join(POSIX_SEPARATOR))
}

#[derive(Deserialize)]
struct WallyPackageProject {
    name: Option<String>,
    tree: Option<WallyPackageTree>,
}

#[derive(Deserialize)]
struct WallyPackageTree {
    #[serde(rename = "$path")]
    path: Option<String>,
}

fn wallyPackageEntry(directory: &Path, root: &Path) -> Result<Option<ProjectEntry>, String> {
    let projectPath = directory.join("default.project.json");
    let text = fs::read_to_string(&projectPath)
        .map_err(|error| format!("cannot read {}: {error}", projectPath.display()))?;
    let project: WallyPackageProject = serde_json::from_str(&text)
        .map_err(|error| format!("invalid {}: {error}", projectPath.display()))?;
    let relativeTreePath = project
        .tree
        .and_then(|tree| tree.path)
        .ok_or_else(|| format!("{} has no tree.$path", projectPath.display()))?;
    let relativeTreePath = Path::new(&relativeTreePath);
    if relativeTreePath.is_absolute()
        || relativeTreePath
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
    {
        return Err(format!(
            "{} contains an invalid $path",
            projectPath.display()
        ));
    }

    let treePath = directory.join(relativeTreePath);
    if !treePath.is_dir() {
        return Err(format!(
            "{} points to missing directory {}",
            projectPath.display(),
            treePath.display()
        ));
    }
    let name = project
        .name
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            directory
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
        })
        .ok_or_else(|| format!("{} has no project name", projectPath.display()))?;
    if let Some(initPath) = findInitFile(&treePath) {
        Ok(Some(ProjectEntry::Script {
            name,
            class: scriptClass(&initPath),
            source: relativeSourcePath(root, &initPath)?,
            children: directoryEntries(&treePath, root)?,
        }))
    } else {
        Ok(Some(ProjectEntry::Folder {
            name,
            children: directoryEntries(&treePath, root)?,
        }))
    }
}

fn directoryEntries(directory: &Path, root: &Path) -> Result<Vec<ProjectEntry>, String> {
    let entries = fs::read_dir(directory)
        .map_err(|error| format!("cannot read {}: {error}", directory.display()))?;
    let mut entries: Vec<_> = entries
        .map(|entry| entry.map_err(|error| error.to_string()))
        .collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());

    let mut children = Vec::new();
    let mut childNames = HashSet::new();
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let child = if path.is_dir() {
            if path.join("default.project.json").is_file() {
                let Some(packageEntry) = wallyPackageEntry(&path, root)? else {
                    continue;
                };
                packageEntry
            } else if let Some(initPath) = findInitFile(&path) {
                ProjectEntry::Script {
                    name,
                    class: scriptClass(&initPath),
                    source: relativeSourcePath(root, &initPath)?,
                    children: directoryEntries(&path, root)?,
                }
            } else {
                ProjectEntry::Folder {
                    name,
                    children: directoryEntries(&path, root)?,
                }
            }
        } else if let Some(stem) = name
            .strip_suffix(LUAU_EXTENSION)
            .or_else(|| name.strip_suffix(LUA_EXTENSION))
        {
            if stem == INIT_FILE_STEM || stem.starts_with("init.") {
                continue;
            }
            ProjectEntry::Script {
                name: stripNativeScriptSuffix(stem).to_string(),
                class: scriptClass(&path),
                source: relativeSourcePath(root, &path)?,
                children: Vec::new(),
            }
        } else {
            continue;
        };

        let childName = match &child {
            ProjectEntry::Folder { name, .. } | ProjectEntry::Script { name, .. } => name,
        };
        if !childNames.insert(childName.clone()) {
            return Err(format!(
                "multiple source entries map to `{}` in {}",
                childName,
                directory.display()
            ));
        }
        children.push(child);
    }
    Ok(children)
}

fn packageMounts(options: &TreeOptions, errors: &mut Vec<String>) -> Vec<ProjectMount> {
    let mut mounts = Vec::new();
    for (directoryName, route) in &options.settings.packages {
        let Some(destination) = options.settings.routes.get(route) else {
            errors.push(format!("packages.{directoryName}: unknown route `{route}`"));
            continue;
        };
        let directory = options.root.join(directoryName);
        if !directory.is_dir() {
            continue;
        }
        let mut at = destinationSegments(destination);
        at.extend(
            Path::new(directoryName)
                .components()
                .filter_map(|component| match component {
                    std::path::Component::Normal(segment) => {
                        Some(segment.to_string_lossy().to_string())
                    }
                    _ => None,
                }),
        );
        if at.iter().any(|segment| segment.is_empty()) || at.len() < 2 {
            errors.push(format!("packages.{directoryName}: invalid mount path"));
            continue;
        }
        match directoryEntries(&directory, &options.root) {
            Ok(entries) => mounts.push(ProjectMount { at, entries }),
            Err(error) => errors.push(format!("packages.{directoryName}: {error}")),
        }
    }
    mounts
}

fn projectEntry(
    name: &str,
    node: &Value,
    root: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<ProjectEntry>, String> {
    let object = node
        .as_object()
        .ok_or_else(|| format!("`{name}` is not a project entry"))?;

    if let Some(source) = object.get(SOURCE_PATH_KEY).and_then(Value::as_str) {
        let fullPath = root.join(source);
        if fullPath.is_dir() {
            let Some(initPath) = findInitFile(&fullPath) else {
                warnings.push(format!(
                    "{source}: directory mapping has no init script and was skipped"
                ));
                return Ok(None);
            };
            return Ok(Some(ProjectEntry::Script {
                name: name.to_string(),
                class: scriptClass(&initPath),
                source: relativeSourcePath(root, &initPath)?,
                children: directoryEntries(&fullPath, root)?,
            }));
        }
        if !fullPath.is_file() {
            warnings.push(format!(
                "{source}: configured source does not exist and was skipped"
            ));
            return Ok(None);
        }
        return Ok(Some(ProjectEntry::Script {
            name: name.to_string(),
            class: scriptClass(&fullPath),
            source: relativeSourcePath(root, &fullPath)?,
            children: Vec::new(),
        }));
    }

    let children = object
        .iter()
        .filter(|(key, _)| *key != NODE_TYPE_KEY && *key != SOURCE_PATH_KEY)
        .map(|(childName, child)| projectEntry(childName, child, root, warnings))
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    Ok(Some(ProjectEntry::Folder {
        name: name.to_string(),
        children,
    }))
}

fn buildRiceProject(
    options: &TreeOptions,
    trees: Trees,
    warnings: &mut Vec<String>,
    errors: &mut Vec<String>,
) -> RiceProject {
    let mut mounts = Vec::new();
    for (destination, sourceTree) in trees.byDestination {
        let mut at: Vec<String> = destination
            .split(POSIX_SEPARATOR)
            .filter(|segment| !segment.is_empty())
            .map(String::from)
            .collect();
        at.push(SOURCE_FOLDER_NAME.to_string());

        let Some(entries) = sourceTree.as_object() else {
            errors.push(format!("{destination}: invalid mount tree"));
            continue;
        };
        let entries = entries
            .iter()
            .filter(|(key, _)| *key != NODE_TYPE_KEY && *key != SOURCE_PATH_KEY)
            .map(|(name, node)| {
                projectEntry(name, node, &options.root, warnings)
                    .map(|entry| entry.map(|entry| (name.clone(), entry)))
                    .map_err(|error| format!("{destination}/{name}: {error}"))
            })
            .collect::<Result<Vec<_>, _>>();
        match entries {
            Ok(entries) => mounts.push(ProjectMount {
                at,
                entries: entries
                    .into_iter()
                    .flatten()
                    .map(|(_, entry)| entry)
                    .collect(),
            }),
            Err(error) => errors.push(error),
        }
    }

    RiceProject {
        format_version: 1,
        name: options.projectName.clone(),
        mounts,
    }
}

pub fn buildProject(options: &TreeOptions) -> Result<BuildOutput, Vec<String>> {
    let mut warnings: Vec<String> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    let files = listSourceFiles(&options.sourceDirectory, &options.settings, &mut warnings);

    let mut trees = buildTrees(&options.settings);
    mapSourceFiles(&files, &mut trees, &mut warnings, &mut errors);

    if !errors.is_empty() {
        errors.sort();
        return Err(errors);
    }

    let mut project = buildRiceProject(options, trees, &mut warnings, &mut errors);
    project.mounts.extend(packageMounts(options, &mut errors));
    project.mounts.sort_by(|left, right| left.at.cmp(&right.at));

    if !errors.is_empty() {
        errors.sort();
        return Err(errors);
    }

    warnings.sort();
    warnings.dedup();

    Ok(BuildOutput { project, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn findEntry<'a>(entries: &'a [ProjectEntry], name: &str) -> Option<&'a ProjectEntry> {
        for entry in entries {
            match entry {
                ProjectEntry::Folder {
                    name: entryName,
                    children,
                }
                | ProjectEntry::Script {
                    name: entryName,
                    children,
                    ..
                } => {
                    if entryName == name {
                        return Some(entry);
                    }
                    if let Some(found) = findEntry(children, name) {
                        return Some(found);
                    }
                }
            }
        }
        None
    }

    fn sourceFile(directories: &[&str], fileName: &str, route: &str, tagged: bool) -> SourceFile {
        let directoryNames: Vec<String> = directories.iter().map(|name| name.to_string()).collect();
        let folders = directoryNames
            .iter()
            .map(|name| toPascalCase(name))
            .collect::<Vec<String>>();
        let instanceName = fileName
            .trim_end_matches(".luau")
            .split('@')
            .next()
            .unwrap_or(fileName)
            .trim()
            .to_string();
        SourceFile {
            projectPath: format!("src/{}/{fileName}", directoryNames.join("/")),
            directories: directoryNames,
            folders,
            instanceName,
            isInit: false,
            route: route.to_string(),
            taggedRoute: tagged.then(|| route.to_string()),
        }
    }

    fn mapFiles(files: &[SourceFile]) -> (Vec<String>, Vec<String>) {
        let mut trees = buildTrees(&Settings::default());
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        mapSourceFiles(files, &mut trees, &mut warnings, &mut errors);
        (warnings, errors)
    }

    #[test]
    fn sameNameInSameTreeIsACollision() {
        let files = vec![
            sourceFile(&["features"], "a@server.luau", "server", true),
            sourceFile(&["features"], "a @server.luau", "server", true),
        ];
        assert_eq!(mapFiles(&files).1.len(), 1);
    }

    #[test]
    fn sameNameInDifferentTreesIsFine() {
        let files = vec![
            sourceFile(&["features"], "a@server.luau", "server", true),
            sourceFile(&["features"], "a@client.luau", "client", true),
            sourceFile(&["features"], "a.luau", "*", false),
        ];
        assert!(mapFiles(&files).1.is_empty());
    }

    #[test]
    fn routesSharingADestinationShareATree() {
        let mut settings = Settings::default();
        settings
            .routes
            .insert("gui".to_string(), "ReplicatedStorage".to_string());
        let mut trees = buildTrees(&settings);
        let files = vec![
            sourceFile(&["features"], "a@gui.luau", "gui", true),
            sourceFile(&["features"], "a.luau", "*", false),
        ];
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        mapSourceFiles(&files, &mut trees, &mut warnings, &mut errors);
        assert_eq!(errors.len(), 1);
    }

    #[test]
    fn nativeScriptSuffixIsStripped() {
        assert_eq!(stripNativeScriptSuffix("combat.server"), "combat");
        assert_eq!(stripNativeScriptSuffix("combat"), "combat");
    }

    #[test]
    fn wally_packages_are_added_as_service_mounts() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let uniqueId = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-wally-packages-{}-{uniqueId}",
            std::process::id()
        ));
        let packageDirectory = root.join("Packages");
        let dependencyDirectory = packageDirectory
            .join("_Index")
            .join("user_networking@0.1.1")
            .join("networking");
        let sourceDirectory = dependencyDirectory.join("src");
        fs::create_dir_all(&sourceDirectory).unwrap();
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            packageDirectory.join("Networking.lua"),
            "return require(script.Parent._Index)",
        )
        .unwrap();
        fs::write(
            dependencyDirectory.join("default.project.json"),
            r#"{"name":"networking","tree":{"$path":"src"}}"#,
        )
        .unwrap();
        fs::write(sourceDirectory.join("init.luau"), "return {}").unwrap();

        let output = buildProject(&TreeOptions {
            root: root.clone(),
            sourceDirectory: root.join("src"),
            projectName: "test".to_string(),
            settings: Settings::default(),
        })
        .unwrap();
        let packagesMount = output
            .project
            .mounts
            .iter()
            .find(|mount| mount.at == vec!["ReplicatedStorage".to_string(), "Packages".to_string()])
            .unwrap();
        assert!(matches!(
            findEntry(&packagesMount.entries, "Networking"),
            Some(ProjectEntry::Script {
                class: ScriptClass::Module,
                source,
                ..
            }) if source == "Packages/Networking.lua"
        ));
        let dependency = findEntry(&packagesMount.entries, "networking").unwrap();
        assert!(matches!(
            dependency,
            ProjectEntry::Script {
                class: ScriptClass::Module,
                source,
                ..
            } if source == "Packages/_Index/user_networking@0.1.1/networking/src/init.luau"
        ));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn taggedFilesAreModuleScriptsInTheirRoutedServices() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let uniqueId = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "feature-tree-routing-{}-{uniqueId}",
            std::process::id()
        ));
        let sourceDirectory = root.join("src");
        let featureDirectory = sourceDirectory.join("features");
        fs::create_dir_all(&featureDirectory).unwrap();
        fs::write(featureDirectory.join("test@server.luau"), "").unwrap();
        fs::write(featureDirectory.join("test@client.luau"), "").unwrap();

        let output = buildProject(&TreeOptions {
            root: root.clone(),
            sourceDirectory,
            projectName: "test".to_string(),
            settings: Settings::default(),
        })
        .unwrap();

        let serverMount = output
            .project
            .mounts
            .iter()
            .find(|mount| {
                mount.at
                    == vec![
                        "ServerScriptService".to_string(),
                        SOURCE_FOLDER_NAME.to_string(),
                    ]
            })
            .unwrap();
        let clientMount = output
            .project
            .mounts
            .iter()
            .find(|mount| {
                mount.at
                    == vec![
                        "StarterPlayer".to_string(),
                        "StarterPlayerScripts".to_string(),
                        SOURCE_FOLDER_NAME.to_string(),
                    ]
            })
            .unwrap();
        let serverNode = findEntry(&serverMount.entries, "test").unwrap();
        let clientNode = findEntry(&clientMount.entries, "test").unwrap();
        assert!(matches!(
            serverNode,
            ProjectEntry::Script {
                class: ScriptClass::Module,
                source,
                ..
            } if source == "src/features/test@server.luau"
        ));
        assert!(matches!(
            clientNode,
            ProjectEntry::Script {
                class: ScriptClass::Module,
                source,
                ..
            } if source == "src/features/test@client.luau"
        ));

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn initScriptsCanContainExplicitNestedRiceEntries() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let uniqueId = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "rice-init-routing-{}-{uniqueId}",
            std::process::id()
        ));
        let sourceDirectory = root.join("src");
        let nestedDirectory = sourceDirectory
            .join("features")
            .join("Combat")
            .join("Helpers");
        fs::create_dir_all(&nestedDirectory).unwrap();
        fs::write(
            sourceDirectory
                .join("features")
                .join("Combat")
                .join("init.server.luau"),
            "",
        )
        .unwrap();
        fs::write(nestedDirectory.join("Util.luau"), "").unwrap();

        let output = buildProject(&TreeOptions {
            root: root.clone(),
            sourceDirectory,
            projectName: "test".to_string(),
            settings: Settings::default(),
        })
        .unwrap();
        let mount = output
            .project
            .mounts
            .iter()
            .find(|mount| {
                mount.at
                    == vec![
                        "ReplicatedStorage".to_string(),
                        SOURCE_FOLDER_NAME.to_string(),
                    ]
            })
            .unwrap();
        let combat = findEntry(&mount.entries, "Combat").unwrap();
        assert!(matches!(
            combat,
            ProjectEntry::Script {
                class: ScriptClass::Server,
                source,
                children,
                ..
            } if source == "src/features/Combat/init.server.luau"
                && findEntry(children, "Util").is_some()
        ));

        fs::remove_dir_all(root).unwrap();
    }
}
