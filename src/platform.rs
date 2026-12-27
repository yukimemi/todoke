//! OS-specific helpers: pipe path defaults, detached spawn, etc.

use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result};

/// Windows only lets the foreground process (or one it started) raise a
/// window. todoke usually is such a process, but the GUI it hands off to is
/// not, so pass the right on. Fails harmlessly when todoke doesn't hold it.
pub fn allow_set_foreground() {
    #[cfg(windows)]
    // SAFETY: no pointers or handles are involved.
    unsafe {
        use windows_sys::Win32::UI::WindowsAndMessaging::{ASFW_ANY, AllowSetForegroundWindow};
        AllowSetForegroundWindow(ASFW_ANY);
    }
}

#[cfg(windows)]
pub use window::{raise_window_id, raise_window_of, raise_window_titled};

/// The first of `pid` and its ancestors that owns a window. `parents` maps a
/// pid to its parent pid and executable name. Stops at `explorer.exe`, whose
/// windows belong to whoever merely launched the editor.
#[cfg(any(windows, test))]
fn window_owner(
    mut pid: u32,
    parents: &std::collections::HashMap<u32, (u32, String)>,
    has_window: impl Fn(u32) -> bool,
) -> Option<u32> {
    // Bounded: reused pids can make the parent chain loop.
    for _ in 0..8 {
        let (parent, exe) = parents.get(&pid)?;
        if exe.eq_ignore_ascii_case("explorer.exe") {
            return None;
        }
        if has_window(pid) {
            return Some(pid);
        }
        pid = *parent;
    }
    None
}

#[cfg(windows)]
mod window {
    use std::collections::HashMap;

    use windows_sys::Win32::Foundation::{CloseHandle, HWND, INVALID_HANDLE_VALUE, LPARAM};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, FindWindowW, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GetAncestor, GetWindow,
        GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, SW_RESTORE,
        SetForegroundWindow, ShowWindow, WS_EX_TOOLWINDOW,
    };
    use windows_sys::core::BOOL;

    /// Restore and foreground the window of `pid` or its GUI ancestor.
    pub fn raise_window_of(pid: u32) -> bool {
        let mut windows: Vec<(u32, HWND)> = Vec::new();
        // SAFETY: the callback only uses the Vec for the duration of the call.
        unsafe { EnumWindows(Some(collect), &mut windows as *mut _ as LPARAM) };
        let find = |pid| windows.iter().find(|(p, _)| *p == pid).map(|&(_, w)| w);
        let owner = super::window_owner(pid, &processes(), |p| find(p).is_some());
        owner.and_then(find).is_some_and(raise)
    }

    pub fn raise_window_id(id: usize) -> bool {
        // SAFETY: GetAncestor rejects invalid handles and resolves child windows.
        let hwnd = unsafe { GetAncestor(id as HWND, GA_ROOT) };
        raise(hwnd)
    }

    pub async fn raise_window_titled(title: &str) -> bool {
        let title: Vec<u16> = title.encode_utf16().chain([0]).collect();
        // The GUI handles Neovim's title event asynchronously.
        let mut interval = tokio::time::interval(std::time::Duration::from_millis(15));
        for _ in 0..12 {
            interval.tick().await;
            // SAFETY: the title is NUL-terminated and lives through the call.
            let hwnd = unsafe { FindWindowW(std::ptr::null(), title.as_ptr()) };
            if raise(hwnd) {
                return true;
            }
        }
        false
    }

    fn raise(hwnd: HWND) -> bool {
        // SAFETY: User32 validates the opaque window handle.
        unsafe {
            if hwnd.is_null() || IsWindowVisible(hwnd) == 0 {
                return false;
            }
            if IsIconic(hwnd) != 0 {
                ShowWindow(hwnd, SW_RESTORE);
            }
            if SetForegroundWindow(hwnd) == 0 {
                tracing::debug!("raise_window: SetForegroundWindow refused");
            }
        }
        true
    }

    /// Collect the visible top-level application windows with their pids.
    unsafe extern "system" fn collect(hwnd: HWND, out: LPARAM) -> BOOL {
        // SAFETY: `out` is the Vec passed to EnumWindows above.
        unsafe {
            let tool = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW != 0;
            if IsWindowVisible(hwnd) != 0 && GetWindow(hwnd, GW_OWNER).is_null() && !tool {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, &mut pid);
                (*(out as *mut Vec<(u32, HWND)>)).push((pid, hwnd));
            }
        }
        1
    }

    fn processes() -> HashMap<u32, (u32, String)> {
        let mut map = HashMap::new();
        // SAFETY: `entry` is sized as the API requires and the handle is closed.
        unsafe {
            let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
            if snapshot == INVALID_HANDLE_VALUE {
                return map;
            }
            let mut entry: PROCESSENTRY32W = std::mem::zeroed();
            entry.dwSize = size_of::<PROCESSENTRY32W>() as u32;
            let mut more = Process32FirstW(snapshot, &mut entry);
            while more != 0 {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(0);
                let exe = String::from_utf16_lossy(&entry.szExeFile[..len]);
                map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, exe));
                more = Process32NextW(snapshot, &mut entry);
            }
            CloseHandle(snapshot);
        }
        map
    }
}

#[cfg(test)]
mod window_owner_tests {
    use super::window_owner;

    fn tree(rows: &[(u32, u32, &str)]) -> std::collections::HashMap<u32, (u32, String)> {
        rows.iter()
            .map(|&(pid, parent, exe)| (pid, (parent, exe.to_string())))
            .collect()
    }

    #[test]
    fn walks_up_to_the_gui_but_not_into_explorer() {
        let procs = tree(&[
            (4, 3, "nvim.exe"),
            (3, 2, "nvim.exe"),
            (2, 1, "neovide.exe"),
            (1, 0, "explorer.exe"),
        ]);
        assert_eq!(window_owner(4, &procs, |p| p <= 2), Some(2));
        assert_eq!(window_owner(4, &procs, |p| p == 1), None);
    }

    #[test]
    fn terminates_on_a_looping_parent_chain() {
        let procs = tree(&[(1, 2, "a.exe"), (2, 1, "b.exe")]);
        assert_eq!(window_owner(1, &procs, |_| false), None);
    }
}

/// macOS: make `cmd` resolve and run with the user's login-shell `PATH`.
///
/// When todoke is started by LaunchServices (file association, Dock) it only
/// inherits launchd's minimal `PATH`, so a bare `neovide` can't be found and
/// anything the child spawns (mise / Homebrew tools) is missing too. We ask
/// `$SHELL -lc 'echo -n "$PATH"'` once per process and set it on the child.
/// Skipped when the inherited `PATH` is already richer than the system
/// default (terminal launch), so that path pays no login-shell startup cost.
/// Fail-soft: any failure leaves the inherited `PATH` untouched. Call before
/// applying user-configured `env` so an explicit `PATH` there still wins.
pub fn apply_login_path(cmd: &mut Command) {
    #[cfg(target_os = "macos")]
    {
        let inherited = std::env::var("PATH").unwrap_or_default();
        if is_minimal_path(&inherited)
            && let Some(resolved) = LOGIN_PATH.as_deref()
        {
            cmd.env("PATH", resolved);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = cmd;
}

/// True when every `PATH` entry is part of the stock macOS system set.
#[cfg(any(target_os = "macos", test))]
fn is_minimal_path(path: &str) -> bool {
    const SYSTEM: [&str; 4] = ["/usr/bin", "/bin", "/usr/sbin", "/sbin"];
    path.split(':')
        .filter(|s| !s.is_empty())
        .all(|s| SYSTEM.contains(&s))
}

#[cfg(target_os = "macos")]
static LOGIN_PATH: std::sync::LazyLock<Option<String>> = std::sync::LazyLock::new(|| {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_string());
    let output = Command::new(&shell)
        .args([
            "-lc",
            "printf '%s%s%s' __TODOKE_PATH_BEGIN__ \"$PATH\" __TODOKE_PATH_END__",
        ])
        .output()
        .inspect_err(|e| tracing::warn!("login shell PATH: spawn {shell} failed: {e}"))
        .ok()?;
    if !output.status.success() {
        tracing::warn!("login shell PATH: {shell} exited with {}", output.status);
        return None;
    }
    extract_marked_path(&String::from_utf8_lossy(&output.stdout))
});

/// Pull the `PATH` out from between the markers, ignoring any startup-script
/// output the login shell printed before or after it.
#[cfg(any(target_os = "macos", test))]
fn extract_marked_path(stdout: &str) -> Option<String> {
    let rest = stdout.rsplit_once("__TODOKE_PATH_BEGIN__")?.1;
    let path = rest.split_once("__TODOKE_PATH_END__")?.0.trim();
    (!path.is_empty()).then(|| path.to_string())
}

#[cfg(windows)]
use std::ffi::OsString;
#[cfg(windows)]
use std::process::Stdio;

/// Windows `CreateProcess` flag: child inherits no console.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// Windows `CreateProcess` flag: child gets no console at all.
#[cfg(windows)]
const DETACHED_PROCESS: u32 = 0x0000_0008;

/// Spawn a process detached so it survives the parent's exit.
///
/// When `gui` is `true`, the handler is assumed to be a GUI app (neovide,
/// nvim-qt, VSCode, firefox, …) — on Windows we skip the `cmd /c start`
/// wrapper and use `CREATE_NO_WINDOW + DETACHED_PROCESS` so no transient
/// cmd window flashes before the GUI appears. stdio is set to `Stdio::null`
/// since a GUI app doesn't need the parent terminal.
///
/// When `gui` is `false` (TUI / console handlers — nvim in a terminal,
/// helix, bat, …), we go through `cmd.exe /c start "" <program> <args>...`
/// rather than calling `CreateProcess(CREATE_NEW_CONSOLE)` directly. Reason:
/// Rust's `Command` defaults to inheriting parent stdio, which passes
/// explicit handles in `STARTUPINFO`. Those handles take precedence over the
/// new console the flag allocates, so a spawned TUI program would read from
/// the parent shell's stdin — the new console window appears but is dead to
/// keyboard input. `cmd.exe`'s `start` builtin goes through the Windows
/// shell APIs that allocate the new console AND set up its stdio correctly.
///
/// # Unix
///
/// `gui` is ignored; plain `spawn()` is used and the child inherits the
/// calling terminal. Desktop users who want a separate window should
/// configure a GUI editor (neovide, gvim, code, …) in their config — the
/// app itself handles window creation.
pub fn spawn_detached(cmd: &mut Command, gui: bool, _file_for_log: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        if gui {
            return spawn_detached_gui_windows(cmd);
        }
        spawn_detached_console_windows(cmd)
    }

    #[cfg(not(windows))]
    {
        let _ = gui;
        cmd.spawn().context("spawn failed")?;
        Ok(())
    }
}

#[cfg(windows)]
fn spawn_detached_gui_windows(cmd: &mut Command) -> Result<()> {
    use std::os::windows::process::CommandExt;

    // `creation_flags` overwrites any existing flags wholesale (std doesn't
    // expose a getter to merge with). Callers inside this crate don't set
    // creation flags before calling spawn_detached, so this is safe today.
    // If a future caller needs to preserve other flags, swap this for the
    // CreateProcessW path directly and OR them in explicitly.
    cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    cmd.spawn()
        .context("spawn detached GUI (CREATE_NO_WINDOW) failed")?;
    Ok(())
}

/// TUI / console path. Unlike the GUI path above this does NOT spawn `cmd`
/// directly; it copies its program / args / cwd / envs onto a fresh
/// `cmd.exe /c start ""` wrapper and spawns that instead, because `start`
/// is the only builtin that allocates a new console with correctly-wired
/// stdio on Windows. The original `cmd` is read-only here — callers that
/// care about `cmd` state afterwards shouldn't rely on it being mutated.
#[cfg(windows)]
fn spawn_detached_console_windows(cmd: &mut Command) -> Result<()> {
    let program = cmd.get_program().to_os_string();
    let args: Vec<OsString> = cmd.get_args().map(|s| s.to_os_string()).collect();
    let cwd = cmd.get_current_dir().map(|p| p.to_path_buf());
    let envs: Vec<(OsString, Option<OsString>)> = cmd
        .get_envs()
        .map(|(k, v)| (k.to_os_string(), v.map(|s| s.to_os_string())))
        .collect();

    let mut wrapper = Command::new("cmd");
    // `/c start "" program args...`
    // The empty "" is start's window-title slot. Without it, start would
    // consume the first quoted argument as a title when the program path
    // contains spaces.
    wrapper.arg("/c").arg("start").arg("");
    wrapper.arg(&program);
    for a in &args {
        wrapper.arg(a);
    }
    if let Some(d) = cwd {
        wrapper.current_dir(d);
    }
    for (k, v) in envs {
        match v {
            Some(v) => {
                wrapper.env(&k, v);
            }
            None => {
                wrapper.env_remove(&k);
            }
        }
    }
    wrapper.spawn().context("spawn via cmd /c start failed")?;
    Ok(())
}

#[cfg(test)]
mod login_path_tests {
    use super::{extract_marked_path, is_minimal_path};

    #[test]
    fn minimal_path_detection() {
        assert!(is_minimal_path("/usr/bin:/bin:/usr/sbin:/sbin"));
        assert!(is_minimal_path(""));
        assert!(!is_minimal_path("/usr/bin:/opt/homebrew/bin"));
    }

    #[test]
    fn extracts_path_ignoring_startup_output() {
        let out = "motd\n__TODOKE_PATH_BEGIN__/opt/homebrew/bin:/usr/bin__TODOKE_PATH_END__bye\n";
        assert_eq!(
            extract_marked_path(out).as_deref(),
            Some("/opt/homebrew/bin:/usr/bin")
        );
        assert_eq!(extract_marked_path("no markers"), None);
        assert_eq!(
            extract_marked_path("__TODOKE_PATH_BEGIN____TODOKE_PATH_END__"),
            None
        );
    }
}
