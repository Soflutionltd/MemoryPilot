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

#[cfg(test)]
mod tests {
    use super::interactive;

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
