//! `agents/catalog.json`: everything the agents folder provides and where it
//! is deployed, rewritten by `--setup-agents` and `--sync-agents` (only when
//! it changes). One entry per rule, skill, plugin and MCP server:
//!
//! - `type`: `rule`, `skill`, `plugin` or `mcp`;
//! - `origin`: `perso` (written here), `vendor` (imported, kept as is) or
//!   `external` (in `~/.claude/skills` or `~/.cursor/skills` but not from here,
//!   left to the tool that installed it: `managed_by` is `npx skills` from its
//!   lock file, or `npm` for a link into a package);
//! - `version`, `source`, `url`: for vendor items, where they come from;
//! - `targets`: `claude_code`, `cursor`, `claude_app` (true when deployed);
//! - `cursor_via` (plugins): `claude_code` when Cursor imports the Claude Code
//!   plugin, `cursor_variant` when it gets the `cursor/` folder;
//! - `updated`: date of the most recent file of the item;
//! - `status`: `ok` (deployed to every wired tool), `partial` or `not_deployed`.
//!
//! MCP servers are read from McpHub's config by name only: their arguments
//! and environment can hold secrets and are never copied.

use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub struct Ctx<'a> {
    pub home: &'a Path,
    pub agents: &'a Path,
    pub claude: &'a Path,
    /// Tools wired by `--setup-agents` (`claude`, `cursor`, ...).
    pub tools: &'a [String],
}

fn read_json(path: &Path) -> Option<Value> {
    std::fs::read_to_string(path).ok().and_then(|t| serde_json::from_str(&t).ok())
}

fn links_to(link: &Path, target: &Path) -> bool {
    match (link.canonicalize(), target.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

/// Date (YYYY-MM-DD) of the most recent file under `path`. `path` itself
/// may be a link; the links inside are not followed (one to a parent folder
/// would never end).
fn updated(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mut newest = if meta.is_dir() { None } else { meta.modified().ok() };
    let mut stack = if meta.is_dir() { vec![path.to_path_buf()] } else { Vec::new() };
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else { continue };
            if kind.is_dir() {
                stack.push(entry.path());
            } else if let Ok(modified) = entry.metadata().and_then(|m| m.modified()) {
                newest = Some(newest.map_or(modified, |n: std::time::SystemTime| n.max(modified)));
            }
        }
    }
    newest.map(|t| chrono::DateTime::<chrono::Local>::from(t).format("%Y-%m-%d").to_string())
}

fn sorted_dirs(dir: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    dirs
}

/// Scheme, host and port of a server URL, nothing else: its user, password,
/// path, query and fragment can hold a token. `None` for what is not an
/// absolute URL with a host.
fn server_origin(url: &str) -> Option<String> {
    let (scheme, rest) = url.trim().split_once("://")?;
    if scheme.is_empty() || !scheme.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')) {
        return None;
    }
    let authority = rest.split(['/', '?', '#', '\\']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    (!host.is_empty()).then(|| format!("{}://{}", scheme.to_ascii_lowercase(), host))
}

/// A repository URL without the user and password of its authority
/// (`https://token@github.com/...`): the path names the repository.
fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    match rest[..end].rsplit_once('@') {
        Some((_, host)) => format!("{}://{}{}", scheme, host, &rest[end..]),
        None => url.to_string(),
    }
}

/// `name@1.2.3` or `@scope/name@1.2.3`, as npx and uvx take them.
fn is_versioned_package(arg: &str) -> bool {
    if arg.starts_with('-') {
        return false;
    }
    let body = match arg.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((_, rest)) => rest,
            None => return false,
        },
        None => arg,
    };
    match body.split_once('@') {
        Some((name, version)) => !name.is_empty() && !name.contains('/') && version.chars().next().is_some_and(|c| c.is_ascii_digit()),
        None => false,
    }
}

impl Ctx<'_> {
    fn wired(&self, tool: &str) -> bool {
        self.tools.iter().any(|t| t == tool)
    }

    /// Claude Desktop reads the skills over MCP (get_agent_skill) when it has MemoryPilot.
    fn claude_app_has_memorypilot(&self) -> bool {
        self.claude_app_has_server("MemoryPilot")
    }

    fn claude_app_has_server(&self, name: &str) -> bool {
        read_json(&self.home.join("Library/Application Support/Claude/claude_desktop_config.json"))
            .is_some_and(|v| v["mcpServers"].get(name).is_some())
    }

    fn status(&self, targets: &Value) -> &'static str {
        let expected: Vec<&str> = [("claude", "claude_code"), ("cursor", "cursor")]
            .iter()
            .filter(|(tool, _)| self.wired(tool))
            .map(|(_, key)| *key)
            .collect();
        let deployed = expected.iter().filter(|k| targets[**k] == true).count();
        match (deployed, expected.len()) {
            (_, 0) => "not_deployed",
            (d, n) if d == n => "ok",
            (0, _) => "not_deployed",
            _ => "partial",
        }
    }

    fn entry(&self, kind: &str, name: &str, origin: &str, path: &Path, targets: Value, extra: Value) -> Value {
        let mut item = json!({
            "type": kind,
            "name": name,
            "origin": origin,
            "version": Value::Null,
            "source": Value::Null,
            "url": Value::Null,
            "path": path.strip_prefix(self.agents).map(|p| p.display().to_string()).unwrap_or_else(|_| path.display().to_string()),
            "targets": targets,
            "updated": updated(path),
        });
        if let (Some(item), Some(extra)) = (item.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                item.insert(k.clone(), v.clone());
            }
        }
        let status = self.status(&item["targets"]);
        item["status"] = json!(status);
        item
    }

    fn rule(&self) -> Option<Value> {
        let rules = self.agents.join("rules/AGENTS.md");
        if !rules.is_file() {
            return None;
        }
        let claude_md = std::fs::read_to_string(self.claude.join("CLAUDE.md")).unwrap_or_default();
        let targets = json!({
            "claude_code": claude_md.contains(&rules.display().to_string()),
            "cursor": self.home.join(".cursor/rules/agents.mdc").is_file(),
            "claude_app": false,
        });
        Some(self.entry("rule", "AGENTS.md", "perso", &rules, targets, json!({})))
    }

    fn skills(&self, folder: &str, origin: &str, app: bool) -> Vec<Value> {
        sorted_dirs(&self.agents.join(folder))
            .into_iter()
            .filter(|dir| dir.join("SKILL.md").is_file())
            .map(|dir| {
                let name = dir.file_name().unwrap_or_default().to_string_lossy().to_string();
                let claude_code = links_to(&self.claude.join("skills").join(&name), &dir);
                // Cursor reads ~/.claude/skills as well as ~/.agents/skills.
                let cursor = self.wired("cursor") && (claude_code || links_to(&self.home.join(".agents/skills").join(&name), &dir));
                let targets = json!({
                    "claude_code": claude_code,
                    "cursor": cursor,
                    "claude_app": app,
                });
                let extra = if origin == "vendor" {
                    match crate::vendor_skills::read_source(&dir) {
                        Some(source) => json!({ "source": source.repo, "version": source.commit.chars().take(7).collect::<String>() }),
                        None => json!({ "source": "import manuel (voir vendor/README.md)" }),
                    }
                } else {
                    json!({})
                };
                self.entry("skill", &name, origin, &dir, targets, extra)
            })
            .collect()
    }

    /// Skills of `~/.claude/skills` and `~/.cursor/skills` that do not come from
    /// the agents folder: installed by another tool, listed so they are known,
    /// never copied. Their path stays absolute.
    fn external_skills(&self) -> Vec<Value> {
        let lock = read_json(&self.home.join(".agents/.skill-lock.json")).unwrap_or(Value::Null);
        let agents = self.agents.canonicalize().unwrap_or_else(|_| self.agents.to_path_buf());
        let in_claude: Vec<PathBuf> = sorted_dirs(&self.claude.join("skills"));
        let in_cursor: Vec<PathBuf> = sorted_dirs(&self.home.join(".cursor/skills"));
        let mut names: Vec<String> = Vec::new();
        let mut out = Vec::new();
        for dir in in_claude.iter().chain(&in_cursor) {
            let name = dir.file_name().unwrap_or_default().to_string_lossy().to_string();
            let target = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            if !dir.join("SKILL.md").is_file() || target.starts_with(&agents) || names.contains(&name) {
                continue;
            }
            let package = target
                .iter()
                .skip_while(|part| *part != "node_modules")
                .nth(1)
                .map(|part| part.to_string_lossy().to_string());
            let (source, managed_by) = match (lock["skills"][&name]["source"].as_str(), package) {
                (Some(source), _) => (Some(source.to_string()), Some("npx skills")),
                (None, Some(package)) => (Some(package), Some("npm")),
                (None, None) => (None, None),
            };
            let targets = json!({ "claude_code": in_claude.contains(dir), "cursor": self.wired("cursor"), "claude_app": false });
            out.push(self.entry("skill", &name, "external", dir, targets, json!({ "source": source, "managed_by": managed_by })));
            names.push(name);
        }
        out
    }

    fn plugins(&self, app: bool) -> Vec<Value> {
        let installed = read_json(&self.claude.join("plugins/installed_plugins.json")).unwrap_or(Value::Null);
        crate::plugins::list(&self.agents.join("plugins"))
            .into_iter()
            .map(|p| {
                let source = crate::plugins::read_source(&p.dir);
                let claude_code = installed["plugins"].get(format!("{}@{}", p.name, crate::plugins::MARKETPLACE)).is_some();
                let cursor_variant = p.cursor_dir.as_ref().is_some_and(|c| links_to(&self.home.join(".cursor/plugins/local").join(&p.name), c));
                // Cursor imports the Claude Code plugins (third-party setting):
                // with both wired, that import is its only copy.
                let cursor_via = if cursor_variant {
                    Some("cursor_variant")
                } else if self.wired("cursor") && claude_code {
                    Some("claude_code")
                } else {
                    None
                };
                let targets = json!({
                    "claude_code": claude_code,
                    "cursor": cursor_via.is_some(),
                    "claude_app": app,
                });
                let extra = json!({
                    "cursor_via": cursor_via,
                    "version": (!p.version.is_empty()).then_some(p.version.clone()),
                    "source": source.as_ref().map(|s| format!("git {}", &s.commit[..s.commit.len().min(7)])),
                    "url": source.as_ref().map(|s| without_userinfo(&s.repo)),
                });
                self.entry("plugin", &p.name, if source.is_some() { "vendor" } else { "perso" }, &p.dir, targets, extra)
            })
            .collect()
    }

    /// MCP servers of McpHub, by name only (arguments and environment are never read out).
    fn mcp_servers(&self) -> Vec<Value> {
        let Some(config) = read_json(&self.home.join(".mcphub/config.json")) else { return Vec::new() };
        let Some(servers) = config.get("servers").and_then(|s| s.as_object()) else { return Vec::new() };
        let own = self.home.join("Cursor").display().to_string();
        let app = self.claude_app_has_server("McpHub");
        let mut out: Vec<Value> = servers
            .iter()
            .map(|(name, server)| {
                let command = server["command"].as_str().unwrap_or("");
                let args: Vec<&str> = server["args"].as_array().map(|a| a.iter().filter_map(|v| v.as_str()).collect()).unwrap_or_default();
                let url = server["url"].as_str().and_then(server_origin);
                // A published package written `name@version` among the arguments.
                let package = args.iter().find(|a| is_versioned_package(a));
                let perso = command.starts_with(&own) || args.iter().any(|a| a.starts_with(&own)) || command.contains("/.local/bin/");
                let (version, source) = match package {
                    Some(p) => {
                        let at = p.rfind('@').unwrap_or(p.len());
                        (Some(p[at + 1..].to_string()), Some(p[..at].to_string()))
                    }
                    None => (None, Some(Path::new(command).file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default())),
                };
                json!({
                    "type": "mcp",
                    "name": name,
                    "origin": if perso { "perso" } else { "vendor" },
                    "version": version,
                    "source": if url.is_some() { Value::Null } else { json!(source) },
                    "url": url,
                    "path": Value::Null,
                    // Served by McpHub to the clients that have it; nothing when disabled.
                    "targets": {
                        "claude_code": server["disabled"] != true,
                        "cursor": server["disabled"] != true,
                        "claude_app": server["disabled"] != true && app,
                    },
                    "via": "McpHub",
                    "updated": Value::Null,
                    "status": if server["disabled"] == true { "disabled" } else { "ok" },
                })
            })
            .collect();
        out.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        out
    }

    pub fn render(&self) -> String {
        let app = self.claude_app_has_memorypilot();
        let mut items: Vec<Value> = self.rule().into_iter().collect();
        items.extend(self.skills("skills", "perso", app));
        items.extend(self.skills("vendor", "vendor", app));
        items.extend(self.external_skills());
        items.extend(self.plugins(app));
        items.extend(self.mcp_servers());
        let doc = json!({
            "generated_by": "MemoryPilot --sync-agents",
            "tools": self.tools,
            "items": items,
        });
        serde_json::to_string_pretty(&doc).unwrap_or_default() + "\n"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versioned_packages_only() {
        assert!(is_versioned_package("@modelcontextprotocol/server-github@2025.4.8"));
        assert!(is_versioned_package("mcp-remote@0.1.18"));
        assert!(!is_versioned_package("-y"));
        assert!(!is_versioned_package("@scope/name"));
        assert!(!is_versioned_package("https://mcp.example.com/sse"));
        assert!(!is_versioned_package("user@host"));
    }

    #[cfg(unix)]
    #[test]
    fn updated_does_not_follow_links_to_folders() {
        let dir = std::env::temp_dir().join(format!("memorypilot-catalog-updated-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/file.md"), "x").unwrap();
        // Two links back to the top: followed, the walk would visit 2^n folders.
        std::os::unix::fs::symlink(&dir, dir.join("sub/a")).unwrap();
        std::os::unix::fs::symlink(&dir, dir.join("sub/b")).unwrap();
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        assert_eq!(updated(&dir), Some(today.clone()));
        assert_eq!(updated(&dir.join("sub/file.md")), Some(today));
        assert_eq!(updated(&dir.join("missing")), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn server_urls_keep_only_their_origin() {
        assert_eq!(server_origin("https://mcp.example.com/sse?key=secret").as_deref(), Some("https://mcp.example.com"));
        assert_eq!(server_origin("https://user:token@mcp.example.com:8443/t/abc#x").as_deref(), Some("https://mcp.example.com:8443"));
        assert_eq!(server_origin("http://127.0.0.1:3000").as_deref(), Some("http://127.0.0.1:3000"));
        assert_eq!(server_origin("https://a@b@host.example/p").as_deref(), Some("https://host.example"));
        assert_eq!(server_origin("HTTPS://[::1]:9000/mcp").as_deref(), Some("https://[::1]:9000"));
        assert_eq!(server_origin("https://token@/path"), None);
        assert_eq!(server_origin("mcp.example.com/sse"), None);
        assert_eq!(without_userinfo("https://x-access-token:ghp_abc@github.com/o/r.git"), "https://github.com/o/r.git");
        assert_eq!(without_userinfo("https://github.com/o/r@v1"), "https://github.com/o/r@v1");
        assert_eq!(without_userinfo("git@github.com:o/r.git"), "git@github.com:o/r.git");
    }
}
