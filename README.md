# Rice

Rice is a standalone Roblox project builder and Studio sync tool. It reads `src/`, routes scripts
using `rice.json`, writes its native `rice.project.json` manifest, and syncs project content
directly with Roblox Studio through the Rice plugin. Rojo is not required.

## Quick start

Run commands from the Roblox project root so Rice can find `src/` and `rice.json`. Build the
project, start the watcher, and start Studio sync with:

```powershell
cargo run --manifest-path "C:\path\to\tools\rice\Cargo.toml" -- --skip-install
```

Rice creates any missing scaffold files, writes `rice.project.json`, watches source/config changes,
and serves the Studio plugin at `http://127.0.0.1:34872`. Keep the process running while syncing.

## Roblox Studio plugin

1. In Roblox Studio, create a new plugin script.
2. Copy [Rice.plugin.lua](./plugin/Rice.plugin.lua) into it.
3. Use **Save as Local Plugin** from the script's context menu.
4. Enable **Allow HTTP Requests** in Game Settings > Security.
5. Run Rice, click **RiceSync** in the Rice toolbar, and connect to
   `http://127.0.0.1:34872`.

Rice creates the configured mount folders and applies the initial disk snapshot to Studio. Disk
changes then update Studio, and Studio script edits and new scripts are written back under `src/`.
The initial snapshot is disk-authoritative: save Studio-only changes before connecting. The server
binds to loopback only.

While connected, the Studio plugin sends the full live DataModel hierarchy to Rice. Rice writes
that tree to `sourcemap.json`, including non-script instances and relative source paths for
Rice-synced scripts. The map refreshes when instances are added, removed, or renamed, and when Rice
reloads the project manifest.

New scripts created in a non-default route are written in the matching `src/` folder with a route
tag, such as `src/functions/Test@server.luau`, so Rice can route them back to the same service.

## Common commands

Run once and exit after generating the manifest:

```powershell
cargo run --manifest-path "C:\path\to\tools\rice\Cargo.toml" -- --once --skip-install
```

Regenerate only `rice.project.json` without scaffolding or watching:

```powershell
cargo run --manifest-path "C:\path\to\tools\rice\Cargo.toml" -- --sync --once
```

Watch and rebuild the manifest without starting the Studio server:

```powershell
cargo run --manifest-path "C:\path\to\tools\rice\Cargo.toml" -- --watch --no-studio-sync --skip-install
```

Choose a project name, Wally scope, or another local server port:

```powershell
cargo run --manifest-path "C:\path\to\tools\rice\Cargo.toml" -- --skip-install --port 34900 --scope my-team MyGame
```

`--force` overwrites scaffold files that already exist. `--skip-install` skips the optional
`wally install` step. Run `rice --help` for the full option list.

## Prebuilt release

GitHub Actions builds the Windows x64 executable on pushes to `main` and pull requests. Pushing
a `v*` tag also publishes a `rice-windows-x86_64.zip` release asset.

## Project settings and routing

Rice creates `rice.json` on the first normal run. You can edit its routes and source folders; Rice
reloads the settings while watching. For example:

```json
{
  "projectName": "my-game",
  "watch": true,
  "routes": {
    "*": "ReplicatedStorage",
    "server": "ServerScriptService",
    "client": "StarterPlayer/StarterPlayerScripts",
    "gui": "StarterGui"
  },
  "folders": ["Features", "Core", "Game"]
}
```

Route tags choose a destination without changing the script class:

- `Combat@server.luau` routes a ModuleScript to `ServerScriptService`.
- `Hud@gui.luau` routes a ModuleScript to `StarterGui`.
- `Combat.server.luau` creates a Script; `Combat.client.luau` creates a LocalScript.
- A combination such as `Combat.server@server.luau` routes a Script to the server.

The default scaffold includes startup scripts under `src/startup/`. Wally package installation is
optional. When installed, configured package directories such as `Packages/` and `ServerPackages/`
are included in Rice's project manifest and synced to their configured route service. Wally package
files are managed by Wally, so Studio edits under those package mounts are not written back.
