//! Owner-only settings. An authenticated peer can only request a local URL.
use super::*;
use serde_json::{json, Value};
use std::io::Read;
use std::time::{Duration, Instant};
use tiny_http::{Header, Method, Request, Response, Server};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    revision: u64,
    change: Command,
}
#[derive(Deserialize)]
#[serde(tag = "type", deny_unknown_fields)]
enum Command {
    Default {
        full: bool,
    },
    Mode {
        app: String,
        mode: AccessMode,
    },
    Profile {
        app: String,
        full: bool,
        rights: Vec<Option<bool>>,
    },
}
impl Vault {
    pub(super) fn scopes(&self) -> Result<BTreeSet<Scope>> {
        let mut scopes = BTreeSet::from([Scope::Global]);
        scopes.extend(self.state.projects.keys().cloned().map(Scope::Project));
        scopes.extend(
            self.state
                .records
                .values()
                .flatten()
                .map(|m| m.scope.clone()),
        );
        for note in &self.state.notes {
            let document: Value = serde_json::from_str(note)?;
            if let Some(name) = document["project"].as_str().filter(|v| !v.is_empty()) {
                scopes.insert(Scope::Project(name.into()));
            }
        }
        for projects in self.state.access.values().chain(self.state.limits.values()) {
            scopes.extend(projects.keys().cloned());
        }
        if let Some(projects) = self
            .base
            .manifest()?
            .iter()
            .find(|r| r.name == "0.projects")
        {
            let name = column(projects, "name")?;
            self.base.visit(projects, |row| {
                let project = text(&row[name])?;
                if valid(project) {
                    scopes.insert(Scope::Project(project.to_owned()));
                }
                Ok(())
            })?;
        }
        for (old, _) in &self.state.moves {
            scopes.remove(old);
        }
        Ok(scopes)
    }
    fn settings(&self) -> Result<Value> {
        let scopes = self.scopes()?;
        let apps = self
            .state
            .credentials
            .keys()
            .map(|app| {
                let rights = scopes
                    .iter()
                    .map(|s| self.rights(app, s))
                    .collect::<Vec<_>>();
                json!({"app":app,"mode":self.mode(app),"rights":rights})
            })
            .collect::<Vec<_>>();
        Ok(json!({"full":self.full_default(),"revision":self.head.0,"apps":apps,"scopes":scopes}))
    }
    fn update(&mut self, change: Update) -> Result<()> {
        if change.revision != self.head.0 {
            return Err("Settings changed".into());
        }
        match change.change {
            Command::Default { full } => self.set_full_default(full),
            Command::Mode { app, mode }
                if self.state.credentials.contains_key(&app)
                    && !matches!(mode, AccessMode::Custom | AccessMode::CustomFull) =>
            {
                self.set_mode(&app, mode)
            }
            Command::Profile { app, full, rights } if self.state.credentials.contains_key(&app) => {
                let scopes = self.scopes()?;
                if scopes.len() != rights.len() {
                    return Err("Incomplete profile".into());
                }
                let exceptions = scopes
                    .into_iter()
                    .zip(rights)
                    .filter_map(|(scope, right)| {
                        let value = if full {
                            match right {
                                Some(true) => None,
                                Some(false) => Some(true),
                                None => Some(false),
                            }
                        } else {
                            right
                        };
                        value.map(|v| (scope, v))
                    })
                    .collect();
                self.append(Event::Profile {
                    app,
                    full,
                    exceptions,
                })
            }
            _ => Err("Invalid setting".into()),
        }
    }
}

#[cfg(feature = "verified-search")]
pub(super) struct OwnerPanel {
    vault: std::sync::Weak<std::sync::Mutex<Vault>>,
    approve: fn(bool) -> bool,
    active: Option<(
        String,
        Instant,
        std::thread::JoinHandle<std::io::Result<()>>,
    )>,
}
#[cfg(feature = "verified-search")]
impl OwnerPanel {
    pub(super) fn open(&mut self) -> Result<String> {
        if let Some((url, deadline, thread)) = &self.active {
            if !thread.is_finished() {
                if *deadline <= Instant::now() {
                    return Err("Panel closing".into());
                }
                return Ok(url.clone());
            }
        }
        if let Some((_, _, thread)) = self.active.take() {
            thread.join().map_err(|_| "Panel stopped unexpectedly")??;
        }
        let panel = Panel::bind()?;
        let url = panel.url();
        let deadline = panel.deadline;
        let weak = self.vault.clone();
        let mut approve = self.approve;
        let worker = std::thread::Builder::new()
            .name("owner-settings".into())
            .spawn(move || {
                while let Some(left) = deadline.checked_duration_since(Instant::now()) {
                    if weak.strong_count() == 0 {
                        break;
                    }
                    if let Some(req) = panel
                        .server
                        .recv_timeout(left.min(Duration::from_secs(1)))?
                    {
                        let Some(vault) = weak.upgrade() else {
                            break;
                        };
                        if !vault
                            .lock()
                            .map_err(|_| std::io::Error::other("Panel lock"))?
                            .owner_panel
                            .as_ref()
                            .is_some_and(|p| std::sync::Weak::ptr_eq(&p.vault, &weak))
                        {
                            break;
                        }
                        panel.respond(req, &vault, &mut approve)?;
                    }
                }
                Ok(())
            })?;
        self.active = Some((url.clone(), deadline, worker));
        Ok(url)
    }
}
#[cfg(feature = "verified-search")]
impl Panel {
    /// Only the local host may install the system authorization callback.
    pub fn attach(
        vault: &std::sync::Arc<std::sync::Mutex<Vault>>,
        approve: fn(bool) -> bool,
    ) -> Result<()> {
        let mut guard = vault
            .lock()
            .map_err(|_| std::io::Error::other("Panel lock"))?;
        if guard.owner_panel.is_some() {
            return Err("Panel already attached".into());
        }
        guard.owner_panel = Some(OwnerPanel {
            vault: std::sync::Arc::downgrade(vault),
            approve,
            active: None,
        });
        Ok(())
    }
}
pub struct Panel {
    server: Server,
    host: String,
    deadline: Instant,
}
impl Panel {
    pub fn bind() -> Result<Self> {
        let server = Server::http("127.0.0.1:0").map_err(|e| e.to_string())?;
        let host = server
            .server_addr()
            .to_ip()
            .ok_or("Missing address")?
            .to_string();
        Ok(Self {
            server,
            host,
            deadline: Instant::now() + Duration::from_secs(600),
        })
    }
    pub fn url(&self) -> String {
        format!("http://{}/", self.host)
    }
    /// Call from a trusted host. Authorization is required before reading
    /// settings and on every change. The callback never receives memory text.
    pub fn serve(
        self,
        vault: &std::sync::Mutex<Vault>,
        mut approve: impl FnMut(bool) -> bool,
    ) -> Result<()> {
        while let Some(left) = self.deadline.checked_duration_since(Instant::now()) {
            let Some(req) = self.server.recv_timeout(left)? else {
                break;
            };
            self.respond(req, vault, &mut approve)?;
        }
        Ok(())
    }
    fn respond(
        &self,
        mut req: Request,
        vault: &std::sync::Mutex<Vault>,
        approve: &mut impl FnMut(bool) -> bool,
    ) -> std::io::Result<()> {
        let (code, mime, body) = self.route(&mut req, vault, approve);
        let mut response = Response::from_string(body).with_status_code(code);
        for (name,value) in [("Content-Type",mime),("Cache-Control","no-store"),("X-Content-Type-Options","nosniff"),("X-Frame-Options","DENY"),("Referrer-Policy","no-referrer"),("Permissions-Policy","camera=(), microphone=(), geolocation=()"),("Content-Security-Policy","default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'")]{
                response.add_header(Header::from_bytes(name,value).map_err(|_|std::io::Error::other("Invalid header"))?);
            }
        req.respond(response)
    }
    fn route(
        &self,
        r: &mut Request,
        vault: &std::sync::Mutex<Vault>,
        approve: &mut impl FnMut(bool) -> bool,
    ) -> (u16, &'static str, String) {
        let header = |name| {
            r.headers()
                .iter()
                .find(|h| h.field.equiv(name))
                .map(|h| h.value.as_str())
        };
        let err = |status| (status, "application/json", "{}".to_owned());
        if header("Host") != Some(&self.host)
            || !r.remote_addr().is_some_and(|p| p.ip().is_loopback())
        {
            return err(403);
        }
        match (r.method(), r.url()) {
            (&Method::Get, "/") => (
                200,
                "text/html; charset=utf-8",
                include_str!("access.html").into(),
            ),
            (&Method::Get, "/favicon.ico") => (204, "image/x-icon", String::new()),
            (&Method::Get, "/panel.css") => (
                200,
                "text/css",
                concat!(
                    include_str!("../../../../../static/protection/panel.css"),
                    include_str!("access.css")
                )
                .into(),
            ),
            (&Method::Get, "/access.js") => {
                (200, "text/javascript", include_str!("access.js").into())
            }
            (&Method::Post, "/access") => {
                if header("Origin") != Some(format!("http://{}", self.host).as_str())
                    || header("Content-Type") != Some("application/json")
                    || header("X-MemoryPilot") != Some("panel")
                    || !matches!(r.body_length(), Some(2..=65536))
                {
                    return err(403);
                }
                let mut raw = String::new();
                if r.as_reader().take(65537).read_to_string(&mut raw).is_err() || raw.len() > 65536
                {
                    return err(400);
                }
                let update = if raw == "{}" {
                    None
                } else if let Ok(change) = serde_json::from_str::<Update>(&raw) {
                    Some(change)
                } else {
                    return err(400);
                };
                if !approve(update.is_some()) || Instant::now() >= self.deadline {
                    return err(403);
                }
                let Ok(mut guard) = vault.lock() else {
                    return err(500);
                };
                if update.is_some_and(|u| guard.update(u).is_err()) {
                    return err(409);
                }
                match guard.settings() {
                    Ok(body) => (200, "application/json", body.to_string()),
                    Err(_) => err(500),
                }
            }
            _ => err(404),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn settings_are_scoped_versioned_and_never_serialize_memory() -> Result<()> {
        let path = std::env::temp_dir().join(format!("mp-access-test-{}", std::process::id()));
        let f = File::create_new(&path)?;
        std::fs::remove_file(path)?;
        let base = Transfer::from_file(f.try_clone()?, &[5; 32])?;
        base.seal(&[])?;
        let mut vault = Vault::provision(base, "owner")?;
        let key = vault.connect("app")?;
        let initial = vault.settings()?["revision"].as_u64().unwrap();
        let update = || Update {
            revision: initial,
            change: Command::Default { full: true },
        };
        vault.update(update())?;
        assert!(vault.update(update()).is_err());
        let project = Scope::Project("Sample".into());
        let id =
            vault
                .session("owner", "app", &key)?
                .add(project.clone(), "fact", "Private content")?;
        assert!(!vault.settings()?.to_string().contains("Private content"));
        vault.set_mode("app", AccessMode::Blocked)?;
        assert!(vault
            .update(Update {
                revision: vault.head.0,
                change: Command::Mode {
                    app: "app".into(),
                    mode: AccessMode::CustomFull
                }
            })
            .is_err());
        assert!(vault
            .update(Update {
                revision: vault.head.0,
                change: Command::Profile {
                    app: "app".into(),
                    full: true,
                    rights: vec![Some(true)]
                }
            })
            .is_err());
        drop(vault);
        let mut vault = Vault::open(Transfer::from_file(f.try_clone()?, &[5; 32])?, "owner")?;
        assert!(vault.session("owner", "app", &key).is_err());
        vault.update(Update {
            revision: vault.head.0,
            change: Command::Profile {
                app: "app".into(),
                full: true,
                rights: vec![Some(true), None],
            },
        })?;
        drop(vault);
        let mut vault = Vault::open(Transfer::from_file(f, &[5; 32])?, "owner")?;
        assert!(vault.session("owner", "app", &key)?.get(&id).is_none());
        assert_eq!(vault.rights("app", &Scope::Global), Some(true));
        assert_eq!(vault.rights("app", &project), None);
        assert!(vault
            .update(Update {
                revision: vault.head.0,
                change: Command::Mode {
                    app: "unknown".into(),
                    mode: AccessMode::Full
                }
            })
            .is_err());
        Ok(())
    }
}
