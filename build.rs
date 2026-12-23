fn main() {
    let target = std::env::var("TARGET").unwrap_or_default();
    let profile = std::env::var("PROFILE").unwrap_or_default();
    if target.contains("windows-gnu") {
        println!(
            "cargo:rustc-link-arg-bins=-Wl,--major-os-version,6,--minor-os-version,2,--major-subsystem-version,6,--minor-subsystem-version,2"
        );
    } else if target.contains("windows-msvc") && profile == "release" {
        println!("cargo:rustc-link-arg-bins=/SUBSYSTEM:WINDOWS,6.02");
    }
}
