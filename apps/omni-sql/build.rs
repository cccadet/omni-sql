// Embeds the application icon on Windows. GPUI loads icon resource 1 for the
// window and the taskbar; Explorer shows it for the executable.
fn main() {
    println!("cargo::rerun-if-changed=omni-sql.rc");
    println!("cargo::rerun-if-changed=assets/omni-sql.ico");
    #[cfg(windows)]
    embed_resource::compile("omni-sql.rc", embed_resource::NONE).manifest_optional().unwrap();
}
