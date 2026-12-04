# C# Project Loader (OpenIDEA plugin)

Loads C# projects into Roslyn **on demand**, the way TypeScript treats a
`tsconfig.json`: open a `.cs` file and only its nearest `.csproj` plus that
project's `<ProjectReference>`s are loaded. No `.sln` needed — made for large
monorepos where `--autoLoadProjects` would load everything.

## How it works

1. On `file-opened` for a `.cs`/`.csx` file the plugin looks up the `.csproj`
   in the deepest directory containing the file (cached `**/*.csproj` scan,
   rescanned when a file has no owner yet).
2. It reads `<ProjectReference Include="…">` transitively (breadth first,
   cycle-safe; `$(Property)` paths are skipped).
3. It sends Roslyn's custom `project/open` notification
   (`{"projects": ["file:///…/A.csproj", …]}`) through the plugin API
   (`Project::language_server_notify`, capability `lsp:roslyn-language-server`).
4. Projects already sent are skipped. If Roslyn isn't running yet the batch
   stays pending and is retried on the next editor focus, file open or the
   60 s schedule.

Commands (Find Action):

- **C# Loader: Load Project of Current File**
- **C# Loader: Load All Projects in Repository** (fallback = old behaviour)
- **C# Loader: Show Loaded Projects**

## Setup

Roslyn must start **without** `--autoLoadProjects`, otherwise it loads every
project itself. Override the arguments in OpenIDEA's settings:

```toml
[languageServers.roslyn-language-server]
args = ["--stdio", "--telemetryLevel", "off"]
```

The IDE's own .NET workspace (Project view, run configurations, build,
NuGet, debugging with netcoredbg) is independent of this and keeps working.

## Build

```sh
rustup target add wasm32-wasip2
cargo install --locked --git https://github.com/l0ng-ai/openidea ide-host --bin openidea-plugin

cargo test                  # logic + plugin behaviour against the SDK mock host
openidea-plugin build       # -> dist/plugin.wasm, then `check`
openidea-plugin link        # load this folder in the IDE
```

`Cargo.toml` points at the SDK in this repository
(`../../sdk/rust/openidea-plugin`). Switch to a git dependency if the
plugin lives on its own.

## Known limitations / next steps

- **State lives in memory.** If the plugin instance is reclaimed while idle or
  Roslyn restarts, the loaded set is stale. Re-sending `project/open` should be
  harmless (to verify against Roslyn), so a follow-up could resend the set
  when a server restart is detected.
- **Unloading** isn't implemented; Roslyn keeps what it loaded for the session.
- `ProjectReference` paths built from MSBuild properties, and references
  added via `Directory.Build.props`/`.targets`, aren't followed. Roslyn still
  loads them itself as part of the project's evaluation, but they won't show
  up as separate entries here.
- Only verified with native unit tests (mock host). Not yet run against a live
  OpenIDEA + Roslyn.
