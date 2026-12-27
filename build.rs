//! Embeds the application icon and version information into the Windows executable
//! (visible in Explorer, shortcuts and the taskbar).

fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/icon.ico");
    res.set("ProductName", "Perf Monitor");
    res.set("FileDescription", "Perf Monitor — performance overlay");
    res.set("LegalCopyright", "MIT License");
    if let Err(err) = res.compile() {
        // Do not break the build if the Windows SDK resource compiler is unavailable.
        println!("cargo:warning=could not embed Windows resources: {err}");
    }
}
