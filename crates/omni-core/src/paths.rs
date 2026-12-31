//! Where the app keeps its data, and the Microsoft Store package it runs
//! from, if any.

use std::path::PathBuf;
use std::sync::OnceLock;

/// The family name of the MSIX package this executable was installed from
/// (the Microsoft Store version), or `None` for every other copy.
///
/// A program that a packaged app starts gets that app's identity: the
/// `omni-sql mcp` of an ordinary copy has Claude Desktop's when Claude Desktop
/// starts it. So the executable itself must be inside the package.
pub fn package_family() -> Option<&'static str> {
    static FAMILY: OnceLock<Option<String>> = OnceLock::new();
    FAMILY.get_or_init(find_package_family).as_deref()
}

#[cfg(windows)]
fn find_package_family() -> Option<String> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentPackageFamilyName(length: *mut u32, name: *mut u16) -> i32;
        fn GetCurrentPackagePath(length: *mut u32, path: *mut u16) -> i32;
    }
    fn read(call: unsafe extern "system" fn(*mut u32, *mut u16) -> i32) -> Option<String> {
        // Room for the longest path; a family name has at most 64 characters.
        let mut text = vec![0u16; 32_768];
        let mut length = text.len() as u32;
        // SAFETY: the buffer has `length` elements and outlives the call.
        let status = unsafe { call(&mut length, text.as_mut_ptr()) };
        // The length counts the final null.
        (status == 0 && length > 1).then(|| String::from_utf16_lossy(&text[..length as usize - 1]))
    }
    let real = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
    let folder = real(PathBuf::from(read(GetCurrentPackagePath)?));
    let exe = real(std::env::current_exe().ok()?);
    if exe.starts_with(folder) { read(GetCurrentPackageFamilyName) } else { None }
}

#[cfg(not(windows))]
fn find_package_family() -> Option<String> {
    None
}

/// The folder that holds `omni-sql` (database, analysis, logs, MCP files):
/// the user's data folder (`%APPDATA%` on Windows), or the package's own in the
/// Microsoft Store version.
///
/// Windows gives a packaged app a merged view of `%APPDATA%`: it changes the
/// files that exist there and keeps new ones apart. An SQLite database shared
/// with an ordinary copy would have its `-wal` in one place and the rest in
/// the other, which can corrupt it. The two copies do not share data.
pub fn data_dir() -> Option<PathBuf> {
    match package_family() {
        Some(family) => Some(dirs::data_local_dir()?.join("Packages").join(family).join("LocalState")),
        None => dirs::data_dir(),
    }
}

#[cfg(all(test, windows))]
mod tests {
    /// Also when the tests run under a packaged app, whose identity they get.
    #[test]
    fn a_copy_outside_a_package_uses_the_users_data_folder() {
        assert_eq!(super::package_family(), None);
        assert_eq!(super::data_dir(), dirs::data_dir());
    }
}
