//! macOS launchd entry point. Never send a key to another executable.
use super::*;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::OpenOptionsExt;
use std::process::{Child, Command, Stdio};

include!("localvault.rs");

fn cipher(home: &Path, reference: &Value) -> Fallible<XChaCha20Poly1305> {
    let value=Hub::connect(home,"MemoryPilot recovery")?.password(reference)?;
    let key = Zeroizing::new(<[u8; 32]>::from(Sha256::digest(value.as_bytes())));
    XChaCha20Poly1305::new_from_slice(&*key).map_err(|_| "Invalid key".into())
}

fn execute_daily() -> Fallible<()> {
    let home = dirs::home_dir().ok_or("Missing home")?;
    let root = home.join(".MemoryPilot/config/daily-recovery");
    let lock = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(root.join("lock"))?;
    lock.try_lock()?;
    let state = root.join("last-verified.json");
    let today = chrono::Local::now().format("%F").to_string();
    if state.try_exists()? && serde_json::from_slice::<Value>(&fs::read(&state)?)?["date"] == today
    {
        return Ok(());
    }
    let cloud = home.join("Library/Mobile Documents/com~apple~CloudDocs/MemoryPilot");
    if !cloud.is_dir() || cloud.canonicalize()? != cloud {
        return Err("Unavailable cloud folder".into());
    }
    let reference: Value = serde_json::from_slice(&fs::read(root.join("reference.json"))?)?;
    let key = cipher(&home, &reference)?;
    let version = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let folder = cloud.join(&version);
    let saved = save(
        [
            &layout::memory_db().ok_or("Missing memory")?,
            &layout::conversations_db().ok_or("Missing index")?,
        ],
        &folder,
        &key,
    )?;
    let verified = recover(&folder, None, &key)?;
    if verified.created != saved.created || verified.images != saved.images {
        return Err("Verification failed".into());
    }
    let status = json!({"date":today,"version":version,"snapshot":saved.created,"memories":saved.images[0].rows,"conversations":saved.images[1].rows});
    let pending = root.join(format!("{version}.pending"));
    let mut file = create(&pending)?;
    serde_json::to_writer(&mut file, &status)?;
    file.sync_all()?;
    fs::rename(pending, state)?;
    sync_dir(&root)?;
    // Only here: the copy of the day has just been read back in full.
    if let Err(error) = remove_old_copies(&cloud, &version) {
        eprintln!("{} MemoryPilot daily backup saved, older copies not all removed: {}", chrono::Utc::now(), error);
    }
    Ok(())
}

/// Days whose copies are all kept, counted in days that have one: a week
/// without a backup removes nothing.
const DAYS_KEPT: usize = 7;
const COPY_FILES: [&str; 3] = ["conversations.db.mp1", "manifest.mp1", "memory.db.mp1"];

/// Whether `name` is a copy folder as `execute_daily` names them.
fn is_copy_name(name: &str) -> bool {
    name.len() == 16 && chrono::NaiveDateTime::parse_from_str(name, "%Y%m%dT%H%M%SZ").is_ok()
}

/// The copies to remove: those older than the last [`DAYS_KEPT`] days that
/// are not the last one of their month. Each copy holds the whole memory.
fn old_copies(mut names: Vec<String>) -> Vec<String> {
    names.sort_unstable_by(|a, b| b.cmp(a));
    let (mut days, mut months) = (std::collections::HashSet::new(), std::collections::HashSet::new());
    names
        .into_iter()
        .filter(|name| {
            let last_of_month = months.insert(name[..6].to_string());
            let recent = days.contains(&name[..8]) || (days.len() < DAYS_KEPT && days.insert(name[..8].to_string()));
            !last_of_month && !recent
        })
        .collect()
}

/// Whether `folder` holds the files of a finished copy and nothing else. The
/// manifest is written last: a save cut short has none.
fn is_complete_copy(folder: &Path) -> Fallible<bool> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        files.push(entry?.file_name());
    }
    files.sort_unstable();
    Ok(files == COPY_FILES)
}

/// Removes the old copies from `cloud`, and nothing else. A folder that is a
/// link, unfinished or holds any other file is left as it is and never
/// stands for a day or a month.
fn remove_old_copies(cloud: &Path, just_saved: &str) -> Fallible<()> {
    let mut names = Vec::new();
    for entry in fs::read_dir(cloud)? {
        let entry = entry?;
        let Ok(name) = entry.file_name().into_string() else { continue };
        if entry.file_type()?.is_dir() && is_copy_name(&name) && is_complete_copy(&entry.path())? {
            names.push(name);
        }
    }
    if !names.iter().any(|name| name == just_saved) {
        return Err("the new copy is not in the folder".into());
    }
    for name in old_copies(names) {
        let folder = cloud.join(name);
        for file in COPY_FILES {
            fs::remove_file(folder.join(file))?;
        }
        fs::remove_dir(&folder)?;
    }
    sync_dir(cloud)
}

pub fn run() -> i32 {
    // The errors are fixed sentences or system errors, never a vault answer.
    match execute_daily() {
        Ok(()) => 0,
        Err(error) => {
            eprintln!(
                "{} MemoryPilot daily backup failed: {}. The next hourly run tries again.",
                chrono::Utc::now(),
                error
            );
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_seven_days_and_the_last_copy_of_each_month() {
        let names = |days: &[&str]| days.iter().map(|day| format!("{day}T090006Z")).collect::<Vec<_>>();
        let mut all = names(&[
            "20261015", "20261031", "20261102", "20261220", "20261231", "20270101", "20270102", "20270103", "20270105", "20270106",
            "20270107", "20270108",
        ]);
        all.push("20270102T140000Z".to_string());
        let mut removed = old_copies(all);
        removed.sort_unstable();
        assert_eq!(removed, names(&["20261015", "20261220"]), "a missed day does not count, both copies of a kept day stay");
        assert!(is_copy_name("20270102T140000Z"));
        assert!(!["mp-trial-abc", "20279999T090006Z", "notes"].into_iter().any(is_copy_name));
        assert!(old_copies(names(&["20250101", "20250102", "20260301"])).is_empty(), "few copies: none is old");
    }

    #[test]
    fn removes_only_complete_copies_and_only_beside_the_new_one() {
        let cloud = std::env::temp_dir().join(format!("mp-daily-copies-{}", std::process::id()));
        let _ = fs::remove_dir_all(&cloud);
        let copy = |day: u32| {
            let name = format!("202612{day:02}T090006Z");
            fs::create_dir_all(cloud.join(&name)).unwrap();
            for file in COPY_FILES {
                fs::write(cloud.join(&name).join(file), b"x").unwrap();
            }
            name
        };
        let copies: Vec<String> = (1..=10).map(copy).collect();
        fs::write(cloud.join(&copies[1]).join("mine.txt"), b"x").unwrap();
        fs::create_dir_all(cloud.join("mp-trial-abc")).unwrap();
        // A save cut short on the last day of November: the good copy of the 29th stays.
        let november = cloud.join("20261129T090006Z");
        fs::rename(cloud.join(&copies[0]), &november).unwrap();
        fs::create_dir_all(cloud.join("20261130T090006Z")).unwrap();
        copy(1);

        assert!(remove_old_copies(&cloud, "20261211T090006Z").is_err(), "without the new copy nothing goes");
        assert!(copies.iter().all(|name| cloud.join(name).exists()));

        remove_old_copies(&cloud, &copies[9]).unwrap();
        let left: Vec<bool> = copies.iter().map(|name| cloud.join(name).exists()).collect();
        assert_eq!(left, [false, true, false, true, true, true, true, true, true, true]);
        assert!(cloud.join("mp-trial-abc").exists() && november.join("manifest.mp1").exists());
        fs::remove_dir_all(&cloud).unwrap();
    }

    #[test]
    fn rejects_ambiguous_moved_or_archived_items() {
        let item = json!({"account_id":"a","vault_id":"b","id":"c","title":"Test","has_password":true,"archived":false,"deleted":false});
        assert!(matches_item(&json!([item]), &item));
        assert!(!matches_item(&json!([item, item]), &item));
        for key in [
            "vault_id",
            "id",
            "account_id",
            "title",
            "archived",
            "deleted",
            "has_password",
        ] {
            let mut changed = item.clone();
            changed[key] = Value::Null;
            assert!(!matches_item(&json!([changed]), &item));
        }
    }
}
