//! One-shot signed launchd rehearsal, without access to the live service.
#[cfg(target_os = "macos")]
fn main() {
    let Some(folder) = std::env::args_os().nth(1) else {
        std::process::exit(2)
    };
    match memorypilot_transfer::vault::personal::verify_startup(
        std::path::Path::new(&folder),
        std::env::args().nth(2),
    ) {
        Ok(report) => println!("{report}"),
        Err(error) => {
            eprintln!("Startup rehearsal failed: {error}");
            std::process::exit(1)
        }
    }
}
#[cfg(not(target_os = "macos"))]
fn main() {
    std::process::exit(2)
}
