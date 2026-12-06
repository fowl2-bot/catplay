//! Windows launch helpers: console attachment for CLI modes and no-console
//! stdio routing for GUI mode. Must run before any println!/eprintln! so a
//! windows-subsystem binary never panics on invalid standard handles.
//!
//! Design note (windows_subsystem = "windows"):
//! The binary uses the GUI subsystem to prevent a blank console flash on
//! double-click/GUI launch (slice 1 goal). Tradeoff: cmd.exe does not wait for
//! GUI-subsystem processes, so `catplay-windows-receiver --check-existing-lan ...`
//! may return to the prompt before exit. PowerShell `&` / `Start-Process -Wait`
//! and `cmd.exe /c start /wait /b ...` preserve waiting/exit-code capture for
//! scripted calls. When stdout/stderr are already redirected (pipes/files), we
//! keep those handles and do not attach a console, preserving redirection and
//! exit status. AttachConsole is best-effort for interactive CLI use.
#[cfg(windows)]
pub fn init_console(gui: bool) {
    use std::fs::OpenOptions;
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Console::{ATTACH_PARENT_PROCESS, AllocConsole, AttachConsole, GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};

    unsafe {
        if gui {
            // Route stray prints to NUL; never panic on a missing console.
            if let Ok(nul) = OpenOptions::new().read(true).write(true).open("NUL") {
                let handle = HANDLE(nul.as_raw_handle() as _);
                let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
                let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
                let _ = SetStdHandle(STD_INPUT_HANDLE, handle);
                std::mem::forget(nul);
            }
            return;
        }

        // If stdio was already redirected (e.g. GUI-spawned supervisor with
        // piped stdout/stderr), keep it. Attaching a console would steal output.
        let out = GetStdHandle(STD_OUTPUT_HANDLE).unwrap_or(INVALID_HANDLE_VALUE);
        let err = GetStdHandle(STD_ERROR_HANDLE).unwrap_or(INVALID_HANDLE_VALUE);
        let has_out = !out.is_invalid() && out.0 as isize != 0;
        let has_err = !err.is_invalid() && err.0 as isize != 0;
        if has_out || has_err {
            return;
        }

        // CLI/headless: prefer the parent terminal; fall back to a new console.
        if AttachConsole(ATTACH_PARENT_PROCESS).is_err() {
            let _ = AllocConsole();
        }
        // Reopen standard handles from the console. Use CONOUT$/CONIN$ so this
        // works even when inherited handles were invalid.
        if let Ok(out) = OpenOptions::new().read(true).write(true).open("CONOUT$") {
            let handle = HANDLE(out.as_raw_handle() as _);
            let _ = SetStdHandle(STD_OUTPUT_HANDLE, handle);
            let _ = SetStdHandle(STD_ERROR_HANDLE, handle);
            std::mem::forget(out);
        } else {
            // Last resort: keep whatever handle exists; never panic here.
            let current = GetStdHandle(STD_OUTPUT_HANDLE).unwrap_or(INVALID_HANDLE_VALUE);
            let _ = SetStdHandle(STD_ERROR_HANDLE, current);
        }
        if let Ok(input) = OpenOptions::new().read(true).open("CONIN$") {
            let handle = HANDLE(input.as_raw_handle() as _);
            let _ = SetStdHandle(STD_INPUT_HANDLE, handle);
            std::mem::forget(input);
        }
    }
}

#[cfg(not(windows))]
pub fn init_console(_gui: bool) {}

/// Creation flags for child processes that must never allocate/show a console.
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x08000000;

#[cfg(windows)]
pub fn show_error(title: &str, message: &str) {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MB_OK, MessageBoxW};
    let title: Vec<u16> = std::ffi::OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let message: Vec<u16> = std::ffi::OsStr::new(message).encode_wide().chain(Some(0)).collect();
    unsafe {
        let _ = MessageBoxW(HWND::default(), PCWSTR(message.as_ptr()), PCWSTR(title.as_ptr()), MB_OK | MB_ICONERROR);
    }
}

#[cfg(not(windows))]
pub fn show_error(_title: &str, _message: &str) {}
