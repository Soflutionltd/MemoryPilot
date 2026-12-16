fn main() {
    println!("cargo:rerun-if-changed=native");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos") {
        cc::Build::new()
            .file("native/approval.m")
            .flag("-fobjc-arc")
            .flag("-fblocks")
            .compile("mp_approval");
        for framework in ["LocalAuthentication", "Foundation"] {
            println!("cargo:rustc-link-lib=framework={framework}");
        }
    }
}
