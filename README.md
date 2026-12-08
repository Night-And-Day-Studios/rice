# Rice

Rice is a Rust CLI for bidirectional Roblox Studio synchronization. Studio is
the canonical state: the plugin sends a complete snapshot before Rice accepts
filesystem edits, so a first connection always reconciles local files from
Studio rather than pushing stale files into the place.

## Sync model

1. `rice serve` binds only to `127.0.0.1`, creates a bearer token, loads the
   Rojo project tree, and starts a recursive file watcher.
2. The Studio plugin sends the DataModel in bounded chunks. Rice validates the
   snapshot, updates existing routed files in place, writes new instances under
   the longest matching Rojo/source mount, and removes tracked files absent
   from Studio. No filesystem commands are sent before this completes.
3. After the handshake, Studio changes are serialized to disk. Filesystem
   changes are queued for the plugin to apply. Each direction is origin-tagged
   in the sync state; SHA-256 hashes suppress the filesystem notifications
   caused by Rice's own Studio-originated writes. Plugin-applied edits are
   followed by a fresh Studio snapshot so they are not echoed back.
4. Instance paths are kept as DataModel segment arrays, not dotted strings.
   The registry maps both `DataPath -> disk path` and disk path -> `DataPath`.
   An existing `@` mapping wins for that instance, so Studio edits update the
   routed file rather than creating a second copy.

The HTTP API is deliberately local-only and token-authenticated. Keep the token
out of source control. The plugin polls every 500 ms; it also periodically
compares the DataModel, while `Instance.Changed` captures additional serializable
properties. Rice uses its own JSON protocol; the stock Rojo Studio plugin is not
wire-compatible with `rice serve`.

## Rojo and routing

Rice reads the standard `.project.json` `tree` and `$path` layout to build the
path registry. `rice build -o game.rbxl` merges routed files into a temporary
Rojo project and delegates building to the installed `rojo build`, preserving
Rojo's own support for project files, `.model.json`, `.meta.json`, `.rbxm`,
`.rbxmx`, and standard `.rbxl`/`.rbxm` output formats.

Shared code should be ordinary ModuleScripts under the ReplicatedStorage mount;
it does not need `@ReplicatedStorage`. Rice encourages a module-first layout:
server/client entry scripts should stay thin and require ModuleScripts. Without
a Rojo project file, files under `project.source` map beneath
`project.default_destination`, so put shared modules directly under that source
root or adjust the destination.

The built-in routes are case-sensitive:

| Route | DataModel destination |
| --- | --- |
| `@server` | `ServerScriptService` |
| `@client` | `StarterPlayer/StarterPlayerScripts` |

A custom alias can be added under `[aliases]`. Routes can be directory markers
such as `src/@server/Handlers/Player.luau` or filename suffixes such as
`Player@server.server.luau`. The route marker is removed from the Roblox
instance name. Unmarked files follow the ordinary Rojo project tree; without a
Rojo project file, they map beneath the configured default destination.

The live bridge serializes Luau sources, Rojo metadata, and simple `.model.json`
instances. It does not yet provide full live-sync parity for CSV localization
tables, binary/XML model contents, every Roblox property type, or Studio edits
to JSON/TOML-generated ModuleScripts. Rojo still builds those formats through
`rice build`; binary/XML assets are retained on disk, but their internal
property edits are not streamed through the plugin.

## Configuration

`examples/sync.toml` and `examples/default.project.json` show a project with a
standard shared ReplicatedStorage mount and optional server/client routing:

```toml
[project]
name = "my-game"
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
```

For example:

```text
src/
  Shared/
    Inventory.luau                  # ReplicatedStorage/Shared/Inventory (ModuleScript)
  Features/
    PlayerHandler@server.luau       # ServerScriptService/Features/PlayerHandler
    Controls@client.luau            # StarterPlayer/.../Features/Controls
```

## Run

Install Rust and the Rojo CLI, then:

```powershell
cargo run -- init
cargo run -- serve --config sync.toml
cargo run -- build --config sync.toml --output game.rbxl
```

`rice init [PATH]` creates `sync.toml`, `default.project.json`, and the
`src/Shared` source directory in the target directory (the current directory
by default). The generated configuration matches the example layout and uses
the target directory name as the project name. Existing config or project
files are never overwritten.

Install `plugin/Rice.plugin.lua` as a local Roblox Studio plugin. Copy the
one-time token printed by `rice serve` into the plugin's `TOKEN` constant, save,
and click **Rice Connect**. Roblox Studio HTTP requests must be enabled.

## Workspace

```text
Cargo.toml
.github/agents/
src/
  config.rs
  main.rs
  Routing.rs
  rbx_io.rs
  server.rs
  sync.rs
  tree.rs
plugin/
  Rice.plugin.lua
examples/
  sync.toml
  default.project.json
```

Copilot custom agents are available in `.github/agents/`: Rice Implementer for
focused code changes, Rice Reviewer for change reviews, and Rice Release Manager
for preparing and publishing versioned releases.

The optional `rbx-io` feature exposes `rbx_dom_weak`, `rbx_binary`, and `rbx_xml`
model readers/writers. The build command still delegates to Rojo to avoid
diverging from its project-tree and binary-format behavior; live property
streaming for binary/XML models is not implemented.
