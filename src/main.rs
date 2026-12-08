#![allow(non_snake_case, non_upper_case_globals)]

mod ConfigFile;
mod Routing;
mod SourceTree;
mod sync;

use clap::Parser;
use notify::{RecursiveMode, Watcher};
use notify_debouncer_mini::{new_debouncer, DebouncedEvent};
use std::collections::HashSet;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc::channel;
use std::thread;
use std::time::{Duration, Instant};
use ConfigFile::{
    defaultSettingsJson, loadSettings, Settings, CONFIG_FILE_NAME, DEFAULT_CLIENT_ENTRY_PATH,
    DEFAULT_MOUNT_UI_PATH, DEFAULT_SERVER_ENTRY_PATH,
};
use SourceTree::{buildProject, buildSourcemap, TreeOptions};

const LuauBareExtension: &str = "luau";
const DebounceMilliseconds: u64 = 200;
const MaxFailureDetailLines: usize = 6;
const MillisecondsPerSecond: u128 = 1000;
const TEMPORARY_SUFFIX: &str = ".tmp";

const ProjectFileName: &str = "rice.project.json";
const SourcemapFileName: &str = "sourcemap.json";
const GitignoreFileName: &str = ".gitignore";
const GitkeepFileName: &str = ".gitkeep";

const SourceDirectoryName: &str = "src";
const MountUiPath: &str = DEFAULT_MOUNT_UI_PATH;
const ClientEntryPath: &str = DEFAULT_CLIENT_ENTRY_PATH;
const ServerEntryPath: &str = DEFAULT_SERVER_ENTRY_PATH;

const DefaultProjectName: &str = "roblox-project";
const DefaultWallyScope: &str = "scope";
const UnixUsernameVariable: &str = "USER";
const WindowsUsernameVariable: &str = "USERNAME";
const NoColorVariable: &str = "NO_COLOR";
const DefaultSyncPort: u16 = 34872;

const ProgramWally: &str = "wally";
const GitignoreEntries: &[&str] = &[
    "Packages/",
    "ServerPackages/",
    "*.rbxl",
    "*.rbxlx",
    "*.rbxl.lock",
    "*.rbxlx.lock",
];

const AnsiBold: u8 = 1;
const AnsiDim: u8 = 2;
const AnsiRed: u8 = 31;
const AnsiGreen: u8 = 32;
const AnsiYellow: u8 = 33;
const AnsiCyan: u8 = 36;

const SuccessIcon: &str = "✔";
const SkipIcon: &str = "○";
const FailureIcon: &str = "✖";
const WarningIcon: &str = "!";

const MountUiTemplate: &str =
    "--!strict\n-- Mount your UI here (called from Client.client.luau)\nreturn function() end\n";
const WallyRegistryUrl: &str = "https://github.com/UpliftGames/wally-index";

#[derive(Parser, Debug)]
#[command(
    name = "rice",
    version,
    about = "Native Roblox project generation and bidirectional Studio sync"
)]
struct CliArguments {
    #[arg(help = "Project name (defaults to current folder name)")]
    Name: Option<String>,

    #[arg(long = "scope", help = "Wally package scope (defaults to OS username)")]
    Scope: Option<String>,

    #[arg(long = "sync", help = "Only regenerate rice.project.json from src/")]
    Sync: bool,

    #[arg(
        long = "watch",
        help = "Force watching even if rice.json sets watch to false"
    )]
    Watch: bool,

    #[arg(long = "force", help = "Overwrite scaffold files that already exist")]
    Force: bool,

    #[arg(long = "skip-install", help = "Don't run `wally install`")]
    SkipInstall: bool,

    #[arg(
        long = "once",
        help = "Generate once and exit instead of watching (watching is on by default)"
    )]
    once: bool,

    #[arg(
        long = "no-studio-sync",
        help = "Only watch and regenerate rice.project.json"
    )]
    NoStudioSync: bool,

    #[arg(long = "port", default_value_t = DefaultSyncPort, help = "Local Studio sync server port")]
    Port: u16,
}

struct ProjectConfig {
    Root: PathBuf,
    SourceDirectory: PathBuf,
    ProjectName: String,
    WallyScope: String,
    IsSyncOnly: bool,
    IsWatching: bool,
    ShouldForce: bool,
    ShouldSkipInstall: bool,
    ShouldStartStudioSync: bool,
    SyncPort: u16,
    settings: Settings,
}

impl ProjectConfig {
    fn FromArguments(Arguments: CliArguments) -> io::Result<Self> {
        let Root = env::current_dir()?;
        let SourceDirectory = Root.join(SourceDirectoryName);

        let FolderName = Root
            .file_name()
            .and_then(|Name| Name.to_str())
            .unwrap_or(DefaultProjectName)
            .to_string();
        let LoadedSettings = loadSettings(&Root).map_err(|ConfigErrors| {
            io::Error::new(io::ErrorKind::InvalidData, ConfigErrors.join("\n"))
        })?;
        let ProjectName = Arguments
            .Name
            .or_else(|| LoadedSettings.projectName.clone())
            .unwrap_or(FolderName);

        let RawScope = Arguments.Scope.unwrap_or_else(ReadUsername);
        let ScopeSlug = ToSlug(&RawScope);
        let WallyScope = if ScopeSlug.is_empty() {
            DefaultWallyScope.to_string()
        } else {
            ScopeSlug
        };

        Ok(Self {
            Root,
            SourceDirectory,
            ProjectName,
            WallyScope,
            IsSyncOnly: Arguments.Sync || Arguments.Watch,
            IsWatching: !Arguments.once && (Arguments.Watch || LoadedSettings.watch),
            ShouldForce: Arguments.Force,
            ShouldSkipInstall: Arguments.SkipInstall,
            ShouldStartStudioSync: !Arguments.NoStudioSync,
            SyncPort: Arguments.Port,
            settings: LoadedSettings,
        })
    }

    fn toTreeOptions(&self) -> TreeOptions {
        TreeOptions {
            root: self.Root.clone(),
            sourceDirectory: self.SourceDirectory.clone(),
            projectName: self.ProjectName.clone(),
            settings: self.settings.clone(),
        }
    }
}

fn ReadUsername() -> String {
    env::var(UnixUsernameVariable)
        .or_else(|_| env::var(WindowsUsernameVariable))
        .unwrap_or_else(|_| DefaultWallyScope.to_string())
}

fn ToSlug(Text: &str) -> String {
    let mut Slug = String::new();
    let mut EndsWithDash = false;

    for Character in Text.to_lowercase().chars() {
        let IsAllowed = Character.is_ascii_alphanumeric() || Character == '_' || Character == '-';
        if IsAllowed {
            Slug.push(Character);
            EndsWithDash = false;
        } else if !EndsWithDash && !Slug.is_empty() {
            Slug.push('-');
            EndsWithDash = true;
        }
    }

    Slug.trim_matches('-').to_string()
}

struct TerminalStyle {
    IsColorEnabled: bool,
}

impl TerminalStyle {
    fn Detect() -> Self {
        let IsTerminal = io::stdout().is_terminal();
        let IsColorDisabled = env::var_os(NoColorVariable).is_some();
        Self {
            IsColorEnabled: IsTerminal && !IsColorDisabled,
        }
    }

    fn Paint(&self, Code: u8, Text: &str) -> String {
        if self.IsColorEnabled {
            format!("\x1b[{Code}m{Text}\x1b[0m")
        } else {
            Text.to_string()
        }
    }

    fn Bold(&self, Text: &str) -> String {
        self.Paint(AnsiBold, Text)
    }

    fn Dim(&self, Text: &str) -> String {
        self.Paint(AnsiDim, Text)
    }

    fn Red(&self, Text: &str) -> String {
        self.Paint(AnsiRed, Text)
    }

    fn Green(&self, Text: &str) -> String {
        self.Paint(AnsiGreen, Text)
    }

    fn Yellow(&self, Text: &str) -> String {
        self.Paint(AnsiYellow, Text)
    }

    fn Cyan(&self, Text: &str) -> String {
        self.Paint(AnsiCyan, Text)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StepStatus {
    Succeeded,
    Skipped,
    Failed,
}

struct StepResult {
    Status: StepStatus,
    Note: Option<String>,
    Details: Vec<String>,
}

impl StepResult {
    fn Succeeded() -> Self {
        Self {
            Status: StepStatus::Succeeded,
            Note: None,
            Details: Vec::new(),
        }
    }

    fn Skipped(Note: impl Into<String>) -> Self {
        Self {
            Status: StepStatus::Skipped,
            Note: Some(Note.into()),
            Details: Vec::new(),
        }
    }

    fn Failed(Note: Option<String>, Details: Vec<String>) -> Self {
        Self {
            Status: StepStatus::Failed,
            Note,
            Details,
        }
    }

    fn FailedWithError(Note: impl Into<String>, Error: impl ToString) -> Self {
        Self::Failed(Some(Note.into()), vec![Error.to_string()])
    }
}

fn FormatDuration(Elapsed: Duration) -> String {
    let Milliseconds = Elapsed.as_millis();
    if Milliseconds < MillisecondsPerSecond {
        format!("{Milliseconds}ms")
    } else {
        format!("{:.1}s", Elapsed.as_secs_f64())
    }
}

fn RunStep<TaskFn>(
    Label: &str,
    Style: &TerminalStyle,
    FailureCount: &mut usize,
    Task: TaskFn,
) -> StepResult
where
    TaskFn: FnOnce() -> StepResult,
{
    let StartedAt = Instant::now();
    let Outcome = Task();
    let Elapsed = Style.Dim(&FormatDuration(StartedAt.elapsed()));

    if Outcome.Status == StepStatus::Failed {
        *FailureCount += 1;
    }

    let Icon = match Outcome.Status {
        StepStatus::Succeeded => Style.Green(SuccessIcon),
        StepStatus::Skipped => Style.Dim(SkipIcon),
        StepStatus::Failed => Style.Red(FailureIcon),
    };

    let NoteText = match &Outcome.Note {
        Some(Note) => format!(" {}", Style.Dim(Note)),
        None => String::new(),
    };

    println!("{Icon} {Label}{NoteText} {Elapsed}");
    for Line in &Outcome.Details {
        println!("  {}", Style.Dim(Line));
    }

    Outcome
}

struct CommandOutput {
    IsSuccess: bool,
    Text: String,
}

#[cfg(target_os = "windows")]
fn BuildCommand(Program: &str, Arguments: &[&str]) -> Command {
    // cmd /C lets the Wally command shim resolve.
    let mut ShellCommand = Command::new("cmd");
    ShellCommand.arg("/C").arg(Program).args(Arguments);
    ShellCommand
}

#[cfg(not(target_os = "windows"))]
fn BuildCommand(Program: &str, Arguments: &[&str]) -> Command {
    let mut DirectCommand = Command::new(Program);
    DirectCommand.args(Arguments);
    DirectCommand
}

fn RunCommand(
    Program: &str,
    Arguments: &[&str],
    WorkingDirectory: &Path,
    ShouldInheritOutput: bool,
) -> CommandOutput {
    let mut ChildCommand = BuildCommand(Program, Arguments);
    ChildCommand.current_dir(WorkingDirectory);

    if ShouldInheritOutput {
        RunInheritingOutput(ChildCommand)
    } else {
        RunCapturingOutput(ChildCommand)
    }
}

fn RunInheritingOutput(mut ChildCommand: Command) -> CommandOutput {
    ChildCommand
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    match ChildCommand.status() {
        Ok(ExitStatus) => CommandOutput {
            IsSuccess: ExitStatus.success(),
            Text: String::new(),
        },
        Err(RunError) => CommandOutput {
            IsSuccess: false,
            Text: RunError.to_string(),
        },
    }
}

fn RunCapturingOutput(mut ChildCommand: Command) -> CommandOutput {
    match ChildCommand.output() {
        Ok(Captured) => {
            let mut CombinedText = String::from_utf8_lossy(&Captured.stdout).to_string();
            CombinedText.push_str(&String::from_utf8_lossy(&Captured.stderr));
            CommandOutput {
                IsSuccess: Captured.status.success(),
                Text: CombinedText,
            }
        }
        Err(RunError) => CommandOutput {
            IsSuccess: false,
            Text: RunError.to_string(),
        },
    }
}

fn ToStepResult(Output: CommandOutput) -> StepResult {
    if Output.IsSuccess {
        return StepResult::Succeeded();
    }

    let NonEmptyLines: Vec<String> = Output
        .Text
        .lines()
        .map(str::trim)
        .filter(|Line| !Line.is_empty())
        .map(String::from)
        .collect();

    let SkippedLineCount = NonEmptyLines.len().saturating_sub(MaxFailureDetailLines);
    let LastLines = NonEmptyLines.into_iter().skip(SkippedLineCount).collect();

    StepResult::Failed(None, LastLines)
}

fn IsToolAvailable(Tool: &str, WorkingDirectory: &Path) -> bool {
    RunCommand(Tool, &["--version"], WorkingDirectory, false).IsSuccess
}

fn ReadRelative(Root: &Path, RelativePath: &str) -> Option<String> {
    fs::read_to_string(Root.join(RelativePath)).ok()
}

fn WriteRelative(
    Root: &Path,
    RelativePath: &str,
    Content: &str,
    ShouldOverwrite: bool,
) -> io::Result<bool> {
    if let Some(ExistingContent) = ReadRelative(Root, RelativePath) {
        if ExistingContent == Content || !ShouldOverwrite {
            return Ok(false);
        }
    }

    let FullPath = Root.join(RelativePath);
    if let Some(ParentDirectory) = FullPath.parent() {
        fs::create_dir_all(ParentDirectory)?;
    }
    fs::write(FullPath, Content)?;
    Ok(true)
}

fn writeAtomically(root: &Path, relativePath: &str, content: &str) -> io::Result<bool> {
    if ReadRelative(root, relativePath).as_deref() == Some(content) {
        return Ok(false);
    }

    let temporaryPath = root.join(format!("{relativePath}{TEMPORARY_SUFFIX}"));
    fs::write(&temporaryPath, content)?;
    if let Err(renameError) = fs::rename(&temporaryPath, root.join(relativePath)) {
        let _ = fs::remove_file(&temporaryPath);
        return Err(renameError);
    }
    Ok(true)
}

fn AppendToGitignore(Root: &Path, Entries: &[&str]) -> io::Result<()> {
    let ExistingContent = ReadRelative(Root, GitignoreFileName).unwrap_or_default();
    let PresentLines: HashSet<&str> = ExistingContent.lines().map(str::trim).collect();

    let MissingEntries: Vec<&str> = Entries
        .iter()
        .copied()
        .filter(|Entry| !PresentLines.contains(Entry))
        .collect();

    if MissingEntries.is_empty() {
        return Ok(());
    }

    let mut GitignoreFile = OpenOptions::new()
        .create(true)
        .append(true)
        .open(Root.join(GitignoreFileName))?;

    let NeedsLeadingNewline = !ExistingContent.is_empty() && !ExistingContent.ends_with('\n');
    if NeedsLeadingNewline {
        writeln!(GitignoreFile)?;
    }
    for Entry in MissingEntries {
        writeln!(GitignoreFile, "{Entry}")?;
    }

    Ok(())
}

fn BuildScaffoldFiles(Config: &ProjectConfig) -> Vec<(&'static str, String)> {
    let ProjectName = &Config.ProjectName;

    let ServerEntry =
        format!("--!strict\n-- Server entry point\nprint(\"[{ProjectName}] server started\")\n");
    let ClientEntry =
        format!("--!strict\n-- Client entry point\nprint(\"[{ProjectName}] client started\")\n");
    let WallyManifest = format!(
        "[package]\nname = \"{}/{}\"\nversion = \"1.0.0\"\nregistry = \"{WallyRegistryUrl}\"\nrealm = \"shared\"\nprivate = true\n\n[dependencies]\n\n[server-dependencies]\n",
        Config.WallyScope,
        ToSlug(ProjectName)
    );

    vec![
        ("src/features/.gitkeep", String::new()),
        ("src/core/.gitkeep", String::new()),
        ("src/game/.gitkeep", String::new()),
        (ServerEntryPath, ServerEntry),
        (ClientEntryPath, ClientEntry),
        (MountUiPath, MountUiTemplate.to_string()),
        ("stylua.toml", "indent_type = \"Tabs\"\n".to_string()),
        ("selene.toml", "std = \"roblox\"\n".to_string()),
        ("wally.toml", WallyManifest),
        (CONFIG_FILE_NAME, defaultSettingsJson()),
    ]
}

struct ScaffoldTally {
    CreatedPaths: Vec<String>,
    KeptCount: usize,
}

fn CreatePackageDirectories(Config: &ProjectConfig) -> io::Result<()> {
    for DirectoryName in Config.settings.packages.keys() {
        fs::create_dir_all(Config.Root.join(DirectoryName))?;
    }
    Ok(())
}

fn WriteScaffoldFiles(Config: &ProjectConfig) -> Result<ScaffoldTally, StepResult> {
    let mut Tally = ScaffoldTally {
        CreatedPaths: Vec::new(),
        KeptCount: 0,
    };

    for (RelativePath, Content) in BuildScaffoldFiles(Config) {
        match WriteRelative(&Config.Root, RelativePath, &Content, Config.ShouldForce) {
            Ok(true) => Tally.CreatedPaths.push(RelativePath.to_string()),
            Ok(false) => Tally.KeptCount += 1,
            Err(WriteError) => {
                return Err(StepResult::FailedWithError(
                    format!("failed writing {RelativePath}"),
                    WriteError,
                ));
            }
        }
    }

    Ok(Tally)
}

fn Scaffold(Config: &ProjectConfig) -> StepResult {
    if let Err(DirectoryError) = CreatePackageDirectories(Config) {
        return StepResult::FailedWithError("mkdir failed", DirectoryError);
    }

    let Tally = match WriteScaffoldFiles(Config) {
        Ok(WrittenTally) => WrittenTally,
        Err(Failure) => return Failure,
    };

    if let Err(GitignoreError) = AppendToGitignore(&Config.Root, GitignoreEntries) {
        return StepResult::FailedWithError(
            format!("failed updating {GitignoreFileName}"),
            GitignoreError,
        );
    }

    SummarizeScaffold(Tally)
}

fn SummarizeScaffold(Tally: ScaffoldTally) -> StepResult {
    let Status = if Tally.CreatedPaths.is_empty() {
        StepStatus::Skipped
    } else {
        StepStatus::Succeeded
    };

    let Note = if Tally.KeptCount > 0 {
        format!(
            "{} created, {} kept",
            Tally.CreatedPaths.len(),
            Tally.KeptCount
        )
    } else {
        format!("{} created", Tally.CreatedPaths.len())
    };

    let Details: Vec<String> = Tally
        .CreatedPaths
        .into_iter()
        .filter(|CreatedPath| !CreatedPath.ends_with(GitkeepFileName))
        .collect();

    StepResult {
        Status,
        Note: Some(Note),
        Details,
    }
}

fn WriteProjectFile(Config: &ProjectConfig) -> StepResult {
    let output = match buildProject(&Config.toTreeOptions()) {
        Ok(output) => output,
        Err(errors) => return StepResult::Failed(Some("not written".into()), errors),
    };

    let sourcemap = match buildSourcemap(&output.project) {
        Ok(sourcemap) => sourcemap,
        Err(error) => return StepResult::FailedWithError("invalid sourcemap", error),
    };

    let mut projectJson = match serde_json::to_string_pretty(&output.project) {
        Ok(json) => json,
        Err(jsonError) => return StepResult::FailedWithError("JSON error", jsonError),
    };
    projectJson.push('\n');

    let mut sourcemapJson = match serde_json::to_string_pretty(&sourcemap) {
        Ok(json) => json,
        Err(jsonError) => return StepResult::FailedWithError("sourcemap JSON error", jsonError),
    };
    sourcemapJson.push('\n');

    let projectChanged = match writeAtomically(&Config.Root, ProjectFileName, &projectJson) {
        Ok(changed) => changed,
        Err(writeError) => {
            return StepResult::FailedWithError(
                format!("failed writing {ProjectFileName}"),
                writeError,
            )
        }
    };
    let sourcemapChanged = match writeAtomically(&Config.Root, SourcemapFileName, &sourcemapJson) {
        Ok(changed) => changed,
        Err(writeError) => {
            return StepResult::FailedWithError(
                format!("failed writing {SourcemapFileName}"),
                writeError,
            )
        }
    };

    let mut result = if projectChanged || sourcemapChanged {
        StepResult::Succeeded()
    } else {
        StepResult::Skipped("unchanged")
    };
    result.Details = output.warnings;
    result
}

fn InstallWallyPackages(Config: &ProjectConfig, Style: &TerminalStyle, FailureCount: &mut usize) {
    let IsWallyAvailable = IsToolAvailable(ProgramWally, &Config.Root);

    RunStep("wally install", Style, FailureCount, || {
        if !IsWallyAvailable {
            return StepResult::Skipped("wally not available");
        }
        ToStepResult(RunCommand(ProgramWally, &["install"], &Config.Root, false))
    });

    if IsWallyAvailable {
        let _ = WriteProjectFile(Config);
    }
}

fn SetupToolchain(Config: &ProjectConfig, Style: &TerminalStyle, FailureCount: &mut usize) {
    InstallWallyPackages(Config, Style, FailureCount);
}

fn isPackagePath(changedPath: &Path, config: &ProjectConfig) -> bool {
    config
        .settings
        .packages
        .keys()
        .any(|directoryName| changedPath.starts_with(config.Root.join(directoryName)))
}

fn isConfigPath(changedPath: &Path) -> bool {
    changedPath.file_name().and_then(|name| name.to_str()) == Some(CONFIG_FILE_NAME)
}

fn IsRelevantPath(ChangedPath: &Path, Config: &ProjectConfig) -> bool {
    if !ChangedPath.starts_with(&Config.SourceDirectory) {
        return isPackagePath(ChangedPath, Config);
    }

    let extension = ChangedPath.extension().and_then(|text| text.to_str());
    extension == Some(LuauBareExtension) || !ChangedPath.is_file()
}

fn HasRelevantEvent(Events: &[DebouncedEvent], Config: &ProjectConfig) -> bool {
    Events
        .iter()
        .any(|Event| IsRelevantPath(&Event.path, Config))
}

#[derive(Default)]
struct BatchChange {
    sourceChanged: bool,
    configChanged: bool,
}

impl BatchChange {
    fn merge(&mut self, other: BatchChange) {
        self.sourceChanged |= other.sourceChanged;
        self.configChanged |= other.configChanged;
    }
}

fn classifyBatch(
    batch: Result<Vec<DebouncedEvent>, notify::Error>,
    config: &ProjectConfig,
    style: &TerminalStyle,
) -> BatchChange {
    match batch {
        Ok(events) => BatchChange {
            sourceChanged: HasRelevantEvent(&events, config),
            configChanged: events.iter().any(|event| isConfigPath(&event.path)),
        },
        Err(watchError) => {
            println!("{} Watch error: {watchError:?}", style.Red(FailureIcon));
            BatchChange::default()
        }
    }
}

fn reloadSettings(config: &mut ProjectConfig, style: &TerminalStyle) -> bool {
    match loadSettings(&config.Root) {
        Ok(settings) => {
            config.settings = settings;
            println!("\n{} {CONFIG_FILE_NAME} reloaded", style.Cyan("●"));
            true
        }
        Err(errors) => {
            println!(
                "\n{} {CONFIG_FILE_NAME} is invalid, keeping previous settings",
                style.Red(FailureIcon)
            );
            for error in errors {
                println!("  {}", style.Dim(&error));
            }
            false
        }
    }
}

fn RegisterWatchTargets(
    FileWatcher: &mut dyn Watcher,
    Config: &ProjectConfig,
    Style: &TerminalStyle,
) {
    let mut WatchTargets = vec![
        (Config.SourceDirectory.clone(), RecursiveMode::Recursive),
        (Config.Root.clone(), RecursiveMode::NonRecursive),
    ];
    for PackageDirectory in Config.settings.packages.keys() {
        WatchTargets.push((
            Config.Root.join(PackageDirectory),
            RecursiveMode::NonRecursive,
        ));
    }

    for (Directory, Mode) in WatchTargets {
        if !Directory.exists() {
            continue;
        }
        if let Err(WatchError) = FileWatcher.watch(&Directory, Mode) {
            println!(
                "{} could not watch {}: {WatchError}",
                Style.Yellow(WarningIcon),
                Directory.display()
            );
        }
    }
}

fn RegenerateAfterChange(Config: &ProjectConfig, Style: &TerminalStyle, FailureCount: &mut usize) {
    let Outcome = WriteProjectFile(Config);
    if Outcome.Status == StepStatus::Skipped {
        return;
    }

    println!("\n{}", Style.Dim("src changed"));
    RunStep(
        &format!("Regenerate {ProjectFileName} and {SourcemapFileName}"),
        Style,
        FailureCount,
        || Outcome,
    );
}

fn WatchProject(Config: &mut ProjectConfig, Style: &TerminalStyle, FailureCount: &mut usize) {
    let (Sender, Receiver) = channel();
    let mut Debouncer = match new_debouncer(Duration::from_millis(DebounceMilliseconds), Sender) {
        Ok(CreatedDebouncer) => CreatedDebouncer,
        Err(DebouncerError) => {
            eprintln!(
                "{} Failed to initialize watcher: {DebouncerError}",
                Style.Red(FailureIcon)
            );
            return;
        }
    };

    RegisterWatchTargets(Debouncer.watcher(), Config, Style);

    println!(
        "\n{} Watching {} {}",
        Style.Cyan("●"),
        Style.Bold("src/"),
        Style.Dim("(Ctrl+C to stop)")
    );

    while let Ok(firstBatch) = Receiver.recv() {
        let mut change = classifyBatch(firstBatch, Config, Style);
        while let Ok(pendingBatch) = Receiver.try_recv() {
            change.merge(classifyBatch(pendingBatch, Config, Style));
        }

        let isConfigApplied = change.configChanged && reloadSettings(Config, Style);
        if change.sourceChanged || isConfigApplied {
            RegenerateAfterChange(Config, Style, FailureCount);
        }
    }
}

fn PrintHeader(Config: &ProjectConfig, Style: &TerminalStyle) {
    println!(
        "\n{} {} {}  {}\n",
        Style.Bold(&Style.Cyan("rice")),
        Style.Dim("›"),
        Style.Bold(&Config.ProjectName),
        Style.Dim(&Config.Root.display().to_string())
    );
}

fn PrintSummary(Config: &ProjectConfig, Style: &TerminalStyle, FailureCount: usize, Elapsed: &str) {
    if FailureCount > 0 {
        let Plural = if FailureCount > 1 { "s" } else { "" };
        println!(
            "\n{} Finished with {FailureCount} problem{Plural} in {Elapsed}",
            Style.Yellow(WarningIcon)
        );
    } else {
        println!(
            "\n{} {} in {Elapsed}",
            Style.Green(SuccessIcon),
            Style.Bold("Done")
        );
    }

    if !Config.IsSyncOnly {
        println!(
            "  {}  {}",
            Style.Dim("next"),
            Style.Cyan("connect to RiceSync in Roblox Studio")
        );
        if !Config.IsWatching {
            println!(
                "  {}  re-run without {} to keep syncing after .luau files change",
                Style.Dim("tip "),
                Style.Cyan("--once")
            );
        }
    }
    println!();
}

fn main() -> ExitCode {
    let StartedAt = Instant::now();
    let Style = TerminalStyle::Detect();
    let mut FailureCount: usize = 0;

    let mut Config = match ProjectConfig::FromArguments(CliArguments::parse()) {
        Ok(LoadedConfig) => LoadedConfig,
        Err(ConfigError) => {
            eprintln!("\n{} {ConfigError}", Style.Red(FailureIcon));
            return ExitCode::FAILURE;
        }
    };

    PrintHeader(&Config, &Style);

    if !Config.IsSyncOnly {
        RunStep("Scaffold project", &Style, &mut FailureCount, || {
            Scaffold(&Config)
        });
    }

    let ProjectGeneration = WriteProjectFile(&Config);
    let HasValidProject = ProjectGeneration.Status != StepStatus::Failed;
    RunStep(
        &format!("Generate {ProjectFileName} and {SourcemapFileName}"),
        &Style,
        &mut FailureCount,
        || ProjectGeneration,
    );

    let ShouldInstallTools = !Config.IsSyncOnly && !Config.ShouldSkipInstall;
    if ShouldInstallTools {
        SetupToolchain(&Config, &Style, &mut FailureCount);
    }

    PrintSummary(
        &Config,
        &Style,
        FailureCount,
        &FormatDuration(StartedAt.elapsed()),
    );

    if Config.IsWatching {
        if !HasValidProject {
            eprintln!(
                "{} Studio sync was not started because project generation failed",
                Style.Red(FailureIcon)
            );
            return ExitCode::FAILURE;
        }
        if Config.ShouldStartStudioSync {
            let projectFile = Config.Root.join(ProjectFileName);
            let port = Config.SyncPort;
            let (readySender, readyReceiver) = channel();
            thread::spawn(move || {
                let result = sync::run(projectFile, port, readySender.clone());
                if let Err(error) = result {
                    let _ = readySender.send(Err(error.clone()));
                    eprintln!("Rice Studio sync stopped: {error}");
                }
            });
            match readyReceiver.recv() {
                Ok(Ok(())) => println!("Studio plugin: http://127.0.0.1:{port}"),
                Ok(Err(error)) => {
                    eprintln!("{} {error}", Style.Red(FailureIcon));
                    return ExitCode::FAILURE;
                }
                Err(_) => {
                    eprintln!(
                        "{} Studio sync server stopped during startup",
                        Style.Red(FailureIcon)
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
        WatchProject(&mut Config, &Style, &mut FailureCount);
        return ExitCode::SUCCESS;
    }

    if FailureCount > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}
