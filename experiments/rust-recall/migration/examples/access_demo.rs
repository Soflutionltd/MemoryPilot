//! Synthetic UI exercise only. No path, owner or secret supplied by the caller.
use memorypilot_transfer::{
    vault::{panel::Panel, Scope, Vault},
    Result, Transfer,
};
use std::sync::Mutex;
fn main() -> Result<()> {
    let path = std::env::temp_dir().join(format!("mp-settings-demo-{}", std::process::id()));
    let file = std::fs::File::create_new(&path)?;
    std::fs::remove_file(path)?;
    let transfer = Transfer::from_file(file, &[7; 32])?;
    transfer.seal(&[])?;
    let mut vault = Vault::provision(transfer, "sample")?;
    vault.set_full_default(true)?;
    let key = vault.connect("Nexa")?;
    let _second = vault.connect("Codex")?;
    let mut session = vault.session("sample", "Nexa", &key)?;
    for name in ["Atlas", "Orchid"] {
        session.add(Scope::Project(name.into()), "note", "Sample")?;
    }
    let panel = Panel::bind()?;
    println!("{}", panel.url());
    panel.serve(&Mutex::new(vault), |_| true)
}
