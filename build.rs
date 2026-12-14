//! Embed VERSIONINFO + application manifest + icon into the Windows exe.
//! Runs only when the *host* is Windows (release CI). Linux `clippy-windows`
//! cross type-checking does not need rc.exe.

fn main() {
    println!("cargo:rerun-if-changed=packaging/windows/instscreen.manifest");
    println!("cargo:rerun-if-changed=packaging/windows/instscreen.ico");
    embed_windows_resources();
}

#[cfg(windows)]
fn embed_windows_resources() {
    let version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".into());
    let file_version = format!("{version}.0");
    let mut res = winresource::WindowsResource::new();
    res.set("ProductName", "instScreen");
    res.set(
        "FileDescription",
        "instScreen - share your screen with a link",
    );
    res.set("CompanyName", "instScreen");
    res.set("InternalName", "instscreen");
    res.set("OriginalFilename", "instscreen.exe");
    res.set(
        "LegalCopyright",
        "Copyright (c) 2026 Eduardo Tai de Salles Rodrigues",
    );
    res.set("Comments", "https://instscreen.com.br/");
    res.set("ProductVersion", &version);
    res.set("FileVersion", &version);
    res.set_icon("packaging/windows/instscreen.ico");
    let manifest = std::fs::read_to_string("packaging/windows/instscreen.manifest")
        .expect("packaging/windows/instscreen.manifest")
        .replace("__VERSION__", &file_version);
    res.set_manifest(&manifest);
    res.set_language(0x0409); // English (US)
    res.compile()
        .expect("winresource: VERSIONINFO / manifest / icon");
}

#[cfg(not(windows))]
fn embed_windows_resources() {}
