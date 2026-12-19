//! One local decision for one immutable request. No token, environment flag,
//! or JSON field can assert approval. Only local interactive calls can request verification.
use serde_json::Value;
#[cfg(not(test))]
use std::sync::Mutex;

#[cfg(not(test))]
static PROMPT: Mutex<()> = Mutex::new(());

pub(crate) fn local(text: &str) -> &str {
    static FRENCH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*FRENCH.get_or_init(|| crate::db::user_locale().to_lowercase().starts_with("fr")) {
        return text;
    }
    match text {
        "Read or publish a task handoff" => "Publier une passation de tâche",
        "Rate a memory's usefulness" => "Évaluer l’utilité d’un souvenir",
        "Clear session notes" => "Effacer les notes de session",
        "Unlock Notes" => "Déverrouiller Notes",
        "Update a note" => "Modifier une note",
        "Update a memory" => "Modifier un souvenir",
        "Permanently delete a credential" => "Supprimer définitivement un identifiant",
        "Archive one memory" => "Archiver un souvenir",
        "Delete a memory" => "Supprimer un souvenir",
        "Register a project" => "Enregistrer un projet",
        "Merge projects" => "Fusionner des projets",
        "Merge two projects" => "Fusionner deux projets",
        "Rename a project" => "Renommer un projet",
        "Change a setting" => "Modifier un réglage",
        "Archive expired memories" => "Archiver les souvenirs expirés",
        "Compress old memories" => "Compresser les anciens souvenirs",
        "Run garbage collection" => "Nettoyer la mémoire et les archives",
        "End a knowledge triple" => "Invalider une relation",
        "Pin a memory" => "Épingler un souvenir",
        "Unpin a memory" => "Retirer une épingle",
        "Undo one recent addition" => "Annuler un ajout récent",
        "Change a protection rule" => "Modifier une règle de protection",
        "Delete several memories" => "Supprimer plusieurs souvenirs",
        "Merge duplicate memories" => "Fusionner les doublons",
        "Rebuild episode summaries" => "Recalculer les résumés",
        "Archive old transcripts" => "Archiver les anciennes transcriptions",
        "Hide outdated memories" => "Masquer des souvenirs obsolètes",
        "Record the status of a memory" => "Modifier le statut d’un souvenir",
        "Require approval to replace a memory" => "Authentification pour remplacer un souvenir",
        "Require approval to merge or archive memories" => {
            "Authentification pour fusionner ou archiver"
        }
        "Require approval to unpin a memory" => "Authentification pour retirer une épingle",
        "Enable" => "Activer",
        "Disable" => "Désactiver",
        "allow" => "Toujours autorisé",
        "ask" => "Toujours demander",
        "deny" => "Refusé",
        "set recent AI corrections to" => "Régler les corrections de l’IA sur",
        "memory" => "souvenir",
        "memories" => "souvenirs",
        "delete older update backups" => "Supprimer les anciennes sauvegardes de mise à jour",
        "Undo a recent AI mistake" => "Annuler une erreur récente de l’IA",
        "Archive a replaced memory" => "Archiver un souvenir remplacé",
        "Archive an exact duplicate" => "Archiver un doublon exact",
        "Archive one ordinary memory" => "Archiver un souvenir ordinaire",
        "Publish a task handoff" => "Publier une passation entre agents",
        "Rate a memory" => "Évaluer un souvenir",
        "Allow memory edits and archiving, block permanent deletion" => "Autoriser les modifications et l’archivage, bloquer la suppression définitive",
        "Return to individual rules and resume archive expiry" => "Revenir aux règles individuelles et rétablir l’expiration des archives",
        "Replace a memory" => "Remplacer un souvenir",
        "Merge or archive in bulk" => "Fusionner ou archiver en masse",
        "Delete a protected memory" => "Supprimer un souvenir protégé",
        "Purge expired items and trash" => "Purger les éléments expirés et la corbeille",
        "Change rules through an agent" => "Modifier les règles via un agent",
        _ => text,
    }
}

pub(crate) fn reason(title: &str, args: &Value) -> String {
    let mut message = format!("MemoryPilot: {}", local(title));
    if let Some(id) = args["id"].as_str().filter(|id| {
        !id.is_empty() && id.len() <= 64 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
    }) {
        message.push_str(&format!(" ({id})"));
    }
    if let Some(count) = args["confirm"].as_u64() {
        message.push_str(&format!(
            " ({count} {})",
            local(if count == 1 { "memory" } else { "memories" })
        ));
    }
    message
}

#[cfg(test)]
pub(crate) fn verify(_: &str) -> bool {
    panic!("Unit tests must inject an approval decision");
}

#[test]
#[should_panic(expected = "Unit tests must inject an approval decision")]
fn unit_tests_cannot_prompt_the_device_owner() {
    verify("Test request");
}

#[cfg(not(test))]
pub(crate) fn verify(message: &str) -> bool {
    let Ok(_guard) = PROMPT.try_lock() else {
        return false;
    };
    native(message)
}

#[cfg(not(test))]
#[cfg(target_os = "macos")]
fn native(message: &str) -> bool {
    mac_dialog(message).unwrap_or(false)
}

// AppKit must own the main thread. Run the signed executable in a dedicated
// mode with private pipes, never a shell or a user-supplied helper path.
#[cfg(all(target_os = "macos", not(test)))]
fn mac_dialog(message: &str) -> std::io::Result<bool> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    use std::{
        io::Write,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };
    let path = std::env::temp_dir().join("memorypilot-approval.lock");
    let mut lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .read(true)
        .write(true)
        .open(path)?;
    if lock.try_lock().is_err() {
        return Ok(false);
    }
    let meta = lock.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0 {
        return Ok(false);
    }
    if meta.len() != 0 && meta.modified()?.elapsed().unwrap_or_default() < Duration::from_secs(60) {
        return Ok(false);
    }
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--local-approval")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let sent = child
        .stdin
        .take()
        .is_some_and(|mut pipe| pipe.write_all(message.as_bytes()).is_ok());
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if sent && status.success() && child.wait_with_output()?.stdout == b"approved\n" {
                return Ok(true);
            }
            break;
        }
        if !sent || start.elapsed() > Duration::from_secs(70) {
            let _ = child.kill();
            child.wait()?;
            break;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    lock.write_all(b"1")?;
    Ok(false)
}

#[cfg(all(target_os = "macos", not(test)))]
pub(crate) fn run_window() -> ! {
    use std::io::Read;
    unsafe extern "C" {
        fn mp_approve(reason: *const std::ffi::c_char, french: i32) -> i32;
    }
    let mut message = String::new();
    if std::io::stdin()
        .take(1025)
        .read_to_string(&mut message)
        .is_err()
        || message.len() > 1024
        || !message.starts_with("MemoryPilot: ")
    {
        std::process::exit(1);
    }
    let Ok(reason) = std::ffi::CString::new(&message[13..]) else {
        std::process::exit(1)
    };
    let french = crate::db::user_locale().to_lowercase().starts_with("fr");
    // SAFETY: this runs on the main thread and reason lives through the dialog.
    if unsafe { mp_approve(reason.as_ptr(), i32::from(french)) } == 1 {
        println!("approved");
        std::process::exit(0);
    }
    std::process::exit(1)
}

#[cfg(not(test))]
#[cfg(target_os = "linux")]
fn native(message: &str) -> bool {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};
    // Field 22, counted after the final ')' because comm can contain spaces and parentheses.
    let Ok(stat) = std::fs::read_to_string("/proc/self/stat") else {
        return false;
    };
    let Some(start) = stat
        .rsplit_once(')')
        .and_then(|(_, tail)| tail.split_whitespace().nth(19))
        .and_then(|field| field.parse::<u64>().ok())
    else {
        return false;
    };
    // SAFETY: getuid takes no arguments and cannot fail.
    let uid = unsafe { libc::getuid() };
    if uid == 0 {
        return false;
    }
    let subject = format!("{},{start},{uid}", std::process::id());
    let Ok(mut child) = Command::new("/usr/bin/pkcheck")
        .env_clear()
        .args([
            "--action-id",
            "com.soflution.memorypilot.change",
            "--process",
            &subject,
            "--detail",
            "operation",
            message,
            "--allow-user-interaction",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => break,
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

#[cfg(not(test))]
#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
fn native(_: &str) -> bool {
    false
}

#[cfg(not(test))]
#[cfg(target_os = "windows")]
fn native(message: &str) -> bool {
    let reason = message.to_owned();
    std::thread::Builder::new()
        .spawn(move || windows_hello(&reason).unwrap_or(false))
        .is_ok_and(|worker| worker.join().unwrap_or(false))
}

#[cfg(not(test))]
#[cfg(target_os = "windows")]
fn windows_hello(message: &str) -> windows::core::Result<bool> {
    use std::time::{Duration, Instant};
    use windows::core::{factory, w, HSTRING};
    use windows::Security::Credentials::UI::{UserConsentVerificationResult, UserConsentVerifier};
    use windows::Win32::Foundation::HWND;
    use windows::Win32::System::WinRT::{
        IUserConsentVerifierInterop, RoInitialize, RoUninitialize, RO_INIT_MULTITHREADED,
    };
    use windows::Win32::UI::WindowsAndMessaging::{CreateWindowExW, DestroyWindow, WS_POPUP};
    use windows_future::{AsyncStatus, IAsyncOperation};

    struct Apartment;
    impl Drop for Apartment {
        fn drop(&mut self) {
            // SAFETY: paired with successful initialization on this worker.
            unsafe { RoUninitialize() };
        }
    }
    struct Owner(HWND);
    impl Drop for Owner {
        fn drop(&mut self) {
            // SAFETY: this worker owns the hidden window until verification ends.
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }

    // SAFETY: a dedicated thread owns the apartment and the dialog parent.
    unsafe { RoInitialize(RO_INIT_MULTITHREADED)? };
    let _apartment = Apartment;
    let owner = Owner(unsafe {
        CreateWindowExW(
            Default::default(),
            w!("STATIC"),
            w!("MemoryPilot"),
            WS_POPUP,
            0,
            0,
            1,
            1,
            None,
            None,
            None,
            None,
        )?
    });
    let verifier = factory::<UserConsentVerifier, IUserConsentVerifierInterop>()?;
    let operation: IAsyncOperation<UserConsentVerificationResult> =
        unsafe { verifier.RequestVerificationForWindowAsync(owner.0, &HSTRING::from(message))? };
    let deadline = Instant::now() + Duration::from_secs(60);
    while operation.Status()? == AsyncStatus::Started {
        if Instant::now() >= deadline {
            operation.Cancel()?;
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Ok(operation.GetResults()? == UserConsentVerificationResult::Verified)
}
