use crate::config::TARGET_DESKTOP_NAME;
use crate::error::{AppError, AppResult};
use crate::platform::input::is_emergency_stopped;
use crate::platform::window::{matches_ci_substring, win_list};
use crate::types::{CancelToken, LaunchResult, WindowInfo};
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_BAD_EXE_FORMAT, ERROR_ELEVATION_REQUIRED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CREATE_NEW_CONSOLE, CREATE_NO_WINDOW, GetExitCodeProcess, PROCESS_CREATION_FLAGS,
    PROCESS_INFORMATION, STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{PCWSTR, PWSTR};

const STILL_ACTIVE_CODE: u32 = 259;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateProcessW(
        lp_application_name: PCWSTR,
        lp_command_line: PWSTR,
        lp_process_attributes: *const c_void,
        lp_thread_attributes: *const c_void,
        b_inherit_handles: i32,
        dw_creation_flags: u32,
        lp_environment: *const c_void,
        lp_current_directory: PCWSTR,
        lp_startup_info: *const STARTUPINFOW,
        lp_process_information: *mut PROCESS_INFORMATION,
    ) -> i32;
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Quotes an argument following standard Windows `CommandLineToArgvW` rules.
pub fn quote_win32_arg(arg: &str) -> String {
    if !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, ' ' | '\t' | '\n' | '\r' | '"'))
    {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        if ch == '\\' {
            backslashes += 1;
        } else if ch == '"' {
            for _ in 0..(backslashes * 2 + 1) {
                out.push('\\');
            }
            out.push('"');
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push('\\');
            }
            backslashes = 0;
            out.push(ch);
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
    out
}

pub fn build_command_line(exe: &str, args: &[String]) -> String {
    let mut parts = Vec::with_capacity(1 + args.len());
    parts.push(quote_win32_arg(exe));
    for a in args {
        parts.push(quote_win32_arg(a));
    }
    parts.join(" ")
}

fn is_url_or_protocol(target: &str) -> bool {
    let trimmed = target.trim();
    if let Some(colon) = trimmed.find(':') {
        // Drive letter like C:\... has colon at index 1.
        if colon > 1 {
            let scheme = &trimmed[..colon];
            return scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
        }
    }
    false
}

fn target_extension_lower(target: &str) -> Option<String> {
    Path::new(target.trim())
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
}

fn needs_shell_launch(target: &str) -> bool {
    if is_url_or_protocol(target) {
        return true;
    }
    let p = Path::new(target.trim());
    if p.is_dir() {
        return true;
    }
    match target_extension_lower(target).as_deref() {
        Some("exe") | Some("com") => false,
        Some(_) => true,
        None => false,
    }
}

struct OwnedProcessInfo(PROCESS_INFORMATION);

impl Drop for OwnedProcessInfo {
    fn drop(&mut self) {
        unsafe {
            if !self.0.hThread.is_invalid() {
                let _ = CloseHandle(self.0.hThread);
            }
            if !self.0.hProcess.is_invalid() {
                let _ = CloseHandle(self.0.hProcess);
            }
        }
    }
}

fn spawn_on_default_desktop(
    app_name: Option<&str>,
    cmd_line: &str,
    cwd: Option<&str>,
    creation_flags: PROCESS_CREATION_FLAGS,
) -> Result<OwnedProcessInfo, std::io::Error> {
    let mut desktop_w = to_wide_null(TARGET_DESKTOP_NAME);
    let app_w = app_name.map(to_wide_null);
    let mut cmd_w = to_wide_null(cmd_line);
    let cwd_w = cwd.filter(|s| !s.trim().is_empty()).map(to_wide_null);

    let si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        lpDesktop: PWSTR(desktop_w.as_mut_ptr()),
        dwFlags: STARTF_USESHOWWINDOW | STARTF_USESTDHANDLES,
        wShowWindow: SW_SHOWNORMAL.0 as u16,
        // Explicitly detach standard handles so console/wrapper children never inherit
        // the parent MCP server's stdin/stdout/stderr pipes.
        hStdInput: INVALID_HANDLE_VALUE,
        hStdOutput: INVALID_HANDLE_VALUE,
        hStdError: INVALID_HANDLE_VALUE,
        ..Default::default()
    };

    let mut pi = PROCESS_INFORMATION::default();
    let ok = unsafe {
        CreateProcessW(
            app_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            PWSTR(cmd_w.as_mut_ptr()),
            std::ptr::null(),
            std::ptr::null(),
            0,
            creation_flags.0,
            std::ptr::null(),
            cwd_w
                .as_ref()
                .map(|v| PCWSTR(v.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(OwnedProcessInfo(pi))
}

fn spawn_via_shell_command_on_default(
    target: &str,
    args: &[String],
    cwd: Option<&str>,
) -> AppResult<OwnedProcessInfo> {
    let ext = target_extension_lower(target);
    if ext.as_deref() == Some("ps1") {
        let mut ps_args = vec![
            "-NoProfile".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            target.to_string(),
        ];
        ps_args.extend(args.iter().cloned());
        let cmd_line = build_command_line("powershell.exe", &ps_args);
        return spawn_on_default_desktop(None, &cmd_line, cwd, CREATE_NO_WINDOW).map_err(|e| {
            AppError::win32(format!(
                "Failed to launch PowerShell script '{target}': {e}"
            ))
        });
    }

    // Use `cmd.exe /c start "" <target> <args>` inside WinSta0\Default so non-PE / shell targets
    // and elevated/AppExecutionAlias apps inherit WinSta0\Default without calling ShellExecuteExW.
    let mut cmd_parts = vec![
        "cmd.exe".to_string(),
        "/c".to_string(),
        "start".to_string(),
        "\"\"".to_string(),
        quote_win32_arg(target),
    ];
    for a in args {
        cmd_parts.push(quote_win32_arg(a));
    }
    let cmd_line = cmd_parts.join(" ");
    spawn_on_default_desktop(None, &cmd_line, cwd, CREATE_NO_WINDOW).map_err(|e| {
        AppError::win32(format!(
            "Failed to shell-launch '{target}' on WinSta0\\Default: {e}"
        ))
    })
}

fn collect_descendant_pids(root_pid: u32) -> HashSet<u32> {
    let mut pids = HashSet::new();
    if root_pid == 0 {
        return pids;
    }
    pids.insert(root_pid);

    unsafe {
        let Ok(snap) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return pids;
        };
        if snap.is_invalid() {
            return pids;
        }
        let mut children_map: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snap, &mut entry).is_ok() {
            loop {
                children_map
                    .entry(entry.th32ParentProcessID)
                    .or_default()
                    .push(entry.th32ProcessID);
                if Process32NextW(snap, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);

        let mut stack = vec![root_pid];
        while let Some(cur) = stack.pop() {
            if let Some(kids) = children_map.get(&cur) {
                for &k in kids {
                    if pids.insert(k) {
                        stack.push(k);
                    }
                }
            }
        }
    }
    pids
}

fn process_has_exited(handle: HANDLE) -> bool {
    if handle.is_invalid() {
        return false;
    }
    unsafe {
        let mut code: u32 = 0;
        if GetExitCodeProcess(handle, &mut code).is_ok() {
            return code != STILL_ACTIVE_CODE;
        }
    }
    false
}

fn find_launched_window(
    windows: &[WindowInfo],
    pid_tree: &HashSet<u32>,
    title_hint: Option<&str>,
    baseline_hwnds: &HashSet<isize>,
    spawned_exited: bool,
) -> Option<WindowInfo> {
    let clean_hint = title_hint.map(str::trim).filter(|s| !s.is_empty());

    // Priority 1: Visible top-level window with non-empty rect belonging to spawned PID or descendants.
    // When `title_hint` is provided, require a title match so transient console/splash windows
    // (e.g. PowerShell's temporary console before creating a WinForms window) are skipped.
    if let Some(w) = windows.iter().find(|w| {
        pid_tree.contains(&w.pid)
            && !w.rect.is_empty()
            && !w.minimized
            && match clean_hint {
                Some(hint) => matches_ci_substring(&w.title, Some(hint)),
                None => true,
            }
    }) {
        return Some(w.clone());
    }

    // Priority 2: Newly appeared window matching title_hint (brokered / UWP / delegated apps).
    if let Some(hint) = clean_hint {
        if let Some(w) = windows.iter().find(|w| {
            !baseline_hwnds.contains(&w.hwnd)
                && !w.rect.is_empty()
                && !w.minimized
                && matches_ci_substring(&w.title, Some(hint))
        }) {
            return Some(w.clone());
        }

        // Priority 3: If spawned process already exited (single-instance app handed off to existing window),
        // allow matching an existing baseline window with title_hint.
        if spawned_exited
            && let Some(w) = windows.iter().find(|w| {
                !w.rect.is_empty() && !w.minimized && matches_ci_substring(&w.title, Some(hint))
            })
        {
            return Some(w.clone());
        }
    }

    None
}

fn should_use_no_window_flag(target: &str, args: &[String]) -> bool {
    let exe_name = Path::new(target.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        exe_name.as_str(),
        "powershell" | "powershell.exe" | "pwsh" | "pwsh.exe"
    ) {
        let has_hidden = args.windows(2).any(|w| {
            w[0].eq_ignore_ascii_case("-WindowStyle") && w[1].eq_ignore_ascii_case("Hidden")
        }) || args
            .iter()
            .any(|a| a.to_ascii_lowercase().contains("-windowstyle hidden"));
        if has_hidden {
            return true;
        }
    }
    false
}

pub fn app_launch(
    target: &str,
    args: Option<&[String]>,
    cwd: Option<&str>,
    wait_window: bool,
    title_hint: Option<&str>,
    timeout_ms: u64,
) -> AppResult<LaunchResult> {
    app_launch_with_cancel(
        target,
        args,
        cwd,
        wait_window,
        title_hint,
        timeout_ms,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn app_launch_with_cancel(
    target: &str,
    args: Option<&[String]>,
    cwd: Option<&str>,
    wait_window: bool,
    title_hint: Option<&str>,
    timeout_ms: u64,
    deadline: Option<Instant>,
    cancel: Option<&CancelToken>,
) -> AppResult<LaunchResult> {
    if cancel.is_some_and(CancelToken::is_esc_cancelled) || is_emergency_stopped() {
        return Err(AppError::emergency_stop());
    }
    if cancel.is_some_and(CancelToken::is_client_cancelled) {
        return Err(AppError::new("cancelled", "app_launch cancelled by client"));
    }
    let trimmed = target.trim();
    if trimmed.is_empty() {
        return Err(AppError::invalid_arg("app_launch target cannot be empty"));
    }
    let arg_slice = args.unwrap_or(&[]);

    // Snapshot baseline matching windows if title_hint is provided so brokered launches
    // prefer newly spawned windows over pre-existing ones.
    let baseline_hwnds: HashSet<isize> = if wait_window && title_hint.is_some() {
        win_list(title_hint, None, None, true)
            .unwrap_or_default()
            .into_iter()
            .map(|w| w.hwnd)
            .collect()
    } else {
        HashSet::new()
    };

    let proc_info = if needs_shell_launch(trimmed) {
        spawn_via_shell_command_on_default(trimmed, arg_slice, cwd)?
    } else {
        let cmd_line = build_command_line(trimmed, arg_slice);
        let flags = if should_use_no_window_flag(trimmed, arg_slice) {
            CREATE_NO_WINDOW
        } else {
            CREATE_NEW_CONSOLE
        };
        match spawn_on_default_desktop(None, &cmd_line, cwd, flags) {
            Ok(pi) => pi,
            Err(err) => {
                let code = err.raw_os_error().unwrap_or(0) as u32;
                // Fall back to cmd.exe /c start "" on WinSta0\Default for elevation/non-PE/alias/shell targets.
                let is_fallback_code = code == ERROR_ELEVATION_REQUIRED.0
                    || code == ERROR_BAD_EXE_FORMAT.0
                    || code == 2 /* ERROR_FILE_NOT_FOUND */
                    || code == 3 /* ERROR_PATH_NOT_FOUND */
                    || code == 5 /* ERROR_ACCESS_DENIED */
                    || code == 50 /* ERROR_NOT_SUPPORTED */;
                if is_fallback_code {
                    spawn_via_shell_command_on_default(trimmed, arg_slice, cwd)?
                } else {
                    return Err(AppError::win32(format!(
                        "CreateProcessW failed for '{trimmed}': {err}"
                    )));
                }
            }
        }
    };

    let spawned_pid = proc_info.0.dwProcessId;

    if !wait_window {
        return Ok(LaunchResult {
            ok: true,
            pid: spawned_pid,
            hwnd: None,
            hwnd_hex: None,
            title: String::new(),
            rect: None,
            desktop: TARGET_DESKTOP_NAME.to_string(),
        });
    }

    let wait_budget = Duration::from_millis(timeout_ms.clamp(100, 300_000));
    let mut effective_deadline = Instant::now() + wait_budget;
    if let Some(req_dl) = deadline {
        effective_deadline = effective_deadline.min(req_dl);
    }
    loop {
        crate::platform::overlay::poll_esc_if_active();
        if cancel.is_some_and(CancelToken::is_esc_cancelled) || is_emergency_stopped() {
            return Err(AppError::emergency_stop());
        }
        if cancel.is_some_and(CancelToken::is_client_cancelled) {
            return Err(AppError::new("cancelled", "app_launch cancelled by client"));
        }
        let pid_tree = collect_descendant_pids(spawned_pid);
        let exited = process_has_exited(proc_info.0.hProcess);
        let visible_windows = win_list(None, None, None, true)?;
        if let Some(win) = find_launched_window(
            &visible_windows,
            &pid_tree,
            title_hint,
            &baseline_hwnds,
            exited,
        ) {
            return Ok(LaunchResult {
                ok: true,
                pid: win.pid,
                hwnd: Some(win.hwnd),
                hwnd_hex: Some(win.hwnd_hex),
                title: win.title,
                rect: Some(win.rect),
                desktop: TARGET_DESKTOP_NAME.to_string(),
            });
        }

        let now = Instant::now();
        if now >= effective_deadline {
            return Err(AppError::timeout(format!(
                "Timed out after {}ms waiting for visible window on WinSta0\\Default for '{}' (pid {})",
                timeout_ms, trimmed, spawned_pid
            )));
        }
        let rem = effective_deadline.saturating_duration_since(now);
        std::thread::sleep(rem.min(Duration::from_millis(25)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Rect, format_hwnd};

    #[test]
    fn command_line_quoting_handles_spaces_and_quotes() {
        assert_eq!(quote_win32_arg("notepad.exe"), "notepad.exe");
        assert_eq!(
            quote_win32_arg("C:\\Program Files\\VendorApp\\app.exe"),
            "\"C:\\Program Files\\VendorApp\\app.exe\""
        );
        assert_eq!(quote_win32_arg("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_win32_arg(""), "\"\"");
        assert_eq!(
            build_command_line("app.exe", &["--file".into(), "my scene.ma".into()]),
            "app.exe --file \"my scene.ma\""
        );
    }

    #[test]
    fn shell_launch_detection_distinguishes_exe_from_scripts_and_urls() {
        assert!(!needs_shell_launch("notepad.exe"));
        assert!(!needs_shell_launch(
            "C:\\Program Files\\SampleSuite\\bin\\app.exe"
        ));
        assert!(!needs_shell_launch("notepad"));
        assert!(needs_shell_launch("setup.bat"));
        assert!(needs_shell_launch("run.cmd"));
        assert!(needs_shell_launch("script.ps1"));
        assert!(needs_shell_launch("https://example.com"));
        assert!(needs_shell_launch("ms-settings:display"));
    }

    #[test]
    fn window_matching_prefers_pid_then_new_title_hint() {
        let w_old = WindowInfo {
            hwnd: 0x100,
            hwnd_hex: format_hwnd(0x100),
            pid: 50,
            tid: 1,
            title: "Notepad".into(),
            class_name: "Notepad".into(),
            process_name: "notepad.exe".into(),
            rect: Rect::new(0, 0, 500, 400),
            client_rect: Rect::new(0, 0, 500, 400),
            extended_bounds: Rect::new(0, 0, 500, 400),
            dpi: 96,
            visible: true,
            minimized: false,
            maximized: false,
            cloaked: false,
            foreground: false,
            occluded: None,
            blocker_hwnd: None,
            blocker_title: None,
            elevated: None,
            owner_hwnd: None,
        };
        let mut w_new = w_old.clone();
        w_new.hwnd = 0x200;
        w_new.hwnd_hex = format_hwnd(0x200);
        w_new.pid = 999;

        let baseline: HashSet<isize> = [0x100].into_iter().collect();
        let pid_tree: HashSet<u32> = [1234].into_iter().collect();
        let picked = find_launched_window(
            &[w_old.clone(), w_new.clone()],
            &pid_tree,
            Some("Notepad"),
            &baseline,
            false,
        )
        .unwrap();
        assert_eq!(picked.hwnd, 0x200);

        // If spawned exited without opening new window, falls back to baseline title_hint match.
        let picked_existing =
            find_launched_window(&[w_old], &pid_tree, Some("Notepad"), &baseline, true).unwrap();
        assert_eq!(picked_existing.hwnd, 0x100);
    }

    #[test]
    fn window_matching_skips_transient_console_when_title_hint_given() {
        let mut transient_console = WindowInfo {
            hwnd: 0x300,
            hwnd_hex: format_hwnd(0x300),
            pid: 7777,
            tid: 1,
            title: "Windows PowerShell".into(),
            class_name: "ConsoleWindowClass".into(),
            process_name: "powershell.exe".into(),
            rect: Rect::new(0, 0, 800, 600),
            client_rect: Rect::new(0, 0, 800, 600),
            extended_bounds: Rect::new(0, 0, 800, 600),
            dpi: 96,
            visible: true,
            minimized: false,
            maximized: false,
            cloaked: false,
            foreground: false,
            occluded: None,
            blocker_hwnd: None,
            blocker_title: None,
            elevated: None,
            owner_hwnd: None,
        };
        let mut target_gui = transient_console.clone();
        target_gui.hwnd = 0x400;
        target_gui.hwnd_hex = format_hwnd(0x400);
        target_gui.title = "AGY_SAFE_TEST_WINDOW".into();
        target_gui.class_name = "WindowsForms10.Window.8.app.0".into();

        let pid_tree: HashSet<u32> = [7777].into_iter().collect();
        let baseline = HashSet::new();

        // While only transient console exists, do not return it when title_hint demands target GUI.
        assert!(
            find_launched_window(
                &[transient_console.clone()],
                &pid_tree,
                Some("AGY_SAFE_TEST_WINDOW"),
                &baseline,
                false,
            )
            .is_none()
        );

        // Once target GUI window appears in same PID, return it instead of the console window.
        let picked = find_launched_window(
            &[transient_console.clone(), target_gui.clone()],
            &pid_tree,
            Some("AGY_SAFE_TEST_WINDOW"),
            &baseline,
            false,
        )
        .unwrap();
        assert_eq!(picked.hwnd, 0x400);

        // Without title_hint, Priority 1 still matches the spawned PID's window.
        transient_console.pid = 7777;
        let picked_no_hint =
            find_launched_window(&[transient_console], &pid_tree, None, &baseline, false).unwrap();
        assert_eq!(picked_no_hint.hwnd, 0x300);

        assert!(should_use_no_window_flag(
            "powershell.exe",
            &["-WindowStyle".into(), "Hidden".into()]
        ));
        assert!(!should_use_no_window_flag("notepad.exe", &[]));
    }

    #[test]
    fn app_launch_does_not_leak_child_stdout_to_parent_pipe() {
        use std::process::{Command, Stdio};
        use windows::Win32::System::Threading::{
            OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
        };

        if std::env::var_os("AGY_LAUNCHER_PIPE_CHILD").is_some() {
            let cmd_res = app_launch(
                "cmd.exe",
                Some(&["/c".to_string(), "echo NOISY_CHILD_STDOUT".to_string()]),
                None,
                false,
                None,
                2000,
            )
            .expect("cmd.exe app_launch should succeed");

            let ps_res = app_launch(
                "powershell.exe",
                Some(&[
                    "-NoProfile".to_string(),
                    "-Command".to_string(),
                    "Write-Output NOISY_PS_STDOUT".to_string(),
                ]),
                None,
                false,
                None,
                5000,
            )
            .expect("powershell.exe app_launch should succeed");

            for pid in [cmd_res.pid, ps_res.pid] {
                unsafe {
                    if let Ok(h) = OpenProcess(PROCESS_SYNCHRONIZE, false, pid) {
                        let _ = WaitForSingleObject(h, 5000);
                        let _ = CloseHandle(h);
                    }
                }
            }
            return;
        }

        let exe = std::env::current_exe().expect("current_exe should resolve");
        let output = Command::new(exe)
            .arg("--exact")
            .arg("platform::launcher::tests::app_launch_does_not_leak_child_stdout_to_parent_pipe")
            .env("AGY_LAUNCHER_PIPE_CHILD", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("isolated pipe test subprocess should execute");

        assert!(
            output.status.success(),
            "isolated pipe test subprocess failed: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout_str = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout_str.contains("NOISY_CHILD_STDOUT"),
            "cmd.exe stdout leaked into parent pipe: {stdout_str}"
        );
        assert!(
            !stdout_str.contains("NOISY_PS_STDOUT"),
            "powershell.exe stdout leaked into parent pipe: {stdout_str}"
        );
    }
}
