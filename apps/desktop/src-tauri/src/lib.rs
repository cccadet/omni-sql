#[cfg(windows)]
use std::os::windows::process::CommandExt;
mod data_engine;
mod update_channel;
#[cfg(windows)]
use std::os::windows::io::FromRawHandle;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::fs;
#[cfg(windows)]
use std::mem::{size_of, zeroed};
#[cfg(any(not(debug_assertions), test))]
use std::io::Read;
#[cfg(any(not(debug_assertions), test))]
use std::path::Path;
use std::path::PathBuf;
#[cfg(windows)]
use std::ptr::null_mut;
use std::process::{Child, Command, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};
use hmac::{Hmac, Mac};
#[cfg(any(not(debug_assertions), test))]
use sha2::Digest;
use sha2::Sha256;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use serde::Serialize;
#[cfg(windows)]
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, ERROR_INSUFFICIENT_BUFFER,
    ERROR_SUCCESS, GENERIC_ALL, HANDLE, INVALID_HANDLE_VALUE,
};
#[cfg(windows)]
use windows_sys::Win32::Security::{
    AddAccessAllowedAce, CreateWellKnownSid, GetLengthSid, GetTokenInformation,
    InitializeAcl, InitializeSecurityDescriptor, SetSecurityDescriptorDacl,
    SetSecurityDescriptorControl, ACL, ACL_REVISION, ACCESS_ALLOWED_ACE, DACL_SECURITY_INFORMATION,
    PROTECTED_DACL_SECURITY_INFORMATION, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
    SECURITY_DESCRIPTOR, TOKEN_QUERY, TOKEN_USER, TokenUser, WinLocalSystemSid,
};
#[cfg(windows)]
use windows_sys::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    CreateDirectoryW, CreateFileW, CREATE_NEW, FILE_ATTRIBUTE_NORMAL, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE,
};
#[cfg(windows)]
use windows_sys::Win32::System::SystemServices::SECURITY_DESCRIPTOR_REVISION;
#[cfg(windows)]
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, SetInformationJobObject,
    JobObjectExtendedLimitInformation, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
#[cfg(windows)]
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use tauri::menu::{Menu, MenuBuilder, MenuItemBuilder, PredefinedMenuItem, SubmenuBuilder};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_opener::OpenerExt;

struct BackendChild(Mutex<Option<Child>>);
struct SidecarChild(Mutex<Option<Child>>);
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ManagedProcess {
    id: &'static str,
    pid: Option<u32>,
    running: bool,
}
#[cfg(windows)]
struct ChildJob(Mutex<Option<windows_sys::Win32::Foundation::HANDLE>>);
#[cfg(windows)]
// The handle is only used by thread-safe Win32 APIs and closed once on drop.
unsafe impl Send for ChildJob {}
#[cfg(windows)]
unsafe impl Sync for ChildJob {}

#[cfg(windows)]
impl ChildJob {
    fn new() -> std::io::Result<Self> {
        let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if handle.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let job = Self(Mutex::new(Some(handle)));
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &limits as *const _ as *const _,
                std::mem::size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(job)
    }

    fn assign(&self, child: &mut Child) -> std::io::Result<()> {
        let guard = self.0.lock().unwrap();
        let handle = guard.ok_or_else(|| std::io::Error::other("sidecar job is closed"))?;
        let ok = unsafe { AssignProcessToJobObject(handle, child.as_raw_handle()) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            let _ = stop_child(child, "unmanaged sidecar");
            return Err(err);
        }
        Ok(())
    }

    fn close(&self) {
        if let Some(handle) = self.0.lock().unwrap().take() {
            unsafe { CloseHandle(handle) };
        }
    }
}

#[cfg(windows)]
impl Drop for ChildJob {
    fn drop(&mut self) {
        if let Some(handle) = self.0.get_mut().unwrap().take() {
            unsafe { CloseHandle(handle) };
        }
    }
}
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SidecarDiagnostics {
    status: &'static str,
    java_executable: Option<String>,
    java_version: Option<u32>,
    message: Option<String>,
}

struct SidecarStatusState(Mutex<SidecarDiagnostics>);
struct AuthToken {
    token: Mutex<Option<String>>,
    ready: Condvar,
}
struct McpDescriptorPath(Mutex<Option<PathBuf>>);

/// Stops a child owned by this app and reaps it before an updater can replace
/// its executable. `kill` only requests termination; waiting here makes the
/// lifetime of the child explicit and surfaces failures in the app log.
fn stop_child(child: &mut Child, name: &str) -> Result<(), String> {
    match child.try_wait() {
        Ok(Some(status)) => {
            log::info!("{name} had already exited with status {status}");
            return Ok(());
        }
        Ok(None) => {}
        Err(err) => {
            log::warn!("failed to check {name} before shutdown: {err}");
        }
    }

    if let Err(err) = child.kill() {
        if let Ok(Some(status)) = child.try_wait() {
            log::info!("{name} exited during shutdown with status {status}");
            return Ok(());
        }
        log::warn!("failed to terminate {name}: {err}");
        return Err(format!("failed to terminate {name}: {err}"));
    }
    match child.wait() {
        Ok(status) => {
            log::info!("{name} stopped with status {status}");
            Ok(())
        }
        Err(err) => {
            log::warn!("failed to reap {name} after termination: {err}");
            Err(format!("failed to reap {name}: {err}"))
        }
    }
}

/// This is intentionally callable from both window destruction and the global
/// application-exit event. Either event may be absent depending on how the
/// process is closed (notably during an installer-driven update).
fn stop_managed_sidecars<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let mut errors = Vec::new();
    let state: tauri::State<'_, BackendChild> = app.state();
    let backend_child = state.0.lock().unwrap().take();
    if let Some(mut child) = backend_child {
        if let Err(err) = stop_child(&mut child, "Node backend sidecar") {
            errors.push(err);
        }
    }

    let sidecar_state: tauri::State<'_, SidecarChild> = app.state();
    let sidecar_child = sidecar_state.0.lock().unwrap().take();
    if let Some(mut child) = sidecar_child {
        if let Err(err) = stop_child(&mut child, "JVM sidecar") {
            errors.push(err);
        }
    }
    #[cfg(windows)]
    app.state::<ChildJob>().close();
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

#[derive(Serialize)]
struct McpRuntimeDescriptor {
    endpoint: String,
    token: String,
    pid: u32,
    #[serde(rename = "startNonce")]
    start_nonce: String,
}

#[derive(Serialize)]
struct McpLauncherConfig {
    command: String,
    args: Vec<String>,
}

const BACKEND_PORT: u16 = 41920;
const SIDECAR_PORT: u16 = 41921;
const LOCALHOST: &str = "127.0.0.1";
const MCP_RUNTIME_DIR: &str = "runtime";
const MCP_DESCRIPTOR_FILE: &str = "mcp.json";
#[cfg(not(debug_assertions))]
const MCP_RESOURCE_ENTRY: &str = "resources/mcp-server/index.js";
#[cfg(debug_assertions)]
const MCP_DEV_ENTRY: &str = "packages/mcp-server/dist/index.js";
const SIDECAR_SERVICE: &str = "omni-sql-sidecar";
const SIDECAR_PROTOCOL: &str = "http-json";
const SIDECAR_STATUS_EVENT: &str = "sidecar-status";
const SIDECAR_STATUS_CHECKING: &str = "checking";
const SIDECAR_STATUS_READY: &str = "ready";
const SIDECAR_STATUS_UNAVAILABLE: &str = "unavailable";
const CHECK_FOR_UPDATES_MENU_ID: &str = "check-for-updates";
const CHECK_FOR_UPDATES_EVENT: &str = "check-for-updates";
const SHOW_PROCESSES_MENU_ID: &str = "show-background-processes";
const SHOW_PROCESSES_EVENT: &str = "show-background-processes";
const NATIVE_MENU_EVENT: &str = "native-menu-action";
const NEW_SQL_MENU_ID: &str = "new-sql";
const OPEN_SQL_MENU_ID: &str = "open-sql";
const SAVE_SQL_MENU_ID: &str = "save-sql";
const EXIT_MENU_ID: &str = "exit";
const TOGGLE_SIDEBAR_MENU_ID: &str = "toggle-sidebar";
const SHOW_HISTORY_MENU_ID: &str = "show-history";
const OPEN_SETTINGS_MENU_ID: &str = "open-settings";
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

fn native_menu(app: &AppHandle, language: &str) -> tauri::Result<Menu<tauri::Wry>> {
    let portuguese = language == "pt-BR";
    let label = |english: &'static str, portuguese_brazil: &'static str| {
        if portuguese {
            portuguese_brazil
        } else {
            english
        }
    };

    let new_sql = MenuItemBuilder::with_id(NEW_SQL_MENU_ID, label("New SQL tab", "Nova aba SQL"))
        .accelerator("Ctrl+N")
        .build(app)?;
    let open_sql = MenuItemBuilder::with_id(OPEN_SQL_MENU_ID, label("Open SQL…", "Abrir SQL…"))
        .accelerator("Ctrl+O")
        .build(app)?;
    let save_sql = MenuItemBuilder::with_id(SAVE_SQL_MENU_ID, label("Save SQL", "Salvar SQL"))
        .accelerator("Ctrl+S")
        .build(app)?;
    let exit = MenuItemBuilder::with_id(EXIT_MENU_ID, label("Exit", "Sair"))
        .accelerator("Alt+F4")
        .build(app)?;
    let file = SubmenuBuilder::new(app, label("File", "Arquivo"))
        .items(&[&new_sql, &open_sql, &save_sql])
        .separator()
        .item(&exit)
        .build()?;

    let cut = PredefinedMenuItem::cut(app, Some(label("Cut", "Recortar")))?;
    let copy = PredefinedMenuItem::copy(app, Some(label("Copy", "Copiar")))?;
    let paste = PredefinedMenuItem::paste(app, Some(label("Paste", "Colar")))?;
    let select_all =
        PredefinedMenuItem::select_all(app, Some(label("Select all", "Selecionar tudo")))?;
    let edit = SubmenuBuilder::new(app, label("Edit", "Editar"))
        .items(&[&cut, &copy, &paste])
        .separator()
        .item(&select_all)
        .build()?;

    let toggle_sidebar = MenuItemBuilder::with_id(
        TOGGLE_SIDEBAR_MENU_ID,
        label("Toggle sidebar", "Alternar painel lateral"),
    )
    .accelerator("Ctrl+B")
    .build(app)?;
    let show_history =
        MenuItemBuilder::with_id(SHOW_HISTORY_MENU_ID, label("History", "Histórico"))
            .build(app)?;
    let open_settings =
        MenuItemBuilder::with_id(OPEN_SETTINGS_MENU_ID, label("Settings…", "Configurações…"))
            .build(app)?;
    let view = SubmenuBuilder::new(app, label("View", "Exibir"))
        .items(&[&toggle_sidebar, &show_history])
        .separator()
        .item(&open_settings)
        .build()?;

    let check_for_updates = MenuItemBuilder::with_id(
        CHECK_FOR_UPDATES_MENU_ID,
        label("Check for updates…", "Verificar atualizações…"),
    )
    .build(app)?;
    let help = SubmenuBuilder::new(app, label("Help", "Ajuda"))
        .item(&MenuItemBuilder::with_id(SHOW_PROCESSES_MENU_ID, label("Background processes…", "Processos em segundo plano…")).build(app)?)
        .separator()
        .item(&check_for_updates)
        .build()?;

    MenuBuilder::new(app)
        .items(&[&file, &edit, &view, &help])
        .build()
}

/// Marker shipped beside the executable in the portable ZIP. Its presence
/// means the signed installer must not replace this copy in place.
const PORTABLE_MARKER: &str = ".portable";

fn has_portable_marker(executable_dir: &std::path::Path) -> bool {
    executable_dir.join(PORTABLE_MARKER).is_file()
}

#[tauri::command]
fn is_portable_install() -> bool {
    std::env::current_exe()
        .ok()
        .and_then(|executable| executable.parent().map(has_portable_marker))
        .unwrap_or(false)
}

/// Language chosen in the Windows installer, written next to the executable by
/// `installer-hooks.nsh`. Absent for portable copies, macOS and Linux.
#[tauri::command]
fn get_installer_language() -> Option<String> {
    let executable = std::env::current_exe().ok()?;
    let contents = std::fs::read_to_string(executable.parent()?.join("installer-language")).ok()?;
    let language = contents.trim();
    (!language.is_empty()).then(|| language.to_string())
}

#[tauri::command]
fn prepare_update_install(app: AppHandle) -> Result<(), String> {
    if is_portable_install() {
        return Err("portable copies are updated from the release page".to_string());
    }
    stop_managed_sidecars(&app)?;
    remove_mcp_runtime_descriptor(&app);
    Ok(())
}

fn managed_process(id: &'static str, slot: &Mutex<Option<Child>>) -> ManagedProcess {
    let mut guard = slot.lock().unwrap();
    let (pid, running) = match guard.as_mut() {
        Some(child) => (Some(child.id()), matches!(child.try_wait(), Ok(None))),
        None => (None, false),
    };
    ManagedProcess { id, pid, running }
}

#[tauri::command]
fn get_managed_processes(app: AppHandle) -> Vec<ManagedProcess> {
    vec![
        managed_process("backend", &app.state::<BackendChild>().0),
        managed_process("jvm", &app.state::<SidecarChild>().0),
    ]
}

#[tauri::command]
fn stop_managed_process(app: AppHandle, id: String) -> Result<(), String> {
    match id.as_str() {
        "backend" => {
            let state = app.state::<BackendChild>();
            let mut guard = state.0.lock().unwrap();
            if let Some(child) = guard.as_mut() {
                stop_child(child, "Node backend sidecar")?;
            }
            guard.take();
            drop(guard);
            remove_mcp_runtime_descriptor(&app);
            *app.state::<AuthToken>().token.lock().unwrap() = None;
            Ok(())
        }
        "jvm" => {
            let state = app.state::<SidecarChild>();
            let mut guard = state.0.lock().unwrap();
            if let Some(child) = guard.as_mut() {
                stop_child(child, "JVM sidecar")?;
            }
            guard.take();
            drop(guard);
            emit_sidecar_status(&app, SIDECAR_STATUS_UNAVAILABLE);
            Ok(())
        }
        _ => Err("unknown managed process".to_string()),
    }
}

#[tauri::command]
fn restart_managed_processes(app: AppHandle) -> Result<(), String> {
    stop_managed_sidecars(&app)?;
    remove_mcp_runtime_descriptor(&app);
    app.restart();
}

#[tauri::command]
fn set_native_menu_language(app: AppHandle, language: String) -> Result<(), String> {
    let menu = native_menu(&app, &language).map_err(|err| err.to_string())?;
    app.set_menu(menu)
        .map(|_| ())
        .map_err(|err| err.to_string())?;
    // `set_menu` re-attaches the bar; keep it hidden where the header replaces it.
    #[cfg(windows)]
    if let Some(window) = app.get_webview_window("main") {
        window.hide_menu().map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[cfg(windows)]
fn windows_error(context: &str) -> String {
    format!("{context}: Win32 error {}", unsafe { GetLastError() })
}

#[cfg(windows)]
fn windows_path(path: &std::path::Path) -> Result<Vec<u16>, String> {
    let value = path
        .to_str()
        .ok_or_else(|| format!("path is not valid UTF-16: {}", path.display()))?;
    if value.contains('\0') {
        return Err(format!("path contains NUL: {}", path.display()));
    }
    Ok(value.encode_utf16().chain(std::iter::once(0)).collect())
}

#[cfg(windows)]
fn current_user_sid() -> Result<Vec<u8>, String> {
    unsafe {
        let mut token: HANDLE = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return Err(windows_error("OpenProcessToken failed"));
        }

        let result = (|| {
            let mut size = 0_u32;
            let _ = GetTokenInformation(
                token,
                TokenUser,
                null_mut(),
                0,
                &mut size,
            );
            if size == 0 || GetLastError() != ERROR_INSUFFICIENT_BUFFER {
                return Err(windows_error("GetTokenInformation size query failed"));
            }

            let mut buffer = vec![0_u8; size as usize];
            if GetTokenInformation(
                token,
                TokenUser,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            ) == 0
            {
                return Err(windows_error("GetTokenInformation failed"));
            }

            let token_user = buffer.as_ptr() as *const TOKEN_USER;
            let sid = (*token_user).User.Sid;
            let sid_length = GetLengthSid(sid) as usize;
            if sid_length == 0 {
                return Err(windows_error("GetLengthSid failed"));
            }
            Ok(std::slice::from_raw_parts(sid as *const u8, sid_length).to_vec())
        })();

        CloseHandle(token);
        result
    }
}

#[cfg(windows)]
fn local_system_sid() -> Result<Vec<u8>, String> {
    unsafe {
        let mut size = 0_u32;
        let _ = CreateWellKnownSid(WinLocalSystemSid, null_mut(), null_mut(), &mut size);
        if size == 0 || GetLastError() != ERROR_INSUFFICIENT_BUFFER {
            return Err(windows_error("CreateWellKnownSid size query failed"));
        }

        let mut sid = vec![0_u8; size as usize];
        if CreateWellKnownSid(
            WinLocalSystemSid,
            null_mut(),
            sid.as_mut_ptr().cast(),
            &mut size,
        ) == 0
        {
            return Err(windows_error("CreateWellKnownSid failed"));
        }
        sid.truncate(size as usize);
        Ok(sid)
    }
}

#[cfg(windows)]
struct WindowsMcpSecurity {
    descriptor: SECURITY_DESCRIPTOR,
    acl: Vec<u32>,
    _current_user_sid: Vec<u8>,
    _local_system_sid: Vec<u8>,
}

#[cfg(windows)]
impl WindowsMcpSecurity {
    fn new() -> Result<Self, String> {
        let current_user_sid = current_user_sid()?;
        let local_system_sid = local_system_sid()?;
        let current_ace_size = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + current_user_sid.len();
        let system_ace_size = size_of::<ACCESS_ALLOWED_ACE>() - size_of::<u32>() + local_system_sid.len();
        let acl_size = size_of::<ACL>() + current_ace_size + system_ace_size;
        let mut acl = vec![0_u32; (acl_size + size_of::<u32>() - 1) / size_of::<u32>()];

        unsafe {
            if InitializeAcl(acl.as_mut_ptr().cast(), (acl.len() * size_of::<u32>()) as u32, ACL_REVISION) == 0 {
                return Err(windows_error("InitializeAcl failed"));
            }
            for sid in [&current_user_sid, &local_system_sid] {
                if AddAccessAllowedAce(
                    acl.as_mut_ptr().cast(),
                    ACL_REVISION,
                    GENERIC_ALL,
                    sid.as_ptr().cast_mut().cast(),
                ) == 0
                {
                    return Err(windows_error("AddAccessAllowedAce failed"));
                }
            }

            let mut descriptor: SECURITY_DESCRIPTOR = zeroed();
            if InitializeSecurityDescriptor(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                SECURITY_DESCRIPTOR_REVISION,
            ) == 0
            {
                return Err(windows_error("InitializeSecurityDescriptor failed"));
            }
            if SetSecurityDescriptorDacl(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                1,
                acl.as_mut_ptr().cast(),
                0,
            ) == 0
            {
                return Err(windows_error("SetSecurityDescriptorDacl failed"));
            }
            if SetSecurityDescriptorControl(
                (&mut descriptor as *mut SECURITY_DESCRIPTOR).cast(),
                SE_DACL_PROTECTED,
                SE_DACL_PROTECTED,
            ) == 0
            {
                return Err(windows_error("SetSecurityDescriptorControl failed"));
            }

            Ok(Self {
                descriptor,
                acl,
                _current_user_sid: current_user_sid,
                _local_system_sid: local_system_sid,
            })
        }
    }

    fn acl_ptr(&self) -> *mut ACL {
        self.acl.as_ptr().cast_mut().cast()
    }

    fn security_attributes(&mut self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: (&mut self.descriptor as *mut SECURITY_DESCRIPTOR).cast(),
            bInheritHandle: 0,
        }
    }
}

#[cfg(windows)]
fn secure_windows_runtime_dir(path: &std::path::Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| {
            format!("failed to create MCP runtime parent {}: {err}", parent.display())
        })?;
    }

    let mut security = WindowsMcpSecurity::new()?;
    let attributes = security.security_attributes();
    let mut wide_path = windows_path(path)?;
    unsafe {
        if CreateDirectoryW(wide_path.as_ptr(), &attributes) != 0 {
            return Ok(());
        }

        if GetLastError() != ERROR_ALREADY_EXISTS {
            return Err(windows_error("CreateDirectoryW failed"));
        }
    }

    if !path.is_dir() {
        return Err(format!("MCP runtime path is not a directory: {}", path.display()));
    }

    let status = unsafe {
        SetNamedSecurityInfoW(
            wide_path.as_mut_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            security.acl_ptr(),
            null_mut(),
        )
    };
    if status != ERROR_SUCCESS {
        return Err(format!("SetNamedSecurityInfoW failed: Win32 error {status}"));
    }
    Ok(())
}

#[cfg(windows)]
fn create_windows_mcp_file(path: &std::path::Path) -> Result<std::fs::File, String> {
    let mut security = WindowsMcpSecurity::new()?;
    let attributes = security.security_attributes();
    let wide_path = windows_path(path)?;
    let handle = unsafe {
        CreateFileW(
            wide_path.as_ptr(),
            FILE_GENERIC_READ | FILE_GENERIC_WRITE,
            0,
            &attributes,
            CREATE_NEW,
            FILE_ATTRIBUTE_NORMAL,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(windows_error("CreateFileW failed"));
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

fn release_allowed_origin() -> &'static str {
    if cfg!(target_os = "windows") {
        "http://tauri.localhost"
    } else {
        "tauri://localhost"
    }
}
const CHILD_ENV_OVERRIDES: &[&str] = &[
    "NODE_OPTIONS",
    "NODE_PATH",
    "NODE_EXTRA_CA_CERTS",
    "NODE_TLS_REJECT_UNAUTHORIZED",
    "JAVA_TOOL_OPTIONS",
    "_JAVA_OPTIONS",
    "JDK_JAVA_OPTIONS",
    "CLASSPATH",
    "LD_PRELOAD",
    "DYLD_INSERT_LIBRARIES",
    "OMNI_SQL_PORT",
    "OMNI_SQL_AUTH_TOKEN",
    "OMNI_SQL_HEALTH_TOKEN",
    "OMNI_SQL_MCP_AUTH_TOKEN",
    "OMNI_SQL_SIDECAR_AUTH_TOKEN",
    "OMNI_SQL_ALLOWED_ORIGIN",
    "OMNI_SQL_DEV_KEYRING",
    "OMNI_SQL_DEV_KEYRING_FILE",
    "OMNI_SQL_SIDECAR_URL",
    "OMNI_SIDE_CAR_PORT",
];

fn ensure_port_is_free(port: u16, name: &str) -> Result<(), std::io::Error> {
    std::net::TcpListener::bind((LOCALHOST, port)).map(|listener| drop(listener)).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!(
                "cannot start {name}: 127.0.0.1:{port} is already in use or unavailable; refusing to reuse an unknown process ({err})"
            ),
        )
    })
}

fn http_get(port: u16, path: &str, auth_token: Option<&str>) -> Result<(u16, String), String> {
    use std::io::{Read, Write};

    let mut stream = std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_millis(200),
    )
    .map_err(|err| err.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_millis(500)))
        .map_err(|err| err.to_string())?;
    stream
        .write_all(format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{}Connection: close\r\n\r\n",
            auth_token.map(|token| format!("Authorization: Bearer {token}\r\n")).unwrap_or_default(),
        ).as_bytes())
        .map_err(|err| err.to_string())?;

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .map_err(|err| err.to_string())?;
    let response = String::from_utf8_lossy(&response);
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .ok_or_else(|| "health response has no HTTP header/body separator".to_string())?;
    let status = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or_else(|| "health response has no HTTP status".to_string())?
        .parse::<u16>()
        .map_err(|err| format!("invalid health HTTP status: {err}"))?;
    Ok((status, body.to_string()))
}

fn generate_auth_token() -> Result<String, String> {
    // Hex keeps the value safe for both HTTP headers and child-process
    // environments without relying on an encoding crate.
    let mut bytes = [0_u8; 32];
    getrandom::fill(&mut bytes).map_err(|err| format!("failed to generate auth token: {err}"))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn health_proof(challenge: &str, health_token: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(health_token.as_bytes())
        .expect("HMAC accepts keys of any length");
    mac.update(challenge.as_bytes());
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

fn mcp_runtime_dir<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Option<PathBuf>, String> {
    #[cfg(windows)]
    {
        let dir = match app.path().app_data_dir().map(|path| path.join(MCP_RUNTIME_DIR)) {
            Ok(dir) => dir,
            Err(err) => {
                log::warn!("MCP launcher disabled: failed to resolve runtime directory: {err}");
                return Ok(None);
            }
        };
        if let Err(err) = restrict_runtime_dir(&dir) {
            log::warn!("MCP launcher disabled: failed to secure runtime directory: {err}");
            return Ok(None);
        }
        let descriptor_path = dir.join(MCP_DESCRIPTOR_FILE);
        match fs::remove_file(&descriptor_path) {
            Ok(()) => log::info!("stale MCP runtime descriptor removed"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                log::warn!(
                    "MCP launcher disabled: could not clear stale runtime descriptor {}: {err}",
                    descriptor_path.display()
                );
                return Ok(None);
            }
        }
        return Ok(Some(dir));
    }

    #[cfg(not(windows))]
    {
        let dir = app
            .path()
            .app_data_dir()
            .map_err(|err| format!("failed to resolve app data dir: {err}"))?
            .join(MCP_RUNTIME_DIR);
        fs::create_dir_all(&dir).map_err(|err| {
            format!(
                "failed to create MCP runtime dir {}: {err}",
                dir.display()
            )
        })?;
        restrict_runtime_dir(&dir)?;
        let descriptor_path = dir.join(MCP_DESCRIPTOR_FILE);
        match fs::remove_file(&descriptor_path) {
            Ok(()) => log::info!("stale MCP runtime descriptor removed"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(format!(
                    "failed to clear stale MCP runtime descriptor {}: {err}",
                    descriptor_path.display()
                ));
            }
        }
        Ok(Some(dir))
    }
}

fn restrict_runtime_dir(dir: &std::path::Path) -> Result<(), String> {
    #[cfg(unix)]
    {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|err| format!("failed to restrict MCP runtime dir {}: {err}", dir.display()))?;
        return Ok(());
    }
    #[cfg(windows)]
    {
        return secure_windows_runtime_dir(dir);
    }
    #[cfg(all(not(unix), not(windows)))]
    {
        let _ = dir;
        Ok(())
    }
}

fn write_mcp_runtime_descriptor(
    runtime_dir: &std::path::Path,
    token: &str,
    pid: u32,
    start_nonce: &str,
) -> Result<PathBuf, String> {
    restrict_runtime_dir(runtime_dir)?;

    let descriptor_path = runtime_dir.join(MCP_DESCRIPTOR_FILE);
    let temporary_path = runtime_dir.join(format!(
        ".{MCP_DESCRIPTOR_FILE}.{pid}.{start_nonce}.tmp"
    ));
    let descriptor = McpRuntimeDescriptor {
        endpoint: format!("http://{LOCALHOST}:{BACKEND_PORT}/mcp"),
        token: token.to_string(),
        pid,
        start_nonce: start_nonce.to_string(),
    };
    let contents = serde_json::to_vec(&descriptor)
        .map_err(|err| format!("failed to serialize MCP runtime descriptor: {err}"))?;

    let result = (|| {
        #[cfg(windows)]
        let mut file = create_windows_mcp_file(&temporary_path).map_err(|err| {
            format!(
                "failed to create temporary MCP runtime descriptor {}: {err}",
                temporary_path.display()
            )
        })?;
        #[cfg(not(windows))]
        let mut file = {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            options.open(&temporary_path).map_err(|err| {
                format!(
                    "failed to create temporary MCP runtime descriptor {}: {err}",
                    temporary_path.display()
                )
            })?
        };
        use std::io::Write;
        file.write_all(&contents).map_err(|err| {
            format!(
                "failed to write temporary MCP runtime descriptor {}: {err}",
                temporary_path.display()
            )
        })?;
        file.sync_all().map_err(|err| {
            format!(
                "failed to flush temporary MCP runtime descriptor {}: {err}",
                temporary_path.display()
            )
        })?;
        drop(file);

        #[cfg(unix)]
        std::fs::set_permissions(&temporary_path, std::fs::Permissions::from_mode(0o600))
            .map_err(|err| {
                format!(
                    "failed to restrict temporary MCP runtime descriptor {}: {err}",
                    temporary_path.display()
                )
            })?;

        #[cfg(windows)]
        if descriptor_path.exists() {
            std::fs::remove_file(&descriptor_path).map_err(|err| {
                format!(
                    "failed to replace MCP runtime descriptor {}: {err}",
                    descriptor_path.display()
                )
            })?;
        }
        std::fs::rename(&temporary_path, &descriptor_path).map_err(|err| {
            format!(
                "failed to publish MCP runtime descriptor {}: {err}",
                descriptor_path.display()
            )
        })?;
        Ok(descriptor_path.clone())
    })();

    if result.is_err() {
        let _ = std::fs::remove_file(&temporary_path);
    }
    result
}

fn remove_mcp_runtime_descriptor<R: tauri::Runtime>(app: &AppHandle<R>) {
    let state: tauri::State<'_, McpDescriptorPath> = app.state();
    let path = state.0.lock().unwrap().take();
    if let Some(path) = path {
        match std::fs::remove_file(&path) {
            Ok(()) => log::info!("MCP runtime descriptor removed"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => log::warn!("failed to remove MCP runtime descriptor {}: {err}", path.display()),
        }
    }
}

fn clear_inherited_child_overrides(command: &mut Command) {
    // Do not let the desktop environment control code loading, TLS, or the
    // JVM command line of the processes it owns.
    for variable in CHILD_ENV_OVERRIDES {
        command.env_remove(variable);
    }
}

/// Resolve a `Stdio` for a sidecar child so its stdout/stderr reach a file
/// the user can attach to a bug report. In debug builds we still inherit so
/// the dev terminal keeps showing backend/sidecar output. In release builds
/// (the Windows installer scenario) we redirect into the per-app log
/// directory so "failed to fetch" from the frontend stops being silent.
fn sidecar_log_stdio<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    file_name: &str,
) -> Stdio {
    #[cfg(debug_assertions)]
    {
        let _ = (app, file_name);
        return Stdio::inherit();
    }
    #[cfg(not(debug_assertions))]
    {
        let dir = match app.path().app_log_dir() {
            Ok(dir) => dir,
            Err(err) => {
                log::warn!("failed to resolve app log dir for sidecar logs: {err}");
                return Stdio::inherit();
            }
        };
        if let Err(err) = std::fs::create_dir_all(&dir) {
            log::warn!(
                "failed to create sidecar log dir {}: {err}",
                dir.display()
            );
            return Stdio::inherit();
        }
        let path = dir.join(file_name);
        match std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
        {
            Ok(file) => {
                log::info!("sidecar stdio redirected to {}", path.display());
                Stdio::from(file)
            }
            Err(err) => {
                log::warn!("failed to open sidecar log {}: {err}", path.display());
                Stdio::inherit()
            }
        }
    }
}

fn json_string_field(body: &str, field: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()?
        .get(field)?
        .as_str()
        .map(ToOwned::to_owned)
}

fn backend_health_is_expected(status: u16, body: &str, expected_proof: &str) -> bool {
    status == 200
        && json_string_field(body, "status").as_deref() == Some("ok")
        && json_string_field(body, "proof").as_deref() == Some(expected_proof)
}

fn backend_health_probe_error(status: u16, body: &str) -> String {
    format!(
        "unexpected /health response: HTTP {status}, status field {:?}",
        json_string_field(body, "status")
    )
}

fn sidecar_health_is_expected(body: &str) -> bool {
    json_string_field(body, "status").as_deref() == Some("ok")
        && json_string_field(body, "service").as_deref() == Some(SIDECAR_SERVICE)
        && json_string_field(body, "protocol").as_deref() == Some(SIDECAR_PROTOCOL)
}

fn sidecar_health_probe_error(status: u16, body: &str) -> String {
    format!(
        "unexpected /health response: HTTP {status}, status field {:?}, service field {:?}, protocol field {:?}",
        json_string_field(body, "status"),
        json_string_field(body, "service"),
        json_string_field(body, "protocol"),
    )
}

fn emit_sidecar_status<R: tauri::Runtime>(app: &tauri::AppHandle<R>, status: &'static str) {
    let state: tauri::State<'_, SidecarStatusState> = app.state();
    state.0.lock().unwrap().status = status;

    if let Err(err) = app.emit(SIDECAR_STATUS_EVENT, status) {
        log::warn!("failed to emit {SIDECAR_STATUS_EVENT} ({status}): {err}");
    }
}

#[tauri::command]
fn get_sidecar_status(state: tauri::State<'_, SidecarStatusState>) -> String {
    state.0.lock().unwrap().status.to_string()
}

#[tauri::command]
fn get_sidecar_diagnostics(state: tauri::State<'_, SidecarStatusState>) -> SidecarDiagnostics {
    state.0.lock().unwrap().clone()
}

#[tauri::command]
fn get_auth_token(state: tauri::State<'_, AuthToken>) -> Result<String, String> {
    wait_for_auth_token(&state)
}

fn wait_for_auth_token(state: &AuthToken) -> Result<String, String> {
    let token = state.token.lock().unwrap();
    let (token, _) = state
        .ready
        .wait_timeout_while(token, Duration::from_secs(30), |token| token.is_none())
        .map_err(|_| "backend readiness lock poisoned".to_string())?;
    token
        .clone()
        .ok_or_else(|| "backend did not become ready before timeout".to_string())
}

#[tauri::command]
fn get_mcp_launcher_config<R: tauri::Runtime>(
    app: AppHandle<R>,
    state: tauri::State<'_, McpDescriptorPath>,
) -> Result<McpLauncherConfig, String> {
    let descriptor_path = state
        .0
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "MCP runtime is not available".to_string())?;
    if !descriptor_path.is_file() {
        remove_mcp_runtime_descriptor(&app);
        return Err("MCP runtime descriptor is not available".to_string());
    }
    let backend_exited = {
        let backend_state: tauri::State<'_, BackendChild> = app.state();
        let mut guard = backend_state.0.lock().unwrap();
        match guard.as_mut() {
            Some(child) => match child.try_wait() {
                Ok(Some(status)) => {
                    log::warn!("backend sidecar exited before MCP launcher request with status {status}");
                    true
                }
                Ok(None) => false,
                Err(err) => {
                    log::warn!("failed to check backend sidecar status: {err}");
                    true
                }
            },
            None => true,
        }
    };
    if backend_exited {
        remove_mcp_runtime_descriptor(&app);
        return Err("MCP runtime is not available".to_string());
    }
    let (node_executable, _, _) = backend_process_paths(&app)?;
    #[cfg(not(debug_assertions))]
    if !node_executable.is_file() {
        return Err(format!(
            "bundled Node executable is missing: {}",
            node_executable.display()
        ));
    }
    #[cfg(debug_assertions)]
    let server_entry_path = mcp_server_entry_path(&app)?;
    // The MCP client owns this process, so the app's child job cannot stop it
    // before an installer replaces bundled resources. Run immutable copies
    // outside the installation directory, behind a stable loader path.
    #[cfg(not(debug_assertions))]
    let server_entry_path = refresh_mcp_launcher(&app)?;
    Ok(McpLauncherConfig {
        command: strip_verbatim_prefix(node_executable).display().to_string(),
        args: vec![
            strip_verbatim_prefix(server_entry_path).display().to_string(),
            strip_verbatim_prefix(descriptor_path).display().to_string(),
        ],
    })
}

#[cfg(any(not(debug_assertions), test))]
fn file_sha256(path: &Path) -> Result<String, String> {
    let mut file = fs::File::open(path)
        .map_err(|err| format!("failed to open MCP launcher resource {}: {err}", path.display()))?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)
            .map_err(|err| format!("failed to read MCP launcher resource {}: {err}", path.display()))?;
        if read == 0 { break; }
        digest.update(&buffer[..read]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(any(not(debug_assertions), test))]
fn stage_mcp_launcher_file(
    source: &Path,
    cache_dir: &Path,
    stem: &str,
    extension: &str,
) -> Result<PathBuf, String> {
    let hash = file_sha256(source)?;
    fs::create_dir_all(cache_dir)
        .map_err(|err| format!("failed to create MCP launcher cache {}: {err}", cache_dir.display()))?;
    let target = cache_dir.join(format!("{stem}-{hash}.{extension}"));
    if target.is_file() {
        if file_sha256(&target)? == hash { return Ok(target); }
        // A server copy replaced by the legacy redirect is restaged when its
        // build becomes current again (for example after a downgrade).
        let is_redirect = fs::read(&target).ok().as_deref() == Some(MCP_LEGACY_SERVER_REDIRECT.as_bytes());
        if !is_redirect {
            return Err(format!("MCP launcher cache file has changed: {}", target.display()));
        }
    }
    let temporary = cache_dir.join(format!(".{stem}-{}.tmp", generate_auth_token()?));
    let staged = (|| {
        fs::copy(source, &temporary)
            .map_err(|err| format!("failed to stage MCP launcher resource {}: {err}", source.display()))?;
        if file_sha256(&temporary)? != hash {
            return Err(format!("MCP launcher resource changed while staging: {}", source.display()));
        }
        match fs::rename(&temporary, &target) {
            Ok(()) => Ok(target.clone()),
            Err(_) if target.is_file() && file_sha256(&target)? == hash => Ok(target.clone()),
            Err(err) => Err(format!("failed to finish MCP launcher cache {}: {err}", target.display())),
        }
    })();
    let _ = fs::remove_file(&temporary);
    staged
}

#[cfg(any(not(debug_assertions), test))]
const MCP_LAUNCHER_LOADER: &str = include_str!("mcp_launcher.mjs");
#[cfg(any(not(debug_assertions), test))]
const MCP_LAUNCHER_LOADER_NAME: &str = "server.mjs";
#[cfg(any(not(debug_assertions), test))]
const MCP_LAUNCHER_POINTER_NAME: &str = "server-current";
/// Replaces superseded server copies: client configurations copied before the
/// stable loader existed name a `server-<hash>.mjs` file directly, and keep
/// working by starting the current server through the loader.
#[cfg(any(not(debug_assertions), test))]
const MCP_LEGACY_SERVER_REDIRECT: &str =
    "// Superseded omni-sql MCP server: start the current one through the stable loader.\nimport \"./server.mjs\";\n";

#[cfg(any(not(debug_assertions), test))]
fn write_mcp_launcher_file_if_changed(cache_dir: &Path, name: &str, contents: &[u8]) -> Result<(), String> {
    let target = cache_dir.join(name);
    if fs::read(&target).ok().as_deref() == Some(contents) {
        return Ok(());
    }
    let temporary = cache_dir.join(format!(".{name}-{}.tmp", generate_auth_token()?));
    let written = fs::write(&temporary, contents)
        .map_err(|err| format!("failed to write MCP launcher file {}: {err}", temporary.display()))
        .and_then(|()| {
            fs::rename(&temporary, &target)
                .map_err(|err| format!("failed to update MCP launcher file {}: {err}", target.display()))
        });
    let _ = fs::remove_file(&temporary);
    written
}

#[cfg(any(not(debug_assertions), test))]
fn is_staged_mcp_server_name(name: &str) -> bool {
    name.strip_prefix("server-")
        .and_then(|rest| rest.strip_suffix(".mjs"))
        .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f')))
}

/// Stages the server build, points the stable loader at it and turns older
/// server copies into redirects to the loader, so configurations that name
/// them start the current server instead of failing. Running clients already
/// loaded their module into memory. Node copies are kept because client
/// configurations reference them by path.
#[cfg(any(not(debug_assertions), test))]
fn stage_mcp_server_launcher(server_entry: &Path, cache_dir: &Path) -> Result<PathBuf, String> {
    let server = stage_mcp_launcher_file(server_entry, cache_dir, "server", "mjs")?;
    let server_name = server
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| format!("invalid MCP launcher cache path: {}", server.display()))?
        .to_string();
    write_mcp_launcher_file_if_changed(cache_dir, MCP_LAUNCHER_LOADER_NAME, MCP_LAUNCHER_LOADER.as_bytes())?;
    write_mcp_launcher_file_if_changed(cache_dir, MCP_LAUNCHER_POINTER_NAME, server_name.as_bytes())?;
    if let Ok(entries) = fs::read_dir(cache_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if name != server_name && is_staged_mcp_server_name(name) {
                if let Err(err) = write_mcp_launcher_file_if_changed(cache_dir, name, MCP_LEGACY_SERVER_REDIRECT.as_bytes()) {
                    log::warn!("failed to redirect superseded MCP server {name}: {err}");
                }
            }
        }
    }
    Ok(cache_dir.join(MCP_LAUNCHER_LOADER_NAME))
}

#[cfg(not(debug_assertions))]
fn refresh_mcp_launcher<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let cache_dir = app.path()
        .app_data_dir()
        .map_err(|err| format!("failed to resolve MCP launcher cache: {err}"))?
        .join("mcp-launcher-cache");
    stage_mcp_server_launcher(&mcp_server_entry_path(app)?, &cache_dir)
}

#[cfg(debug_assertions)]
fn mcp_server_entry_path<R: tauri::Runtime>(_app: &AppHandle<R>) -> Result<PathBuf, String> {
    let path = workspace_root().join(MCP_DEV_ENTRY);
    if !path.is_file() {
        return Err(format!(
            "MCP server build is missing: {}; run pnpm --filter @omni-sql/mcp-server build",
            path.display()
        ));
    }
    Ok(path)
}

#[cfg(not(debug_assertions))]
fn mcp_server_entry_path<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<PathBuf, String> {
    let path = strip_verbatim_prefix(
        app.path()
            .resolve(MCP_RESOURCE_ENTRY, tauri::path::BaseDirectory::Resource)
            .map_err(|err| format!("failed to resolve bundled MCP server: {err}"))?,
    );
    if !path.is_file() {
        return Err(format!("bundled MCP server is missing: {}", path.display()));
    }
    Ok(path)
}

/// SQL files the user picked in a native dialog this session. Only these can
/// be written again without a dialog, so the webview cannot turn the file
/// commands into arbitrary filesystem writes.
#[derive(Default)]
struct GrantedSqlPaths(Mutex<std::collections::HashSet<PathBuf>>);

#[derive(Serialize)]
struct OpenedSqlFile {
    path: String,
    contents: String,
}

fn sql_file_dialog<R: tauri::Runtime>(app: &tauri::AppHandle<R>, hint: Option<&str>) -> tauri_plugin_dialog::FileDialogBuilder<R> {
    let mut dialog = app.dialog().file().add_filter("SQL files", &["sql"]);
    if let Some(hint) = hint.map(PathBuf::from) {
        if let Some(parent) = hint.parent().filter(|path| !path.as_os_str().is_empty() && path.exists()) {
            dialog = dialog.set_directory(parent);
        }
        if let Some(name) = hint.file_name().and_then(|name| name.to_str()) {
            dialog = dialog.set_file_name(name);
        }
    }
    dialog
}

fn grant_sql_path(granted: &GrantedSqlPaths, path: &std::path::Path) -> Result<(), String> {
    granted.0.lock().map_err(|_| "file grant lock is poisoned".to_string())?.insert(path.to_path_buf());
    Ok(())
}

/// Picks and reads a SQL file in one native dialog; `None` when cancelled.
#[tauri::command]
fn open_sql_file<R: tauri::Runtime>(app: tauri::AppHandle<R>, granted: tauri::State<'_, GrantedSqlPaths>) -> Result<Option<OpenedSqlFile>, String> {
    let Some(selected) = sql_file_dialog(&app, None).blocking_pick_file() else { return Ok(None) };
    let path: PathBuf = selected.try_into().map_err(|err| format!("selected file is unavailable: {err}"))?;
    let contents = fs::read_to_string(&path).map_err(|e| e.to_string())?;
    grant_sql_path(&granted, &path)?;
    Ok(Some(OpenedSqlFile { path: path.to_string_lossy().into_owned(), contents }))
}

/// Saves SQL to `path` when the user already picked it this session, otherwise
/// asks once with `path` as the suggestion. Returns the path written, `None` when cancelled.
#[tauri::command]
fn save_sql_file<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    granted: tauri::State<'_, GrantedSqlPaths>,
    path: String,
    contents: String,
    save_as: bool,
) -> Result<Option<String>, String> {
    let hinted = PathBuf::from(&path);
    let known = !save_as && granted.0.lock().map_err(|_| "file grant lock is poisoned".to_string())?.contains(&hinted);
    let target = if known {
        hinted
    } else {
        let Some(selected) = sql_file_dialog(&app, Some(&path)).blocking_save_file() else { return Ok(None) };
        selected.try_into().map_err(|err| format!("selected file is unavailable: {err}"))?
    };
    fs::write(&target, contents).map_err(|e| e.to_string())?;
    grant_sql_path(&granted, &target)?;
    Ok(Some(target.to_string_lossy().into_owned()))
}

/// Writes `contents` to a path chosen in the native save dialog; `None` when cancelled.
fn save_with_dialog<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    filter: &str,
    extension: &str,
    file_name: &str,
    contents: String,
) -> Result<Option<String>, String> {
    let Some(selected) = app
        .dialog()
        .file()
        .add_filter(filter, &[extension])
        .set_file_name(file_name)
        .blocking_save_file()
    else {
        return Ok(None);
    };
    let path: PathBuf = selected
        .try_into()
        .map_err(|err| format!("selected file is unavailable: {err}"))?;
    std::fs::write(&path, contents).map_err(|e| e.to_string())?;
    Ok(Some(path.to_string_lossy().into_owned()))
}

#[tauri::command]
fn write_csv_file<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    contents: String,
) -> Result<Option<String>, String> {
    save_with_dialog(&app, "CSV files", "csv", "resultados.csv", contents)
}

#[tauri::command]
fn write_connections_file<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    contents: String,
) -> Result<Option<String>, String> {
    save_with_dialog(
        &app,
        "omni-sql connections",
        "json",
        "omni-sql-connections.json",
        contents,
    )
}

fn validated_csv_path(path: String) -> Result<PathBuf, String> {
    let path = PathBuf::from(path);
    if !path.is_file() || !path.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("csv")) {
        return Err("CSV file is unavailable".to_string());
    }
    Ok(path)
}

#[tauri::command]
fn open_csv_file<R: tauri::Runtime>(app: tauri::AppHandle<R>, path: String) -> Result<(), String> {
    let path = validated_csv_path(path)?;
    app.opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(|error| error.to_string())
}

#[tauri::command]
fn reveal_csv_file<R: tauri::Runtime>(app: tauri::AppHandle<R>, path: String) -> Result<(), String> {
    let path = validated_csv_path(path)?;
    app.opener()
        .reveal_item_in_dir(path)
        .map_err(|error| error.to_string())
}

#[cfg(debug_assertions)]
fn workspace_root() -> PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap_or_else(|| std::path::Path::new("."))
        .to_path_buf()
}

/// On Windows, `tauri::path::PathResolver::resolve` can return paths with the
/// `\\?\` extended-length prefix (Win32 `\\?\` verbatim path). `CreateProcessW`
/// accepts it, but Node's argv handling (`realpathSync` during `runMain`)
/// and the JVM's classloader treat `\\?\C:` as a malformed root, producing
/// `EISDIR: lstat 'C:'` and `ClassNotFoundException` respectively. Strip the
/// prefix before handing the path to a child process.
#[allow(dead_code)] // only the Windows cfg branch is called by release path resolvers; debug Linux builds don't reach it
fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let s = path.to_string_lossy();
        return match s.strip_prefix(r"\\?\") {
            Some(stripped) => PathBuf::from(stripped),
            None => path,
        };
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
    }
    #[allow(unreachable_code)]
    path
}

#[cfg(debug_assertions)]
fn resolve_dev_node_executable() -> Result<PathBuf, String> {
    let executable = if cfg!(target_os = "windows") {
        "node.exe"
    } else {
        "node"
    };
    let path = std::env::var_os("PATH")
        .ok_or_else(|| "PATH is unavailable; cannot resolve the dev Node executable".to_string())?;

    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(executable);
        if candidate.is_file() {
            return std::fs::canonicalize(&candidate).map_err(|err| {
                format!("failed to canonicalize dev Node executable {}: {err}", candidate.display())
            });
        }
    }

    Err(format!(
        "dev Node executable '{executable}' was not found on PATH"
    ))
}

#[cfg(debug_assertions)]
fn backend_process_paths<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let root = workspace_root();
    Ok((
        resolve_dev_node_executable()?,
        root.join("packages/backend/src/index.ts"),
        root,
    ))
}

#[cfg(not(debug_assertions))]
fn backend_process_paths<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(PathBuf, PathBuf, PathBuf), String> {
    let node = if cfg!(target_os = "windows") {
        "resources/runtime/node/node.exe"
    } else {
        "resources/runtime/node/node"
    };
    let bundled_node = strip_verbatim_prefix(
        app.path()
            .resolve(node, tauri::path::BaseDirectory::Resource)
            .map_err(|err| format!("failed to resolve bundled Node runtime: {err}"))?,
    );
    let cache_dir = app.path()
        .app_data_dir()
        .map_err(|err| format!("failed to resolve Node runtime cache: {err}"))?
        .join("mcp-launcher-cache");
    let node_executable = stage_mcp_launcher_file(
        &bundled_node,
        &cache_dir,
        "node",
        if cfg!(windows) { "exe" } else { "bin" },
    )?;
    Ok((
        strip_verbatim_prefix(node_executable),
        strip_verbatim_prefix(
            app.path()
                .resolve(
                    "resources/backend/index.mjs",
                    tauri::path::BaseDirectory::Resource,
                )
                .map_err(|err| format!("failed to resolve bundled backend: {err}"))?,
        ),
        strip_verbatim_prefix(
            app.path()
                .resolve("resources/backend", tauri::path::BaseDirectory::Resource)
                .map_err(|err| format!("failed to resolve bundled backend directory: {err}"))?,
        ),
    ))
}

#[cfg(debug_assertions)]
fn sidecar_process_paths<R: tauri::Runtime>(
    _app: &tauri::AppHandle<R>,
) -> Result<(PathBuf, PathBuf), String> {
    let dir = workspace_root().join("services/jvm-sidecar");
    Ok((dir.join("build/libs/omni-sql-sidecar.jar"), dir))
}

#[cfg(not(debug_assertions))]
fn sidecar_process_paths<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
) -> Result<(PathBuf, PathBuf), String> {
    Ok((
        strip_verbatim_prefix(
            app.path()
                .resolve(
                    "resources/sidecar/omni-sql-sidecar.jar",
                    tauri::path::BaseDirectory::Resource,
                )
                .map_err(|err| format!("failed to resolve bundled JVM sidecar: {err}"))?,
        ),
        strip_verbatim_prefix(
            app.path()
                .resolve("resources/sidecar", tauri::path::BaseDirectory::Resource)
                .map_err(|err| format!("failed to resolve bundled sidecar directory: {err}"))?,
        ),
    ))
}

#[cfg(all(not(debug_assertions), target_os = "windows"))]
fn bundled_java_executable<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    Ok(strip_verbatim_prefix(
        app.path()
            .resolve(
                "resources/runtime/jre/bin/java.exe",
                tauri::path::BaseDirectory::Resource,
            )
            .map_err(|err| format!("failed to resolve bundled Java runtime: {err}"))?,
    ))
}

#[cfg(all(not(debug_assertions), target_os = "macos"))]
fn bundled_java_executable<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    app.path()
        .resolve(
            "resources/runtime/jre/bin/java",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|err| format!("failed to resolve bundled Java runtime: {err}"))
}

#[cfg(all(
    not(debug_assertions),
    not(any(target_os = "windows", target_os = "macos"))
))]
fn bundled_java_executable<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<PathBuf, String> {
    app.path()
        .resolve(
            "resources/runtime/jre/bin/java",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|err| format!("failed to resolve bundled Java runtime: {err}"))
}

fn parse_java_major_version(output: &str) -> Option<u32> {
    let marker = output.find("version \"")? + "version \"".len();
    let version = output.get(marker..)?.split('"').next()?;
    let first = version.split('.').next()?.parse::<u32>().ok()?;
    if first == 1 {
        version.split('.').nth(1)?.parse().ok()
    } else {
        Some(first)
    }
}

fn inspect_java(executable: &PathBuf) -> Result<u32, String> {
    let output = Command::new(executable)
        .arg("-version")
        .output()
        .map_err(|err| format!("não foi possível executar {}: {err}", executable.display()))?;
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    parse_java_major_version(&text).ok_or_else(|| {
        format!("não foi possível identificar a versão de {}", executable.display())
    })
}

#[cfg(debug_assertions)]
fn java_candidates<R: tauri::Runtime>(_app: &tauri::AppHandle<R>) -> Vec<PathBuf> {
    let executable = if cfg!(windows) { "java.exe" } else { "java" };
    let mut candidates = Vec::new();
    for variable in ["OMNI_SQL_JAVA_HOME", "JAVA_HOME"] {
        if let Some(home) = std::env::var_os(variable) {
            candidates.push(PathBuf::from(home).join("bin").join(executable));
        }
    }
    #[cfg(windows)]
    for root in [
        r"C:\Program Files\Eclipse Adoptium",
        r"C:\Program Files\Microsoft",
        r"C:\Program Files\Java",
        r"C:\Program Files\Amazon Corretto",
    ] {
        if let Ok(entries) = fs::read_dir(root) {
            for entry in entries.flatten() {
                candidates.push(entry.path().join("bin").join(executable));
            }
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for directory in std::env::split_paths(&path) {
            let candidate = directory.join(executable);
            if candidate.is_file() {
                candidates.push(std::fs::canonicalize(&candidate).unwrap_or(candidate));
            }
        }
    }
    candidates
}

#[cfg(not(debug_assertions))]
fn java_candidates<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Vec<PathBuf> {
    bundled_java_executable(app).into_iter().collect()
}

fn compatible_java<R: tauri::Runtime>(app: &tauri::AppHandle<R>) -> Result<(PathBuf, u32), String> {
    let mut found = Vec::new();
    for candidate in java_candidates(app) {
        match inspect_java(&candidate) {
            Ok(version) if version >= 21 => return Ok((candidate, version)),
            Ok(version) => found.push(format!("Java {version} em {}", candidate.display())),
            Err(error) => log::debug!("Java candidate rejected: {error}"),
        }
    }
    if found.is_empty() {
        Err("Java 21 necessário; nenhum Java compatível foi encontrado".to_string())
    } else {
        Err(format!("Java 21 necessário; {} encontrado", found.join(", ")))
    }
}

#[tauri::command]
fn analysis_import_result(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::ImportResultRequest,
) -> Result<data_engine::DatasetRef, String> {
    engine.import_result(request)
}

#[tauri::command]
fn analysis_import_source(
    engine: tauri::State<'_, data_engine::DataEngine>,
    auth_token: tauri::State<'_, AuthToken>,
    request: data_engine::SourceImportRequest,
) -> Result<data_engine::DatasetRef, String> {
    let token = wait_for_auth_token(&auth_token)?;
    engine.import_source(request, &token, BACKEND_PORT)
}

#[tauri::command]
fn analysis_query(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::QueryRequest,
) -> Result<data_engine::AnalysisQueryResult, String> {
    engine.query(request)
}

#[tauri::command]
fn analysis_query_start(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::QueryStartRequest,
) -> Result<data_engine::ResultHandleRef, String> {
    engine.start_query(request)
}

#[tauri::command]
fn analysis_query_page(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::QueryPageRequest,
) -> Result<data_engine::AnalysisQueryResult, String> {
    engine.query_page(request)
}

#[tauri::command]
fn analysis_query_drop(
    engine: tauri::State<'_, data_engine::DataEngine>,
    workspace_id: String,
    handle_id: String,
) -> Result<bool, String> {
    engine.drop_result_handle(&workspace_id, &handle_id)
}

#[tauri::command]
fn analysis_list_datasets(
    engine: tauri::State<'_, data_engine::DataEngine>,
    workspace_id: String,
) -> Result<Vec<data_engine::DatasetRef>, String> {
    engine.list_datasets(&workspace_id)
}

#[tauri::command]
fn analysis_drop_dataset(
    engine: tauri::State<'_, data_engine::DataEngine>,
    workspace_id: String,
    dataset_id: String,
) -> Result<bool, String> {
    engine.drop_dataset(&workspace_id, &dataset_id)
}

#[tauri::command]
fn analysis_rename_dataset(
    engine: tauri::State<'_, data_engine::DataEngine>, workspace_id: String,
    dataset_id: String, name: String,
) -> Result<data_engine::DatasetRef, String> {
    engine.rename_dataset(&workspace_id, &dataset_id, &name)
}

#[tauri::command]
fn analysis_clear(
    engine: tauri::State<'_, data_engine::DataEngine>,
    workspace_id: String,
) -> Result<usize, String> {
    engine.clear(&workspace_id)
}

#[tauri::command]
fn analysis_cancel(
    engine: tauri::State<'_, data_engine::DataEngine>,
    operation_id: String,
) -> Result<bool, String> {
    engine.cancel(&operation_id)
}

#[tauri::command]
fn analysis_operation_status(
    engine: tauri::State<'_, data_engine::DataEngine>,
    operation_id: String,
) -> Result<Option<data_engine::OperationStatus>, String> {
    engine.operation_status(&operation_id)
}

#[tauri::command]
fn analysis_export_query(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::ExportRequest,
) -> Result<data_engine::ExportResult, String> {
    engine.export_query(request)
}

#[tauri::command]
fn analysis_import_file(
    engine: tauri::State<'_, data_engine::DataEngine>,
    request: data_engine::FileImportRequest,
) -> Result<data_engine::DatasetRef, String> {
    engine.import_file(request)
}

#[tauri::command]
async fn analysis_preview_csv(request: data_engine::CsvPreviewRequest) -> Result<data_engine::CsvPreview, String> {
    tauri::async_runtime::spawn_blocking(move || data_engine::preview_csv(request))
        .await.map_err(|error| format!("CSV preview task failed: {error}"))?
}

#[tauri::command]
async fn analysis_import_s3(
    app: AppHandle,
    request: data_engine::S3ImportRequest,
) -> Result<data_engine::DatasetRef, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().import_s3(request))
        .await.map_err(|error| format!("S3 import task failed: {error}"))?
}

#[tauri::command]
async fn analysis_query_mongo(app: AppHandle, request: data_engine::MongoQueryRequest) -> Result<data_engine::AnalysisQueryResult, String> {
    let token = wait_for_auth_token(&app.state::<AuthToken>())?;
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().query_mongo(request, &token, BACKEND_PORT))
        .await.map_err(|_| "MongoDB SQL query task failed".to_string())?
}

#[tauri::command]
fn analysis_memory_limit(engine: tauri::State<'_, data_engine::DataEngine>) -> u32 {
    engine.memory_limit_mb()
}

#[tauri::command]
async fn analysis_set_memory_limit(app: AppHandle, memory_limit_mb: u32) -> Result<u32, String> {
    // Reopening local.duckdb waits for the engine lock, so it runs off the UI thread.
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().set_memory_limit_mb(memory_limit_mb))
        .await.map_err(|error| format!("memory limit task failed: {error}"))?
}

#[tauri::command]
async fn analysis_query_s3(
    app: AppHandle,
    request: data_engine::S3QueryRequest,
) -> Result<data_engine::AnalysisQueryResult, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().query_s3(request))
        .await.map_err(|error| format!("S3 query task failed: {error}"))?
}

#[tauri::command]
async fn analysis_s3_table_info(
    app: AppHandle,
    request: data_engine::S3TableInfoRequest,
) -> Result<data_engine::S3TableInfo, String> {
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().s3_table_info(request))
        .await.map_err(|error| format!("S3 table info task failed: {error}"))?
}

#[tauri::command]
async fn analysis_list_s3(request: data_engine::S3ListRequest) -> Result<data_engine::S3Listing, String> {
    tauri::async_runtime::spawn_blocking(move || data_engine::list_s3_objects(request))
        .await.map_err(|error| format!("S3 listing task failed: {error}"))?
}

#[tauri::command]
async fn analysis_list_ducklake(request: data_engine::S3ListRequest) -> Result<Vec<data_engine::DuckLakeTable>, String> {
    tauri::async_runtime::spawn_blocking(move || data_engine::list_ducklake_tables(request))
        .await.map_err(|error| format!("DuckLake listing task failed: {error}"))?
}

#[tauri::command]
async fn analysis_query_s3_catalog(
    app: AppHandle,
    request: data_engine::S3CatalogQueryRequest,
) -> Result<data_engine::AnalysisQueryResult, String> {
    // Linked tables read their source through the backend; plain S3 queries do not need it.
    let token = wait_for_auth_token(&app.state::<AuthToken>()).ok();
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>()
        .query_s3_catalog(request, token.as_deref().map(|token| (token, BACKEND_PORT))))
        .await.map_err(|error| format!("S3 catalog query task failed: {error}"))?
}

#[tauri::command]
async fn analysis_import_s3_catalog(
    app: AppHandle,
    request: data_engine::S3CatalogImportRequest,
) -> Result<data_engine::DatasetRef, String> {
    let token = wait_for_auth_token(&app.state::<AuthToken>()).ok();
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>()
        .import_s3_catalog(request, token.as_deref().map(|token| (token, BACKEND_PORT))))
        .await.map_err(|error| format!("S3 catalog import task failed: {error}"))?
}

#[tauri::command]
async fn analysis_link_source(app: AppHandle, request: data_engine::SourceLinkRequest) -> Result<data_engine::DatasetRef, String> {
    let token = wait_for_auth_token(&app.state::<AuthToken>())?;
    tauri::async_runtime::spawn_blocking(move || app.state::<data_engine::DataEngine>().link_source(request, &token, BACKEND_PORT))
        .await.map_err(|error| format!("linked table task failed: {error}"))?
}

#[tauri::command]
fn analysis_clear_linked_cache(engine: tauri::State<'_, data_engine::DataEngine>) -> Result<usize, String> {
    engine.clear_linked_cache()
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // WebKitGTK on some Wayland setups crashes during surface setup when the
    // DMABuf renderer is active. Keep Wayland, but opt out of that renderer
    // path unless the user already set an override.
    #[cfg(target_os = "linux")]
    if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none() {
        std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
    }

    // Alguns drivers Mesa/Wayland falham ao criar o contexto EGL/ZINK
    // ("failed to choose pdev", "failed to create dri2 screen") e deixam a
    // janela em branco. Em dev, forçar rendering por software evita esse
    // problema em ambientes virtuais/headless sem afetar releases.
    #[cfg(all(target_os = "linux", debug_assertions))]
    if std::env::var_os("LIBGL_ALWAYS_SOFTWARE").is_none() {
        std::env::set_var("LIBGL_ALWAYS_SOFTWARE", "1");
    }

    let auth_token = generate_auth_token().expect("failed to create per-run auth token");
    let backend_health_token = generate_auth_token().expect("failed to create backend health token");
    let sidecar_auth_token = generate_auth_token().expect("failed to create sidecar auth token");
    let mcp_auth_token = generate_auth_token().expect("failed to create per-run MCP auth token");
    let mcp_start_nonce = generate_auth_token().expect("failed to create MCP start nonce");

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .on_menu_event(|app, event| {
            if event.id() == CHECK_FOR_UPDATES_MENU_ID {
                if let Err(err) = app.emit(CHECK_FOR_UPDATES_EVENT, ()) {
                    log::warn!("failed to emit {CHECK_FOR_UPDATES_EVENT}: {err}");
                }
            } else if event.id() == SHOW_PROCESSES_MENU_ID {
                if let Err(err) = app.emit(SHOW_PROCESSES_EVENT, ()) {
                    log::warn!("failed to emit {SHOW_PROCESSES_EVENT}: {err}");
                }
            } else if event.id() == EXIT_MENU_ID {
                app.exit(0);
            } else if let Err(err) = app.emit(NATIVE_MENU_EVENT, event.id().as_ref()) {
                log::warn!("failed to emit {NATIVE_MENU_EVENT}: {err}");
            }
        })
        .invoke_handler(tauri::generate_handler![
            save_sql_file,
            write_csv_file,
            write_connections_file,
            open_csv_file,
            reveal_csv_file,
            open_sql_file,
            get_sidecar_status,
            get_sidecar_diagnostics,
            get_managed_processes,
            is_portable_install,
            get_installer_language,
            stop_managed_process,
            restart_managed_processes,
            get_auth_token,
            get_mcp_launcher_config,
            prepare_update_install,
            update_channel::install_beta_update,
            set_native_menu_language,
            analysis_import_result,
            analysis_import_source,
            analysis_query,
            analysis_query_start,
            analysis_query_page,
            analysis_query_drop,
            analysis_list_datasets,
            analysis_drop_dataset,
            analysis_rename_dataset,
            analysis_clear,
            analysis_cancel,
            analysis_operation_status,
            analysis_export_query,
            analysis_import_file,
            analysis_preview_csv,
            analysis_import_s3,
            analysis_query_mongo,
            analysis_memory_limit,
            analysis_set_memory_limit,
            analysis_query_s3,
            analysis_s3_table_info,
            analysis_list_s3,
            analysis_list_ducklake,
            analysis_query_s3_catalog,
            analysis_import_s3_catalog,
            analysis_link_source,
            analysis_clear_linked_cache
        ])
        .manage(AuthToken {
            token: Mutex::new(None),
            ready: Condvar::new(),
        })
        .manage(GrantedSqlPaths::default())
        .manage(McpDescriptorPath(Mutex::new(None)))
        .manage(BackendChild(Mutex::new(None)))
        .manage(SidecarChild(Mutex::new(None)))
        .manage(SidecarStatusState(Mutex::new(SidecarDiagnostics {
            status: SIDECAR_STATUS_CHECKING,
            java_executable: None,
            java_version: None,
            message: None,
        })))
        .setup(move |app| {
            let local_data_dir = app.path().app_data_dir()?.join("analysis");
            let legacy_data_dir = std::env::var_os("LOCALAPPDATA")
                .or_else(|| std::env::var_os("XDG_DATA_HOME"))
                .map(std::path::PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("omni-sql");
            let engine = data_engine::DataEngine::open_migrating(
                &local_data_dir.join("local.duckdb"), &legacy_data_dir.join("local.duckdb"),
            ).map_err(std::io::Error::other)?;
            engine.smoke_query().map_err(std::io::Error::other)?;
            app.manage(engine);

            // The log plugin is registered in both debug and release so that
            // release/installer builds still leave a `omni-sql.log` on disk
            // when something goes wrong. In dev the default stdout target is
            // still active; in release we also add a rolling file target in
            // the per-app log directory.
            let log_plugin = {
                #[cfg(not(debug_assertions))]
                {
                    tauri_plugin_log::Builder::new()
                        .level(log::LevelFilter::Info)
                        .target(tauri_plugin_log::Target::new(
                            tauri_plugin_log::TargetKind::LogDir {
                                file_name: Some("omni-sql".to_string()),
                            },
                        ))
                        .build()
                }
                #[cfg(debug_assertions)]
                {
                    tauri_plugin_log::Builder::new()
                        .level(log::LevelFilter::Info)
                        .build()
                }
            };
            app.handle().plugin(log_plugin)?;
            #[cfg(windows)]
            app.manage(ChildJob::new()?);

            // O ícone do bundle (tauri.conf.json `bundle.icon`) tem o texto
            // "Omni SQL" e é o que o Windows usa para o .exe/instalador/Explorer.
            // Em tamanhos pequenos (barra de tarefas, título da janela) o texto
            // fica ilegível, então trocamos o ícone da janela em runtime por
            // uma versão simplificada, sem texto.
            #[cfg(not(target_os = "linux"))]
            if let Some(window) = app.get_webview_window("main") {
                let window_icon = tauri::image::Image::from_bytes(include_bytes!(
                    "../icons/icon-window.png"
                ))?;
                if let Err(err) = window.set_icon(window_icon) {
                    log::warn!("failed to set runtime window icon: {err}");
                }
            }

            // Menu enxuto da aplicação. Os itens predefinidos de edição mantêm
            // o clipboard nativo funcionando também nos formulários do webview.
            if let Some(window) = app.get_webview_window("main") {
                match native_menu(app.handle(), "en") {
                    Ok(menu) => {
                        if let Err(err) = window.set_menu(menu) {
                            log::warn!("failed to set window menu: {err}");
                        }
                    }
                    Err(err) => log::warn!("failed to create native menu: {err}"),
                }
                // On Windows the web header is the title bar (menu, drag region and
                // window buttons), so drop the native caption and menu bar. The menu
                // stays attached so its accelerators keep working.
                #[cfg(windows)]
                {
                    if let Err(err) = window.hide_menu() {
                        log::warn!("failed to hide window menu: {err}");
                    }
                    if let Err(err) = window.set_decorations(false) {
                        log::warn!("failed to remove window decorations: {err}");
                    }
                }
                // The default 1280x800 can be taller than a laptop's work area, which puts the
                // status bar behind the taskbar when the window is restored; fit it instead.
                fit_window_to_work_area(&window);
            }

            // Spawn Node backend as a sidecar: HTTP JSON-RPC on port 41920.
            // In dev, run the TypeScript backend through tsx. Some Linux Node
            // builds expose Node 22 but are compiled without native TS support.
            // Spawn Node backend as a sidecar: HTTP JSON-RPC on port 41920.
            // In dev, run the TypeScript backend through tsx. Some Linux Node
            // builds expose Node 22 but are compiled without native TS support.
            //
            // Never attach to a process inherited from a previous run. A port
            // probe cannot establish ownership, so an occupied fixed port is a
            // setup error instead of an invitation to reuse an unknown server.
            ensure_port_is_free(BACKEND_PORT, "Node backend")?;
            ensure_port_is_free(SIDECAR_PORT, "JVM sidecar")?;

            let (node_executable, backend_entry, backend_cwd) =
                backend_process_paths(app.handle())?;
            let (sidecar_jar, sidecar_dir) = sidecar_process_paths(app.handle())?;
            let sidecar_java = if sidecar_jar.exists() {
                Some(compatible_java(app.handle()))
            } else {
                None
            };
            log::info!("Starting backend sidecar: {}", backend_entry.display());

            let mut backend_command = Command::new(&node_executable);
            clear_inherited_child_overrides(&mut backend_command);
            #[cfg(windows)]
            backend_command.creation_flags(CREATE_NO_WINDOW);
            #[cfg(debug_assertions)]
            backend_command.args(["--import", "tsx"]);
            let mut child = backend_command
                    .arg(&backend_entry)
                    .current_dir(&backend_cwd)
                    .env("OMNI_SQL_PORT", BACKEND_PORT.to_string())
                    .env("OMNI_SQL_AUTH_TOKEN", &auth_token)
                    .env("OMNI_SQL_HEALTH_TOKEN", &backend_health_token)
                    .env("OMNI_SQL_SIDECAR_AUTH_TOKEN", &sidecar_auth_token)
                    .env("OMNI_SQL_MCP_AUTH_TOKEN", &mcp_auth_token)
                    .env(
                        "OMNI_SQL_ALLOWED_ORIGIN",
                        if cfg!(debug_assertions) { "http://localhost:1420" } else { release_allowed_origin() },
                    )
                    .stdin(Stdio::null())
                    .stdout(sidecar_log_stdio(app.handle(), "backend.log"))
                    .stderr(sidecar_log_stdio(app.handle(), "backend.log"))
                    .spawn()
                    .map_err(|e| {
                        log::error!("failed to spawn Node backend: {e}");
                        e
                    })?;
            #[cfg(windows)]
            app.state::<ChildJob>().assign(&mut child)?;
            let state: tauri::State<'_, BackendChild> = app.state();
            *state.0.lock().unwrap() = Some(child);

            let runtime_dir = match mcp_runtime_dir(app.handle()) {
                Ok(dir) => dir,
                Err(err) => {
                    let _ = stop_managed_sidecars(app.handle());
                    return Err(err.into());
                }
            };
            if let Some(runtime_dir) = runtime_dir {
            // Readiness remains asynchronous and checks the actual HTTP service.
            // Keep the child in managed state so window teardown can still kill it;
            // the readiness thread observes its exit through that same state.
            let app_handle = app.handle().clone();
            let backend_auth_token = auth_token.clone();
            let backend_health_token = backend_health_token.clone();
            let backend_health_challenge = generate_auth_token().expect("failed to create backend health challenge");
            let descriptor_runtime_dir = runtime_dir.clone();
            let descriptor_token = mcp_auth_token.clone();
            let descriptor_start_nonce = mcp_start_nonce.clone();
            std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(30);
                let mut startup_warning_logged = false;

                loop {
                    {
                        let state: tauri::State<'_, BackendChild> = app_handle.state();
                        let mut guard = state.0.lock().unwrap();
                        if let Some(child) = guard.as_mut() {
                            match child.try_wait() {
                                Ok(Some(status)) => {
                                    log::warn!(
                                        "backend sidecar exited before becoming ready with status {status}"
                                    );
                                    remove_mcp_runtime_descriptor(&app_handle);
                                    return;
                                }
                                Ok(None) => {}
                                Err(err) => {
                                    log::warn!("failed to check backend sidecar status: {err}");
                                }
                            }
                        } else {
                            remove_mcp_runtime_descriptor(&app_handle);
                            return;
                        }
                    }

                    let expected_health_proof = health_proof(&backend_health_challenge, &backend_health_token);
                    let last_probe_error = match http_get(BACKEND_PORT, &format!("/health?challenge={backend_health_challenge}"), None) {
                        Ok((status, body)) if backend_health_is_expected(status, &body, &expected_health_proof) => {
                            let token_state: tauri::State<'_, AuthToken> = app_handle.state();
                            *token_state.token.lock().unwrap() = Some(backend_auth_token.clone());
                            token_state.ready.notify_all();
                            let publish_error = {
                                let state: tauri::State<'_, BackendChild> = app_handle.state();
                                let mut guard = state.0.lock().unwrap();
                                match guard.as_mut() {
                                    Some(child) => match child.try_wait() {
                                        Ok(None) => match write_mcp_runtime_descriptor(
                                            &descriptor_runtime_dir,
                                            &descriptor_token,
                                            std::process::id(),
                                            &descriptor_start_nonce,
                                        ) {
                                            Ok(path) => {
                                                let descriptor_state: tauri::State<'_, McpDescriptorPath> =
                                                    app_handle.state();
                                                *descriptor_state.0.lock().unwrap() = Some(path);
                                                None
                                            }
                                            Err(err) => Some(err),
                                        },
                                        Ok(Some(status)) => Some(format!(
                                            "backend sidecar exited before descriptor publication with status {status}"
                                        )),
                                        Err(err) => Some(format!(
                                            "failed to check backend sidecar before descriptor publication: {err}"
                                        )),
                                    },
                                    None => Some("backend sidecar is no longer managed".to_string()),
                                }
                            };

                            if let Some(err) = publish_error {
                                log::warn!("MCP launcher disabled: failed to publish runtime descriptor: {err}");
                                remove_mcp_runtime_descriptor(&app_handle);
                                return;
                            }

                            // Point existing client configurations at this
                            // version's server without waiting for the dialog.
                            #[cfg(not(debug_assertions))]
                            if let Err(err) = refresh_mcp_launcher(&app_handle) {
                                log::warn!("failed to refresh MCP launcher: {err}");
                            }

                            log::info!("backend sidecar health check passed on 127.0.0.1:{BACKEND_PORT}");
                            break;
                        }
                        Ok((status, body)) => backend_health_probe_error(status, &body),
                        Err(err) => err,
                    };

                    if !startup_warning_logged && Instant::now() >= deadline {
                        log::warn!(
                            "backend sidecar did not become ready in 30s; continuing health checks; last /health probe error: {last_probe_error}"
                        );
                        startup_warning_logged = true;
                    }
                    std::thread::sleep(Duration::from_millis(100));
                }

                loop {
                    let exited = {
                        let state: tauri::State<'_, BackendChild> = app_handle.state();
                        let mut guard = state.0.lock().unwrap();
                        match guard.as_mut() {
                            Some(child) => match child.try_wait() {
                                Ok(Some(status)) => {
                                    log::warn!("backend sidecar exited before MCP became available with status {status}");
                                    true
                                }
                                Ok(None) => false,
                                Err(err) => {
                                    log::warn!("failed to check backend sidecar status: {err}");
                                    false
                                }
                            },
                            None => true,
                        }
                    };
                    if exited {
                        remove_mcp_runtime_descriptor(&app_handle);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            });
            }

            // Sidecar JVM (Fase 3, opcional): spawn assíncrono, nunca bloqueia o
            // boot da janela. Ele expõe /scope/resolve para as colunas de CTE;
            // falhas continuam sendo tratadas pelo backend como fallback tier1.
            //
            // Roda o jar já compilado direto (`java -jar`), NUNCA via `gradlew
            // run`: o wrapper do Gradle sobe um Daemon que sobrevive à morte
            // do processo que o lançou, então `child.kill()` no window-destroy
            // não mata o processo real que segura a porta — ele fica órfão e
            // trava a próxima subida com `BindException: Address already in
            // use`. `java -jar` é um processo comum, sem Daemon, que o kill
            // mata de verdade. Gere/atualize o jar com `./gradlew jar`.
            if sidecar_jar.exists() {
                let (java_executable, java_version) = match sidecar_java.expect("sidecar Java result resolved above") {
                    Ok(java) => java,
                    Err(message) => {
                        log::warn!("{message} — autocomplete segue em tier1");
                        let state: tauri::State<'_, SidecarStatusState> = app.state();
                        *state.0.lock().unwrap() = SidecarDiagnostics {
                            status: SIDECAR_STATUS_UNAVAILABLE,
                            java_executable: None,
                            java_version: None,
                            message: Some(message),
                        };
                        emit_sidecar_status(app.handle(), SIDECAR_STATUS_UNAVAILABLE);
                        return Ok(());
                    }
                };
                log::info!(
                    "Using Java {java_version} for JVM sidecar: {}",
                    java_executable.display()
                );
                {
                    let state: tauri::State<'_, SidecarStatusState> = app.state();
                    *state.0.lock().unwrap() = SidecarDiagnostics {
                        status: SIDECAR_STATUS_CHECKING,
                        java_executable: Some(java_executable.display().to_string()),
                        java_version: Some(java_version),
                        message: None,
                    };
                }
                let mut cmd = Command::new(&java_executable);
                clear_inherited_child_overrides(&mut cmd);
                #[cfg(windows)]
                cmd.creation_flags(CREATE_NO_WINDOW);
                // Java4Shell (CVE-2026-114938) mitigation: the reported overflow is in
                // HotSpot's AVX-512 Base64 decode intrinsic, so fall back to the pure
                // Java decoder. IgnoreUnrecognizedVMOptions keeps non-HotSpot JVMs
                // (e.g. OpenJ9 from PATH) starting. Remove once the bundled JRE ships
                // the fix.
                cmd.arg("-XX:+IgnoreUnrecognizedVMOptions")
                    .arg("-XX:-UseBASE64Intrinsics");
                cmd.arg("-jar").arg(&sidecar_jar);
                cmd.current_dir(&sidecar_dir)
                    .env("OMNI_SIDE_CAR_PORT", SIDECAR_PORT.to_string())
                    .env("OMNI_SQL_AUTH_TOKEN", &sidecar_auth_token)
                    .stdin(Stdio::null())
                    .stdout(sidecar_log_stdio(app.handle(), "sidecar.log"))
                    .stderr(sidecar_log_stdio(app.handle(), "sidecar.log"));

                match cmd.spawn() {
                    Ok(mut child) => {
                        #[cfg(windows)]
                        app.state::<ChildJob>().assign(&mut child)?;
                        log::info!("Starting JVM sidecar (tier2, background boot)");
                        let sidecar_state: tauri::State<'_, SidecarChild> = app.state();
                        *sidecar_state.0.lock().unwrap() = Some(child);

                        // HTTP health validation runs asynchronously and verifies
                        // identity, not merely that some process owns the port.
                        let app_handle = app.handle().clone();
                        let sidecar_auth_token = sidecar_auth_token.clone();
                        emit_sidecar_status(&app_handle, SIDECAR_STATUS_CHECKING);
                        std::thread::spawn(move || {
                            let deadline = Instant::now() + Duration::from_secs(30);
                            let mut last_probe_error = "no health probe completed".to_string();

                            while Instant::now() < deadline {
                                {
                                    let state: tauri::State<'_, SidecarChild> = app_handle.state();
                                    let mut guard = state.0.lock().unwrap();
                                    if let Some(child) = guard.as_mut() {
                                        match child.try_wait() {
                                            Ok(Some(status)) => {
                                                let message = format!(
                                                    "JVM sidecar encerrou com status {status}; último diagnóstico: {last_probe_error}"
                                                );
                                                log::warn!("{message}");
                                                let diagnostics: tauri::State<'_, SidecarStatusState> = app_handle.state();
                                                diagnostics.0.lock().unwrap().message = Some(message);
                                                emit_sidecar_status(
                                                    &app_handle,
                                                    SIDECAR_STATUS_UNAVAILABLE,
                                                );
                                                return;
                                            }
                                            Ok(None) => {}
                                            Err(err) => {
                                                log::warn!(
                                                    "failed to check JVM sidecar status: {err}"
                                                );
                                            }
                                        }
                                    }
                                }

                                match http_get(SIDECAR_PORT, "/health", Some(&sidecar_auth_token)) {
                                    Ok((status, body))
                                        if status == 200 && sidecar_health_is_expected(&body) =>
                                    {
                                        log::info!("JVM sidecar health check passed on 127.0.0.1:{SIDECAR_PORT}");
                                        emit_sidecar_status(&app_handle, SIDECAR_STATUS_READY);
                                        return;
                                    }
                                    Ok((status, body)) => {
                                        last_probe_error = sidecar_health_probe_error(status, &body);
                                    }
                                    Err(err) => {
                                        last_probe_error = err;
                                    }
                                }

                                std::thread::sleep(Duration::from_millis(300));
                            }
                            let message = format!("JVM sidecar não ficou pronto em 30s: {last_probe_error}");
                            log::warn!("{message} — autocomplete segue em tier1");
                            let state: tauri::State<'_, SidecarStatusState> = app_handle.state();
                            state.0.lock().unwrap().message = Some(message);
                            emit_sidecar_status(&app_handle, SIDECAR_STATUS_UNAVAILABLE);
                        });
                    }
                    Err(e) => {
                        let message = format!("não foi possível iniciar Java em {}: {e}", java_executable.display());
                        log::warn!("{message} — autocomplete segue em tier1");
                        let state: tauri::State<'_, SidecarStatusState> = app.state();
                        state.0.lock().unwrap().message = Some(message);
                        emit_sidecar_status(app.handle(), SIDECAR_STATUS_UNAVAILABLE);
                    }
                }
            } else {
                let message = "JVM sidecar jar não encontrado; gere-o com ./gradlew jar".to_string();
                log::info!("{message} — autocomplete segue em tier1");
                let state: tauri::State<'_, SidecarStatusState> = app.state();
                state.0.lock().unwrap().message = Some(message);
                emit_sidecar_status(app.handle(), SIDECAR_STATUS_UNAVAILABLE);
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                let _ = stop_managed_sidecars(window.app_handle());
                remove_mcp_runtime_descriptor(window.app_handle());
            }
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app_handle, event| {
            if let tauri::RunEvent::Exit = event {
                let _ = stop_managed_sidecars(app_handle);
                remove_mcp_runtime_descriptor(app_handle);
            }
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidecar_health_requires_the_expected_identity() {
        let expected = r#"{"status":"ok","service":"omni-sql-sidecar","protocol":"http-json"}"#;
        assert!(sidecar_health_is_expected(expected));
        assert!(!sidecar_health_is_expected(
            r#"{"status":"ok","service":"other","protocol":"http-json"}"#
        ));
        assert!(!sidecar_health_is_expected(
            r#"{"status":"ok","service":"omni-sql-sidecar","protocol":"other"}"#
        ));
    }

    #[test]
    fn backend_health_probe_reports_non_ready_responses() {
        let proof = health_proof("challenge", "health-token");
        assert!(backend_health_is_expected(200, &format!(r#"{{"status":"ok","proof":"{proof}"}}"#), &proof));
        assert!(!backend_health_is_expected(200, r#"{"status":"ok"}"#, &proof));
        assert_eq!(
            backend_health_probe_error(503, r#"{"status":"starting"}"#),
            "unexpected /health response: HTTP 503, status field Some(\"starting\")"
        );
    }

    #[test]
    fn health_response_parser_requires_a_valid_http_response() {
        let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::{Read, Write};
            let mut request = [0_u8; 512];
            let request_length = stream.read(&mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..request_length]);
            assert!(request.starts_with("GET /health HTTP/1.1\r\n"));
            assert!(request.contains("Authorization: Bearer test-token\r\n"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n{\"status\":\"ok\"}")
                .unwrap();
        });

        assert_eq!(
            http_get(port, "/health", Some("test-token")).unwrap(),
            (200, r#"{"status":"ok"}"#.to_string())
        );
        server.join().unwrap();
    }

    #[test]
    fn health_response_parser_rejects_malformed_responses() {
        let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            use std::io::{Read, Write};
            let mut request = [0_u8; 512];
            stream.read(&mut request).unwrap();
            stream.write_all(b"not an HTTP response").unwrap();
        });

        assert_eq!(
            http_get(port, "/health", Some("test-token")).unwrap_err(),
            "health response has no HTTP header/body separator"
        );
        server.join().unwrap();
    }

    #[test]
    fn only_unused_loopback_ports_are_accepted() {
        let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let error = ensure_port_is_free(port, "backend").unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AddrInUse);
        assert!(error.to_string().contains("cannot start backend"));

        drop(listener);
        ensure_port_is_free(port, "backend").unwrap();
    }

    #[test]
    fn health_json_field_parser_accepts_only_quoted_fields() {
        assert_eq!(
            json_string_field(r#"{"status":"ok","service":"sidecar"}"#, "status"),
            Some("ok".to_string())
        );
        assert_eq!(json_string_field(r#"{"status": "ok"}"#, "service"), None);
        assert_eq!(json_string_field(r#"{"status":true}"#, "status"), None);
        assert_eq!(json_string_field(r#"{"status":"ok}"#, "status"), None);
    }

    #[test]
    fn sidecar_health_probe_reports_http_status_and_identity() {
        assert_eq!(
            sidecar_health_probe_error(
                503,
                r#"{"status":"starting","service":"other","protocol":"other"}"#
            ),
            "unexpected /health response: HTTP 503, status field Some(\"starting\"), service field Some(\"other\"), protocol field Some(\"other\")"
        );
    }

    #[test]
    fn sidecar_status_event_contract_is_stable() {
        assert_eq!(SIDECAR_STATUS_EVENT, "sidecar-status");
        assert_eq!(
            [
                SIDECAR_STATUS_CHECKING,
                SIDECAR_STATUS_READY,
                SIDECAR_STATUS_UNAVAILABLE,
            ],
            ["checking", "ready", "unavailable"]
        );
        assert_eq!(
            serde_json::to_string(SIDECAR_STATUS_READY).unwrap(),
            r#""ready""#
        );
    }

    #[test]
    fn sidecar_status_state_starts_checking_and_is_thread_safe() {
        let state = SidecarStatusState(Mutex::new(SidecarDiagnostics {
            status: SIDECAR_STATUS_CHECKING,
            java_executable: None,
            java_version: None,
            message: None,
        }));
        assert_eq!(state.0.lock().unwrap().status, "checking");

        state.0.lock().unwrap().status = SIDECAR_STATUS_READY;
        assert_eq!(state.0.lock().unwrap().status, "ready");
    }

    #[test]
    fn parses_modern_and_legacy_java_versions() {
        assert_eq!(parse_java_major_version(r#"openjdk version "21.0.8" 2025-07-15"#), Some(21));
        assert_eq!(parse_java_major_version(r#"java version "1.8.0_451""#), Some(8));
        assert_eq!(parse_java_major_version("unrecognized output"), None);
    }

    #[test]
    fn auth_tokens_are_random_256_bit_hex_values() {
        let first = generate_auth_token().unwrap();
        let second = generate_auth_token().unwrap();

        assert_eq!(first.len(), 64);
        assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(first, second);
    }

    #[test]
    fn mcp_descriptor_contract_is_secret_and_run_bound() {
        let runtime_dir = std::env::temp_dir().join(format!(
            "omni-sql-mcp-runtime-{}-{}",
            std::process::id(),
            generate_auth_token().unwrap()
        ));
        std::fs::create_dir_all(&runtime_dir).unwrap();

        let path = write_mcp_runtime_descriptor(&runtime_dir, "mcp-secret", 1234, "run-nonce")
            .unwrap();
        let descriptor: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            descriptor,
            serde_json::json!({
                "endpoint": "http://127.0.0.1:41920/mcp",
                "token": "mcp-secret",
                "pid": 1234,
                "startNonce": "run-nonce",
            })
        );
        assert!(std::fs::read_dir(&runtime_dir)
            .unwrap()
            .all(|entry| entry.unwrap().file_name() == MCP_DESCRIPTOR_FILE));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&runtime_dir).unwrap().permissions().mode() & 0o777, 0o700);
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }

        let second_path =
            write_mcp_runtime_descriptor(&runtime_dir, "next-secret", 5678, "next-run").unwrap();
        assert_eq!(path, second_path);
        assert!(std::fs::read_to_string(path).unwrap().contains("next-secret"));
        std::fs::remove_dir_all(runtime_dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn windows_mcp_security_descriptor_builds_with_protected_dacl() {
        let security = WindowsMcpSecurity::new().unwrap();
        assert!(!security.acl.is_empty());
        assert!(!security._current_user_sid.is_empty());
        assert!(!security._local_system_sid.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_launcher_paths_do_not_expose_verbatim_prefix() {
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from(r"\\?\C:\Users\developer\node.exe")),
            PathBuf::from(r"C:\Users\developer\node.exe")
        );
    }

    #[test]
    fn mcp_launcher_config_contains_no_secret() {
        let config = McpLauncherConfig {
            command: "/runtime/node".to_string(),
            args: vec![
                "/user/mcp-server/index.js".to_string(),
                "/user/runtime/mcp.json".to_string(),
            ],
        };
        let value = serde_json::to_value(config).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "command": "/runtime/node",
                "args": ["/user/mcp-server/index.js", "/user/runtime/mcp.json"],
            })
        );
        assert!(value.get("mcp_token").is_none());
    }

    #[test]
    fn mcp_launcher_cache_keeps_old_runtime_available_during_updates() {
        let directory = std::env::temp_dir().join(format!(
            "omni-sql-mcp-launcher-test-{}-{}",
            std::process::id(),
            generate_auth_token().unwrap()
        ));
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("bundled-node.exe");
        let cache = directory.join("cache");
        fs::write(&source, b"old runtime").unwrap();
        let old = stage_mcp_launcher_file(&source, &cache, "node", "exe").unwrap();
        assert_eq!(stage_mcp_launcher_file(&source, &cache, "node", "exe").unwrap(), old);

        fs::write(&source, b"new runtime").unwrap();
        let new = stage_mcp_launcher_file(&source, &cache, "node", "exe").unwrap();
        assert_ne!(new, old);
        assert_eq!(fs::read(&old).unwrap(), b"old runtime");
        assert_eq!(fs::read(&new).unwrap(), b"new runtime");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn mcp_launcher_loader_follows_server_updates_at_a_stable_path() {
        let directory = std::env::temp_dir().join(format!(
            "omni-sql-mcp-loader-test-{}-{}",
            std::process::id(),
            generate_auth_token().unwrap()
        ));
        fs::create_dir_all(&directory).unwrap();
        let source = directory.join("index.js");
        let cache = directory.join("cache");
        let node = directory.join("node.exe");
        fs::write(&node, b"runtime").unwrap();
        let staged_node = stage_mcp_launcher_file(&node, &cache, "node", "exe").unwrap();

        fs::write(&source, b"old server").unwrap();
        let loader = stage_mcp_server_launcher(&source, &cache).unwrap();
        let old_server = cache.join(fs::read_to_string(cache.join(MCP_LAUNCHER_POINTER_NAME)).unwrap());
        assert_eq!(fs::read(&old_server).unwrap(), b"old server");
        assert_eq!(fs::read_to_string(&loader).unwrap(), MCP_LAUNCHER_LOADER);

        fs::write(&source, b"new server").unwrap();
        assert_eq!(stage_mcp_server_launcher(&source, &cache).unwrap(), loader);
        let new_server = cache.join(fs::read_to_string(cache.join(MCP_LAUNCHER_POINTER_NAME)).unwrap());
        assert_eq!(fs::read(&new_server).unwrap(), b"new server");
        assert_eq!(
            fs::read_to_string(&old_server).unwrap(),
            MCP_LEGACY_SERVER_REDIRECT,
            "configs naming an older copy start the current server through the loader"
        );
        assert!(staged_node.is_file(), "Node copies referenced by client configs are kept");

        // Downgrading restages the redirected build instead of failing.
        fs::write(&source, b"old server").unwrap();
        stage_mcp_server_launcher(&source, &cache).unwrap();
        assert_eq!(fs::read(&old_server).unwrap(), b"old server");
        assert_eq!(fs::read_to_string(&new_server).unwrap(), MCP_LEGACY_SERVER_REDIRECT);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn staged_mcp_server_names_require_a_sha256_hash() {
        assert!(is_staged_mcp_server_name(&format!("server-{}.mjs", "a".repeat(64))));
        assert!(!is_staged_mcp_server_name("server.mjs"));
        assert!(!is_staged_mcp_server_name("server-current"));
        assert!(!is_staged_mcp_server_name(&format!("server-{}.mjs", "A".repeat(64))));
        assert!(!is_staged_mcp_server_name(&format!("node-{}.mjs", "a".repeat(64))));
    }

    #[test]
    fn portable_marker_requires_a_file_beside_the_executable() {
        let directory = std::env::temp_dir().join(format!(
            "omni-sql-portable-test-{}-{}",
            std::process::id(),
            generate_auth_token().unwrap()
        ));
        fs::create_dir_all(&directory).unwrap();
        assert!(!has_portable_marker(&directory));

        fs::create_dir(directory.join(PORTABLE_MARKER)).unwrap();
        assert!(!has_portable_marker(&directory));

        fs::remove_dir(directory.join(PORTABLE_MARKER)).unwrap();
        fs::write(directory.join(PORTABLE_MARKER), b"").unwrap();
        assert!(has_portable_marker(&directory));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn sidecar_endpoints_are_loopback_only() {
        assert_eq!(LOCALHOST, "127.0.0.1");
        assert_eq!(BACKEND_PORT, 41920);
        assert_eq!(SIDECAR_PORT, 41921);
    }

    #[test]
    fn release_origin_matches_the_tauri_webview_platform() {
        assert_eq!(
            release_allowed_origin(),
            if cfg!(target_os = "windows") {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
        );
        assert_ne!(release_allowed_origin(), "*");
    }

    #[test]
    fn update_menu_uses_frontend_check_event_without_opening_url() {
        assert_eq!(CHECK_FOR_UPDATES_MENU_ID, "check-for-updates");
        assert_eq!(CHECK_FOR_UPDATES_EVENT, "check-for-updates");
    }

    #[test]
    fn child_environment_cannot_override_runtime_security_settings() {
        for variable in [
            "NODE_OPTIONS",
            "JAVA_TOOL_OPTIONS",
            "LD_PRELOAD",
            "OMNI_SQL_PORT",
            "OMNI_SQL_AUTH_TOKEN",
            "OMNI_SQL_MCP_AUTH_TOKEN",
            "OMNI_SQL_ALLOWED_ORIGIN",
            "OMNI_SIDE_CAR_PORT",
        ] {
            assert!(CHILD_ENV_OVERRIDES.contains(&variable));
        }
    }

    #[test]
    fn production_csp_allows_only_the_required_origins() {
        let config: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        let csp = config["app"]["security"]["csp"].as_str().unwrap();

        assert_eq!(
            csp,
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' asset: data: blob:; font-src 'self' data: blob:; worker-src 'self' blob:; child-src 'self' blob:; connect-src ipc: http://ipc.localhost http://127.0.0.1:41920 http://localhost:41920"
        );

        let connect_src = csp
            .split(';')
            .find_map(|directive| directive.trim().strip_prefix("connect-src "))
            .unwrap();
        assert_eq!(
            connect_src,
            "ipc: http://ipc.localhost http://127.0.0.1:41920 http://localhost:41920"
        );
        assert!(!connect_src.contains("https:") && !connect_src.contains("ws:"));
    }

    #[test]
    fn malformed_health_status_lines_are_rejected() {
        for response in [b"HTTP/1.1\r\n\r\n".as_slice(), b"HTTP/1.1 nope\r\n\r\n".as_slice()] {
            let listener = std::net::TcpListener::bind((LOCALHOST, 0)).unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                use std::io::{Read, Write};
                let mut request = [0_u8; 512];
                stream.read(&mut request).unwrap();
                stream.write_all(response).unwrap();
            });

            let error = http_get(port, "/health", Some("test-token")).unwrap_err();
            assert!(
                error == "health response has no HTTP status"
                    || error.starts_with("invalid health HTTP status:"),
                "unexpected parser error: {error}"
            );
            server.join().unwrap();
        }
    }

    #[test]
    fn descriptor_rejects_non_directory_runtime_paths_without_leaving_a_temporary_file() {
        let path = std::env::temp_dir().join(format!(
            "omni-sql-mcp-runtime-file-{}-{}",
            std::process::id(),
            generate_auth_token().unwrap()
        ));
        std::fs::File::create(&path).unwrap();

        let error = write_mcp_runtime_descriptor(&path, "mcp-secret", 1234, "run-nonce")
            .unwrap_err();

        assert!(error.contains("MCP runtime") || error.contains("runtime descriptor"));
        assert!(std::fs::metadata(&path).unwrap().is_file());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn child_processes_cannot_inherit_runtime_security_overrides() {
        #[cfg(windows)]
        let mut command = {
            let mut command = std::process::Command::new("cmd");
            command.args(["/C", "set"]);
            command
        };
        #[cfg(not(windows))]
        let mut command = std::process::Command::new("env");
        command
            .env("NODE_OPTIONS", "--require=/tmp/untrusted.js")
            .env("OMNI_SQL_AUTH_TOKEN", "leaked-token");
        clear_inherited_child_overrides(&mut command);

        let output = command.output().unwrap();
        let environment = String::from_utf8(output.stdout).unwrap();
        assert!(!environment.contains("NODE_OPTIONS="));
        assert!(!environment.contains("OMNI_SQL_AUTH_TOKEN="));
    }

    #[test]
    fn development_runtime_paths_resolve_to_real_project_dependencies() {
        let root = workspace_root();
        assert!(root.join("packages/mcp-server").is_dir());
        assert!(resolve_dev_node_executable().unwrap().is_file());
        assert_eq!(
            strip_verbatim_prefix(PathBuf::from("packages/mcp-server/dist/index.js")),
            PathBuf::from("packages/mcp-server/dist/index.js")
        );
    }
}

fn fit_window_to_work_area(window: &tauri::WebviewWindow) {
    let Ok(Some(monitor)) = window.current_monitor() else { return };
    let area = monitor.work_area();
    let (Ok(size), Ok(inner)) = (window.outer_size(), window.inner_size()) else { return };
    let width = size.width.min(area.size.width);
    let height = size.height.min(area.size.height);
    if width == size.width && height == size.height { return; }
    // set_size takes the inner size: leave room for the (possibly invisible) frame.
    let frame_width = size.width.saturating_sub(inner.width);
    let frame_height = size.height.saturating_sub(inner.height);
    let inner_size = tauri::PhysicalSize::new(width.saturating_sub(frame_width), height.saturating_sub(frame_height));
    if let Err(err) = window.set_size(inner_size) {
        log::warn!("failed to fit window to the work area: {err}");
        return;
    }
    let x = area.position.x + ((area.size.width - width) / 2) as i32;
    let y = area.position.y + ((area.size.height - height) / 2) as i32;
    if let Err(err) = window.set_position(tauri::PhysicalPosition::new(x, y)) {
        log::warn!("failed to center window in the work area: {err}");
    }
}
