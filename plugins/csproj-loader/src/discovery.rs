//! Host-independent project discovery: which .csproj owns a file, and which
//! projects it pulls in through `<ProjectReference>`. Pure functions so they
//! can be unit-tested without the IDE.

use std::collections::{BTreeSet, VecDeque};

/// Normalizes a path to forward slashes and resolves `.` and `..` segments.
pub fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                // Keep leading `..` for relative paths that climb above their start.
                if parts.last().is_some_and(|p| *p != "..") {
                    parts.pop();
                } else if !absolute {
                    parts.push("..");
                }
            }
            s => parts.push(s),
        }
    }
    let joined = parts.join("/");
    // Keep Windows drive paths (`C:/...`) as they are; everything else absolute gets a leading slash.
    if absolute { format!("/{joined}") } else { joined }
}

/// Directory part of a path (`/a/b/c.csproj` -> `/a/b`).
pub fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

/// Whether `path` is `dir` or lies inside it (`/proj-x/a` is not inside `/proj`).
pub fn is_under(path: &str, dir: &str) -> bool {
    path.strip_prefix(dir).is_some_and(|rest| rest.is_empty() || dir.ends_with('/') || rest.starts_with('/'))
}

/// The project that owns `file`: the `.csproj` in the deepest directory that
/// contains the file. With several projects in one directory, the one named
/// like the directory wins, then the alphabetically first one.
pub fn nearest_project<'a>(file: &str, projects: &'a [String]) -> Option<&'a String> {
    let file = normalize(file);
    projects
        .iter()
        .filter(|p| is_under(&file, parent(p)))
        .max_by(|a, b| {
            let depth = |p: &str| parent(p).len();
            depth(a).cmp(&depth(b)).then_with(|| named_like_dir(a).cmp(&named_like_dir(b))).then_with(|| b.cmp(a))
        })
}

fn named_like_dir(project: &str) -> bool {
    let dir = parent(project).rsplit('/').next().unwrap_or("");
    let stem = project.rsplit('/').next().unwrap_or("").trim_end_matches(".csproj");
    !dir.is_empty() && dir.eq_ignore_ascii_case(stem)
}

/// The `Include` paths of all `<ProjectReference>` items in a project file,
/// resolved against the project's directory. Paths built from MSBuild
/// properties (`$(RepoRoot)`) can't be resolved without MSBuild and are skipped.
pub fn project_references(csproj_path: &str, text: &str) -> Vec<String> {
    let base = parent(csproj_path);
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<ProjectReference") {
        rest = &rest[start + "<ProjectReference".len()..];
        let tag_end = rest.find('>').unwrap_or(rest.len());
        let tag = &rest[..tag_end];
        if let Some(include) = attribute(tag, "Include") {
            // One item can list several projects separated by `;`.
            for item in include.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                if item.contains("$(") || item.contains('*') {
                    continue;
                }
                let resolved = if item.starts_with('/') || item.starts_with('\\') {
                    normalize(item)
                } else {
                    normalize(&format!("{base}/{item}"))
                };
                out.push(resolved);
            }
        }
        rest = &rest[tag_end..];
    }
    out
}

/// Value of `name="..."` (or single quotes) inside a tag, case-insensitive name.
fn attribute<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let lower = tag.to_ascii_lowercase();
    let key = format!("{}=", name.to_ascii_lowercase());
    let mut from = 0;
    while let Some(i) = lower[from..].find(&key) {
        let at = from + i;
        // Must be a whole attribute name, not a suffix (`OtherInclude=`).
        let boundary = at == 0 || lower.as_bytes()[at - 1].is_ascii_whitespace();
        let value_start = at + key.len();
        if boundary && let Some(quote) = tag[value_start..].chars().next().filter(|c| *c == '"' || *c == '\'') {
            let body = &tag[value_start + 1..];
            return body.find(quote).map(|end| &body[..end]);
        }
        from = value_start;
    }
    None
}

/// `root` plus every project reachable through `ProjectReference`s, in load
/// order (breadth first). `read` returns a project file's text, `None` when it
/// can't be read; unreadable projects are still listed so Roslyn can report them.
pub fn reference_closure(root: &str, mut read: impl FnMut(&str) -> Option<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut order = Vec::new();
    let mut queue = VecDeque::from([normalize(root)]);
    while let Some(p) = queue.pop_front() {
        if !seen.insert(p.clone()) {
            continue;
        }
        if let Some(text) = read(&p) {
            queue.extend(project_references(&p, &text));
        }
        order.push(p);
    }
    order
}

/// A `file://` URI for an absolute path, percent-encoding what URIs don't allow.
pub fn file_uri(path: &str) -> String {
    let path = normalize(path);
    let mut out = String::from("file://");
    if !path.starts_with('/') {
        // Windows: `C:/x` -> `file:///C:/x`
        out.push('/');
    }
    for b in path.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b'-' | b'_' | b'.' | b'~' | b':' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// JSON params for Roslyn's `project/open` notification.
pub fn project_open_params(projects: &[String]) -> String {
    let uris: Vec<String> = projects.iter().map(|p| format!("\"{}\"", json_escape(&file_uri(p)))).collect();
    format!("{{\"projects\":[{}]}}", uris.join(","))
}

fn json_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn normalizes_separators_and_dot_segments() {
        assert_eq!(normalize(r"C:\repo\src\..\lib\A.csproj"), "C:/repo/lib/A.csproj");
        assert_eq!(normalize("/repo/src/./App/../Core/Core.csproj"), "/repo/src/Core/Core.csproj");
        assert_eq!(normalize("../x/y"), "../x/y");
        assert_eq!(normalize("/../x"), "/x");
    }

    #[test]
    fn picks_the_deepest_project_that_contains_the_file() {
        let projects: Vec<String> = [
            "/repo/services/Api/Api.csproj",
            "/repo/services/Api/Tests/Api.Tests.csproj",
            "/repo/shared/Core/Core.csproj",
        ]
        .map(String::from)
        .to_vec();
        assert_eq!(
            nearest_project("/repo/services/Api/Controllers/Foo.cs", &projects).unwrap(),
            "/repo/services/Api/Api.csproj"
        );
        assert_eq!(
            nearest_project("/repo/services/Api/Tests/FooTests.cs", &projects).unwrap(),
            "/repo/services/Api/Tests/Api.Tests.csproj"
        );
        assert!(nearest_project("/repo/tools/script.cs", &projects).is_none());
        // `/repo/services/Api2` is not inside `/repo/services/Api`.
        assert!(nearest_project("/repo/services/Api2/X.cs", &projects).is_none());
    }

    #[test]
    fn prefers_the_project_named_like_its_directory() {
        let projects: Vec<String> = ["/r/Web/Aaa.csproj", "/r/Web/Web.csproj"].map(String::from).to_vec();
        assert_eq!(nearest_project("/r/Web/Program.cs", &projects).unwrap(), "/r/Web/Web.csproj");
    }

    #[test]
    fn reads_project_references_in_their_usual_spellings() {
        let csproj = r#"
            <Project Sdk="Microsoft.NET.Sdk">
              <ItemGroup>
                <ProjectReference Include="..\Core\Core.csproj" />
                <ProjectReference Include='../Data/Data.csproj'>
                  <PrivateAssets>all</PrivateAssets>
                </ProjectReference>
                <ProjectReference
                    Include="$(RepoRoot)/shared/Gen/Gen.csproj" />
                <ProjectReference Include="a/A.csproj;b/B.csproj" />
                <PackageReference Include="HotChocolate" Version="15.0.0" />
              </ItemGroup>
            </Project>"#;
        assert_eq!(
            project_references("/repo/src/Api/Api.csproj", csproj),
            [
                "/repo/src/Core/Core.csproj",
                "/repo/src/Data/Data.csproj",
                "/repo/src/Api/a/A.csproj",
                "/repo/src/Api/b/B.csproj",
            ]
        );
    }

    #[test]
    fn follows_references_transitively_and_survives_cycles() {
        let files: HashMap<&str, &str> = HashMap::from([
            ("/r/Api/Api.csproj", r#"<ProjectReference Include="../Core/Core.csproj"/>"#),
            ("/r/Core/Core.csproj", r#"<ProjectReference Include="../Util/Util.csproj"/>"#),
            ("/r/Util/Util.csproj", r#"<ProjectReference Include="../Core/Core.csproj"/>"#),
        ]);
        let closure = reference_closure("/r/Api/Api.csproj", |p| files.get(p).map(|s| s.to_string()));
        assert_eq!(closure, ["/r/Api/Api.csproj", "/r/Core/Core.csproj", "/r/Util/Util.csproj"]);
    }

    #[test]
    fn builds_roslyn_project_open_params() {
        let params = project_open_params(&["/repo/My App/App.csproj".into(), "C:/x/Y.csproj".into()]);
        assert_eq!(params, r#"{"projects":["file:///repo/My%20App/App.csproj","file:///C:/x/Y.csproj"]}"#);
    }
}
