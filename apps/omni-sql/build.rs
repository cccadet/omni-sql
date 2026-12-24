// Embeds the application icon and the version information on Windows. GPUI
// loads icon resource 1 for the window and the taskbar; Explorer shows it for
// the executable, with the product name and version.
fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    println!("cargo::rerun-if-changed=omni-sql.rc");
    println!("cargo::rerun-if-changed=assets/omni-sql.ico");
    #[cfg(windows)]
    {
        embed_resource::compile("omni-sql.rc", embed_resource::NONE).manifest_optional().unwrap();
        embed_resource::compile(version_resource(), embed_resource::NONE).manifest_optional().unwrap();
    }
}

/// Writes the version resource with the package's version. The same names and
/// numbers as the installer's (scripts/package-windows.ps1): beta N is the
/// fourth number, and a stable has 0. Code signing requires them.
#[cfg(windows)]
fn version_resource() -> std::path::PathBuf {
    let var = |name: &str| std::env::var(name).unwrap();
    let version = var("CARGO_PKG_VERSION");
    let beta: u16 = var("CARGO_PKG_VERSION_PRE").strip_prefix("beta.").and_then(|n| n.parse().ok()).unwrap_or(0);
    let numeric = format!("{},{},{},{beta}", var("CARGO_PKG_VERSION_MAJOR"), var("CARGO_PKG_VERSION_MINOR"), var("CARGO_PKG_VERSION_PATCH"));
    let path = std::path::Path::new(&var("OUT_DIR")).join("version.rc");
    // 0x40004: Windows; 1: an application; 0409 04B0: US English, Unicode.
    let text = format!(
        r#"1 VERSIONINFO
FILEVERSION {numeric}
PRODUCTVERSION {numeric}
FILEOS 0x40004L
FILETYPE 0x1L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "ProductName", "omni-sql"
      VALUE "ProductVersion", "{version}"
      VALUE "FileDescription", "omni-sql"
      VALUE "FileVersion", "{version}"
      VALUE "OriginalFilename", "omni-sql.exe"
      VALUE "LegalCopyright", "MIT License"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    std::fs::write(&path, text).unwrap();
    path
}
