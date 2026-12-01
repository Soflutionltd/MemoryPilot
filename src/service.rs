//! The LaunchAgent that keeps the HTTP server running on macOS.
//!
//! launchd runs a job that names no process type as a background one and
//! holds it back as soon as the machine is busy: same binary, same store,
//! machine under load, a memory search took 3.7 to 6.1 s that way and 1.2
//! to 1.3 s as an interactive job. An installation made before the service
//! file said so is corrected by the server itself, when it starts as that
//! service.

#[cfg(any(target_os = "macos", test))]
const PROCESS_TYPE: &str = "ProcessType";

/// The service file with the interactive process type added, or `None`
/// when it already speaks of a process type, however that is written, or
/// is not the XML property list this program's scripts write (nothing is
/// guessed about another form).
#[cfg(any(target_os = "macos", test))]
fn interactive(plist: &str) -> Option<String> {
    if plist.contains(PROCESS_TYPE) || !plist.trim_start().starts_with("<?xml") {
        return None;
    }
    let end = plist.rfind("</dict>")?;
    // The last dictionary closed is the job itself only when nothing but
    // the end of the list follows it.
    if plist[end + "</dict>".len()..].trim() != "</plist>" {
        return None;
    }
    Some(format!("{}  <key>{}</key><string>Interactive</string>\n{}", &plist[..end], PROCESS_TYPE, &plist[end..]))
}

/// Called by the HTTP server when it starts. Does something only on macOS,
/// in the process launchd started as the MemoryPilot service, and only
/// when its file names no process type: the file is then rewritten in one
/// step, after `plutil` has read the new one. launchd reads the file when
/// it loads the job, so the change applies from the next login.
pub fn keep_interactive() {
    #[cfg(target_os = "macos")]
    {
        use crate::migrate_layout::{service_plist, SERVICE};
        if std::env::var("XPC_SERVICE_NAME").as_deref() != Ok(SERVICE) {
            return;
        }
        // The file itself when the path is a link to it (settings kept in a
        // repository): the link stays, what it points to is corrected.
        let Some(path) = service_plist().and_then(|path| path.canonicalize().ok()) else { return };
        let outcome = std::fs::read_to_string(&path).map_err(|error| error.to_string()).and_then(|plist| match interactive(&plist) {
            None => Ok(false),
            Some(fixed) => {
                let draft = path.with_extension("plist.new");
                std::fs::write(&draft, fixed).map_err(|error| error.to_string())?;
                // The corrected file keeps the permissions of the one it replaces.
                let kept = std::fs::metadata(&path).and_then(|meta| std::fs::set_permissions(&draft, meta.permissions()));
                if let Err(error) = kept {
                    let _ = std::fs::remove_file(&draft);
                    return Err(error.to_string());
                }
                let read = std::process::Command::new("plutil").arg("-lint").arg(&draft).output();
                if !read.is_ok_and(|out| out.status.success()) {
                    let _ = std::fs::remove_file(&draft);
                    return Err("plutil does not read the corrected file".to_string());
                }
                std::fs::rename(&draft, &path).map_err(|error| error.to_string()).map(|_| true)
            }
        });
        match outcome {
            Ok(true) => eprintln!(
                "[MemoryPilot] {} now runs the server as an interactive job (macOS held it back as a background one); this applies from your next login.",
                path.display()
            ),
            Ok(false) => {}
            Err(error) => eprintln!("[MemoryPilot] {} left as it is, the server stays a background job: {}", path.display(), error),
        }
    }
}

/// Port the service listens on unless another is asked for.
const DEFAULT_PORT: u16 = 7437;

/// The service file: this binary as an HTTP server on `port`, kept running,
/// as an interactive job (see the top of this file), its output in `log`.
#[cfg(any(target_os = "macos", test))]
fn plist(label: &str, binary: &str, port: u16, log: &str) -> String {
    let xml = |text: &str| text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
         <plist version=\"1.0\"><dict>\n  \
         <key>Label</key><string>{label}</string>\n  \
         <key>ProgramArguments</key><array><string>{binary}</string><string>--http</string><string>{port}</string></array>\n  \
         <key>RunAtLoad</key><true/>\n  \
         <key>KeepAlive</key><true/>\n  \
         <key>{process_type}</key><string>Interactive</string>\n  \
         <key>StandardErrorPath</key><string>{log}</string>\n  \
         <key>StandardOutPath</key><string>{log}</string>\n\
         </dict></plist>\n",
        label = xml(label),
        binary = xml(binary),
        port = port,
        process_type = PROCESS_TYPE,
        log = xml(log),
    )
}

/// `MemoryPilot --service install [PORT] | remove | status`: the local
/// server every agent shares (see `relay`). It listens on this machine only
/// and asks for the token of the installation. Returns the exit code.
pub fn run_cli(args: &[String]) -> i32 {
    let action = args.iter().position(|a| a == "--service").and_then(|at| args.get(at + 1)).map(String::as_str);
    #[cfg(target_os = "macos")]
    {
        let port = args.iter().filter_map(|a| a.parse::<u16>().ok()).next().unwrap_or(DEFAULT_PORT);
        match action {
            Some("install") => macos::install(port),
            Some("remove") => macos::remove(),
            Some("status") => macos::status(),
            _ => {
                eprintln!("Usage: MemoryPilot --service install [PORT] | remove | status");
                2
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = action;
        eprintln!(
            "The service is set up by this command on macOS only. Here, keep `MemoryPilot --http {}` running (a systemd user unit, a startup entry): the agents use it as soon as it is up.",
            DEFAULT_PORT
        );
        2
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use crate::migrate_layout::SERVICE;
    use std::path::PathBuf;
    use std::process::Command;

    fn domain() -> Option<String> {
        let uid = Command::new("id").arg("-u").output().ok().filter(|out| out.status.success())?;
        Some(format!("gui/{}", String::from_utf8_lossy(&uid.stdout).trim()))
    }

    fn file() -> Option<PathBuf> {
        Some(dirs::home_dir()?.join("Library/LaunchAgents").join(format!("{}.plist", SERVICE)))
    }

    fn loaded(domain: &str) -> bool {
        Command::new("launchctl").args(["print", &format!("{}/{}", domain, SERVICE)]).output().is_ok_and(|out| out.status.success())
    }

    fn launchctl(args: &[&str], file: &std::path::Path) -> bool {
        Command::new("launchctl").args(args).arg(file).output().is_ok_and(|out| out.status.success())
    }

    pub fn install(port: u16) -> i32 {
        let (Some(domain), Some(file)) = (domain(), file()) else {
            eprintln!("✗ no home folder or no user session: the service was not installed");
            return 1;
        };
        // A file already there is the user's, or an earlier install: it is
        // kept as it is and only loaded when it is not.
        if !file.is_file() {
            let binary = match std::env::current_exe().and_then(|path| path.canonicalize()) {
                Ok(path) => path,
                Err(error) => {
                    eprintln!("✗ this program does not find its own path ({}): the service was not installed", error);
                    return 1;
                }
            };
            let Some(log) = memorypilot_core::layout::path(memorypilot_core::layout::Area::Logs, "http.log") else {
                eprintln!("✗ no home folder: the service was not installed");
                return 1;
            };
            let written = [file.parent(), log.parent()]
                .into_iter()
                .flatten()
                .try_for_each(std::fs::create_dir_all)
                .and_then(|_| std::fs::write(&file, super::plist(SERVICE, &binary.to_string_lossy(), port, &log.to_string_lossy())));
            if let Err(error) = written {
                eprintln!("✗ {}: {}", file.display(), error);
                return 1;
            }
        }
        if !loaded(&domain) && !launchctl(&["bootstrap", &domain], &file) {
            eprintln!("✗ launchctl did not load {}", file.display());
            return 1;
        }
        println!("▸ local server installed ({}): every agent on this Mac shares its loaded models", file.display());
        println!("  It listens on 127.0.0.1 only. Remove it with: MemoryPilot --service remove");
        0
    }

    pub fn remove() -> i32 {
        let (Some(domain), Some(file)) = (domain(), file()) else {
            eprintln!("✗ no home folder or no user session");
            return 1;
        };
        if loaded(&domain) && !launchctl(&["bootout", &domain], &file) {
            eprintln!("✗ launchctl did not stop the service; {} was left in place", file.display());
            return 1;
        }
        match std::fs::remove_file(&file) {
            Ok(()) => println!("▸ local server removed: each agent runs its own MemoryPilot again"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => println!("▸ no local server was installed"),
            Err(error) => {
                eprintln!("✗ {}: {}", file.display(), error);
                return 1;
            }
        }
        0
    }

    pub fn status() -> i32 {
        let installed = file().is_some_and(|file| file.is_file());
        let running = domain().is_some_and(|domain| loaded(&domain));
        let answering = crate::hooks::running_server().map(|(port, _)| port);
        println!("installed: {}", if installed { "yes" } else { "no" });
        println!("loaded by launchd: {}", if running { "yes" } else { "no" });
        match answering {
            Some(port) => println!("server: running on 127.0.0.1:{}", port),
            None => println!("server: not running"),
        }
        if installed && running && answering.is_some() { 0 } else { 1 }
    }
}

#[cfg(test)]
mod tests {
    use super::interactive;

    #[test]
    fn the_service_file_is_one_the_server_would_leave_alone_and_escapes_its_paths() {
        let file = super::plist("com.example.mp", "/Users/a&b/bin/MemoryPilot", 7437, "/Users/a&b/<logs>/http.log");
        assert_eq!(interactive(&file), None, "already an interactive job");
        assert!(file.contains("<string>/Users/a&amp;b/bin/MemoryPilot</string><string>--http</string><string>7437</string>"), "{file}");
        assert!(file.contains("<string>/Users/a&amp;b/&lt;logs&gt;/http.log</string>"), "{file}");
        assert!(file.trim_end().ends_with("</dict></plist>"));
    }

    const WRITTEN_BY_THE_SCRIPT: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\n  <key>Label</key><string>com.soflution.memorypilot-http</string>\n  <key>KeepAlive</key><true/>\n</dict></plist>\n";

    #[test]
    fn a_service_file_without_a_process_type_gets_the_interactive_one() {
        let fixed = interactive(WRITTEN_BY_THE_SCRIPT).expect("corrected");
        assert!(fixed.ends_with("  <key>KeepAlive</key><true/>\n  <key>ProcessType</key><string>Interactive</string>\n</dict></plist>\n"), "{fixed}");
        assert_eq!(interactive(&fixed), None, "corrected once");
    }

    #[test]
    fn a_file_rewritten_by_a_tool_and_one_with_nested_dictionaries_are_corrected_at_the_job_level() {
        let nested = "<?xml version=\"1.0\"?>\n<plist version=\"1.0\">\n<dict>\n\t<key>EnvironmentVariables</key>\n\t<dict>\n\t\t<key>A</key>\n\t\t<string>1</string>\n\t</dict>\n\t<key>Label</key>\n\t<string>x</string>\n</dict>\n</plist>\n";
        let fixed = interactive(nested).expect("corrected");
        assert!(fixed.ends_with("\t<string>x</string>\n  <key>ProcessType</key><string>Interactive</string>\n</dict>\n</plist>\n"), "{fixed}");
        assert_eq!(fixed.matches("</dict>").count(), 2);
    }

    #[test]
    fn a_choice_already_made_and_a_file_of_another_form_are_left_alone() {
        let background = WRITTEN_BY_THE_SCRIPT.replace("</dict></plist>", "  <key>ProcessType</key><string>Background</string>\n</dict></plist>");
        assert_eq!(interactive(&background), None, "the user chose a process type");
        let spaced = WRITTEN_BY_THE_SCRIPT.replace("</dict></plist>", "  <key>ProcessType</key >\n  <string>Adaptive</string>\n</dict></plist>");
        assert_eq!(interactive(&spaced), None, "a choice is a choice however the key is written");
        assert_eq!(interactive("bplist00\u{1}binary"), None);
        assert_eq!(interactive("<?xml version=\"1.0\"?><plist><array><dict></dict></array></plist>"), None);
        assert_eq!(interactive(""), None);
    }
}
