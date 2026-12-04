//! C# Project Loader for OpenIDEA.
//!
//! Roslyn normally loads a whole solution (or, with `--autoLoadProjects`, every
//! project it can find). In a large monorepo that is slow and often pointless.
//! This plugin loads projects on demand instead, the way TypeScript treats a
//! `tsconfig.json`:
//!
//! - Opening a `.cs` file finds the `.csproj` in the deepest directory that
//!   contains it and sends Roslyn `project/open` for that project plus every
//!   project reachable through its `<ProjectReference>`s.
//! - Projects already loaded are not sent again.
//! - If Roslyn isn't running yet, the request waits and is retried on the next
//!   editor focus, file open or scheduled tick.
//!
//! Requires Roslyn to be started *without* `--autoLoadProjects` (see README).

mod discovery;

pub use discovery::*;

use std::collections::{BTreeMap, BTreeSet};

use openidea_plugin::host;
use openidea_plugin::{Error, Event, Invocation, NotificationLevel, Plugin, Project, register_plugin};

/// Name of the server in OpenIDEA's `languages/csharp.toml`.
pub const SERVER: &str = "roslyn-language-server";
/// Upper bound for `.csproj` discovery per project.
const MAX_PROJECTS: u32 = 5000;

/// Per opened IDE project (keyed by its root).
#[derive(Default)]
struct RootState {
    /// All `.csproj` files under the root, absolute and normalized; `None` until scanned.
    csprojs: Option<Vec<String>>,
    /// Projects Roslyn has been told to open.
    loaded: BTreeSet<String>,
    /// Projects waiting for Roslyn to start.
    pending: BTreeSet<String>,
}

#[derive(Default)]
pub struct CsprojLoader {
    roots: BTreeMap<String, RootState>,
}

fn is_csharp(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".cs") || lower.ends_with(".csx")
}

/// The open IDE project containing `path` (the innermost one when nested).
fn project_of(path: &str) -> Option<(Project, String)> {
    host::projects()
        .ok()?
        .into_iter()
        .filter_map(|p| p.root().ok().map(|r| (p, normalize(&r))))
        .filter(|(_, r)| is_under(&normalize(path), r))
        .max_by_key(|(_, r)| r.len())
}

impl CsprojLoader {
    fn state(&mut self, root: &str) -> &mut RootState {
        self.roots.entry(root.to_owned()).or_default()
    }

    /// All `.csproj` files in the project, scanned once and cached.
    fn csprojs(&mut self, project: &Project, root: &str, rescan: bool) -> Vec<String> {
        let state = self.state(root);
        if rescan || state.csprojs.is_none() {
            let found = project.find_files("**/*.csproj", MAX_PROJECTS).unwrap_or_default();
            state.csprojs = Some(found.iter().map(|p| normalize(p)).collect());
        }
        state.csprojs.clone().unwrap_or_default()
    }

    /// Loads the project owning `file` and its references. Returns how many
    /// projects were newly sent to Roslyn (0 also when they wait for it).
    fn load_for_file(&mut self, file: &str) -> Result<usize, Error> {
        let Some((project, root)) = project_of(file) else { return Ok(0) };
        let mut csprojs = self.csprojs(&project, &root, false);
        let mut owner = nearest_project(file, &csprojs).cloned();
        if owner.is_none() {
            // A project created since the last scan.
            csprojs = self.csprojs(&project, &root, true);
            owner = nearest_project(file, &csprojs).cloned();
        }
        let Some(owner) = owner else { return Ok(0) };
        let closure = reference_closure(&owner, |p| project.read_file(p).ok());
        self.request(&project, &root, closure)
    }

    /// Queues `projects` (minus loaded ones) and flushes the queue.
    fn request(&mut self, project: &Project, root: &str, projects: Vec<String>) -> Result<usize, Error> {
        let state = self.state(root);
        state.pending.extend(projects.into_iter().filter(|p| !state.loaded.contains(p)));
        self.flush(project, root)
    }

    /// Sends pending projects to Roslyn. A server that isn't running yet keeps them pending.
    fn flush(&mut self, project: &Project, root: &str) -> Result<usize, Error> {
        let state = self.state(root);
        if state.pending.is_empty() {
            return Ok(0);
        }
        let batch: Vec<String> = state.pending.iter().cloned().collect();
        match project.language_server_notify(SERVER, "project/open", Some(&project_open_params(&batch))) {
            Ok(()) => {
                state.pending.clear();
                state.loaded.extend(batch.iter().cloned());
                Ok(batch.len())
            }
            Err(Error::NotFound(_)) => Ok(0),
            Err(e) => Err(e),
        }
    }

    fn flush_all(&mut self) {
        let Ok(projects) = host::projects() else { return };
        for project in projects {
            if let Ok(root) = project.root() {
                let _ = self.flush(&project, &normalize(&root));
            }
        }
    }

    fn load_all(&mut self, project: &Project) -> Result<usize, Error> {
        let root = normalize(&project.root()?);
        let all = self.csprojs(project, &root, true);
        self.request(project, &root, all)
    }

    fn describe(&self) -> String {
        let mut out = String::new();
        for (root, s) in &self.roots {
            out.push_str(&format!("{root}: {} loaded, {} waiting for Roslyn\n", s.loaded.len(), s.pending.len()));
            for p in &s.loaded {
                out.push_str(&format!("  ✓ {}\n", p.strip_prefix(root.as_str()).unwrap_or(p)));
            }
            for p in &s.pending {
                out.push_str(&format!("  … {}\n", p.strip_prefix(root.as_str()).unwrap_or(p)));
            }
        }
        if out.is_empty() { "No C# projects loaded yet.".into() } else { out }
    }
}

impl Plugin for CsprojLoader {
    fn run_command(&mut self, id: &str, ctx: &Invocation, _arg: Option<&str>) -> Result<Option<String>, Error> {
        match id {
            "load-current" => {
                let editor = ctx.editor().ok_or_else(|| Error::Invalid("focus a C# editor first".into()))?;
                let path = editor.path();
                if !is_csharp(&path) {
                    return Err(Error::Invalid("the focused file is not C#".into()));
                }
                let n = self.load_for_file(&path)?;
                Ok(Some(format!("{n} project(s) sent to Roslyn.")))
            }
            "load-all" => {
                let project = ctx.project().ok_or_else(|| Error::Invalid("open a project first".into()))?;
                let n = self.load_all(&project)?;
                Ok(Some(format!("{n} project(s) sent to Roslyn.")))
            }
            "show" => {
                host::notify(NotificationLevel::Info, "C# projects", &self.describe());
                Ok(None)
            }
            _ => Err(Error::NotFound(format!("command {id}"))),
        }
    }

    fn handle_events(&mut self, events: &[Event], _ctx: &Invocation) {
        for e in events {
            match e {
                Event::FileOpened(path) if is_csharp(path) => {
                    if let Err(err) = self.load_for_file(path) {
                        host::notify(NotificationLevel::Warning, "C# Project Loader", &err.to_string());
                    }
                }
                Event::EditorFocused(_) | Event::Scheduled | Event::FileOpened(_) => self.flush_all(),
                Event::ProjectClosed(root) => {
                    self.roots.remove(&normalize(root));
                }
                _ => {}
            }
        }
    }
}

register_plugin!(CsprojLoader);

#[cfg(test)]
mod plugin_tests {
    use super::*;
    use openidea_plugin::mock::MockHost;

    fn host() -> MockHost {
        let host = MockHost::install().with_capabilities(&["events", "project.read", "lsp:roslyn-language-server"]);
        host.add_file("services/Api/Api.csproj", r#"<ProjectReference Include="..\..\shared\Core\Core.csproj" />"#);
        host.add_file("services/Api/Controllers/Foo.cs", "class Foo {}");
        host.add_file(
            "services/Worker/Worker.csproj",
            r#"<ProjectReference Include="../../shared/Core/Core.csproj" />"#,
        );
        host.add_file("services/Worker/Job.cs", "class Job {}");
        host.add_file("shared/Core/Core.csproj", "<Project />");
        host.add_file("shared/Unused/Unused.csproj", "<Project />");
        host
    }

    fn opened(projects: &[String]) -> Vec<String> {
        projects.iter().map(|p| p.trim_start_matches("file:///project/").to_owned()).collect()
    }

    fn sent(host: &MockHost) -> Vec<Vec<String>> {
        host.language_server_notifications()
            .into_iter()
            .map(|m| {
                assert_eq!((m.server.as_str(), m.method.as_str()), (SERVER, "project/open"));
                let params = m.params.unwrap();
                let list = params.trim_start_matches("{\"projects\":[").trim_end_matches("]}");
                opened(&list.split(',').map(|s| s.trim_matches('"').to_owned()).collect::<Vec<_>>())
            })
            .collect()
    }

    #[test]
    fn opening_a_file_loads_its_project_and_references_only() {
        let host = host();
        host.set_language_server_response(SERVER, "initialize", "{}");
        let mut plugin = CsprojLoader::default();
        plugin
            .handle_events(&[Event::FileOpened("/project/services/Api/Controllers/Foo.cs".into())], &host.invocation());
        assert_eq!(sent(&host), [vec!["services/Api/Api.csproj", "shared/Core/Core.csproj"]]);

        // The second service only adds itself: Core is already loaded.
        plugin.handle_events(&[Event::FileOpened("/project/services/Worker/Job.cs".into())], &host.invocation());
        assert_eq!(sent(&host)[1], ["services/Worker/Worker.csproj"]);

        // Opening the same project again sends nothing.
        plugin
            .handle_events(&[Event::FileOpened("/project/services/Api/Controllers/Foo.cs".into())], &host.invocation());
        assert_eq!(sent(&host).len(), 2);
    }

    #[test]
    fn waits_for_roslyn_to_start() {
        let host = host();
        let mut plugin = CsprojLoader::default();
        plugin
            .handle_events(&[Event::FileOpened("/project/services/Api/Controllers/Foo.cs".into())], &host.invocation());
        assert!(host.language_server_notifications().is_empty(), "Roslyn isn't running yet");

        host.set_language_server_response(SERVER, "initialize", "{}");
        plugin.handle_events(&[Event::Scheduled], &host.invocation());
        assert_eq!(sent(&host), [vec!["services/Api/Api.csproj", "shared/Core/Core.csproj"]]);
    }

    #[test]
    fn non_csharp_files_are_ignored() {
        let host = host();
        host.set_language_server_response(SERVER, "initialize", "{}");
        let mut plugin = CsprojLoader::default();
        plugin.handle_events(&[Event::FileOpened("/project/web/App.tsx".into())], &host.invocation());
        assert!(host.language_server_notifications().is_empty());
    }
}
