//! Per-user login registration and control-window notification icon.
use std::{error::Error, os::windows::ffi::OsStrExt};
use windows::{
    core::{PCWSTR, w},
    Win32::{
        Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, GetLastError, HANDLE, HINSTANCE, HWND, POINT, WPARAM, LPARAM},
        System::{Registry as reg, Threading::CreateMutexW, LibraryLoader::GetModuleHandleW},
        UI::{Shell as shell, WindowsAndMessaging as win},
    },
};

pub const MESSAGE: u32 = win::WM_APP + 1;
pub const TITLE: PCWSTR = w!("CatPlay - Receiver control");

pub struct Instance(HANDLE);

impl Instance {
    pub fn acquire() -> windows::core::Result<Option<Self>> {
        let handle = unsafe { CreateMutexW(None, false, w!("Local\\CatPlayReceiverControl"))? };
        let already_running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let instance = Self(handle);
        if already_running {
            if let Ok(window) = unsafe { win::FindWindowW(w!("#32770"), TITLE) } {
                show(window);
            }
            return Ok(None);
        }
        Ok(Some(instance))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        unsafe { let _ = CloseHandle(self.0); }
    }
}

pub fn show(window: HWND) {
    unsafe {
        let _ = win::ShowWindow(window, win::SW_RESTORE);
        if !win::SetForegroundWindow(window).as_bool() {
            let _ = win::FlashWindow(window, true);
        }
    }
}

fn icon(window: HWND) -> shell::NOTIFYICONDATAW {
    shell::NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<shell::NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: 1,
        ..Default::default()
    }
}

fn app_icon(small: bool) -> windows::core::Result<win::HICON> {
    unsafe {
        let module = GetModuleHandleW(None)?;
        let (cx, cy) = if small { (win::SM_CXSMICON, win::SM_CYSMICON) } else { (win::SM_CXICON, win::SM_CYICON) };
        let handle = win::LoadImageW(HINSTANCE(module.0), PCWSTR(101usize as *const u16),
            win::IMAGE_ICON, win::GetSystemMetrics(cx), win::GetSystemMetrics(cy), win::LR_SHARED)?;
        Ok(win::HICON(handle.0))
    }
}

pub fn set_window_icon(window: HWND) {
    for (small, kind) in [(true, win::ICON_SMALL), (false, win::ICON_BIG)] {
        if let Ok(icon) = app_icon(small) {
            unsafe { win::SendMessageW(window, win::WM_SETICON, WPARAM(kind as usize), LPARAM(icon.0 as isize)); }
        }
    }
}

pub fn install(window: HWND) -> bool {
    let Ok(handle) = app_icon(true).or_else(|_| unsafe { win::LoadIconW(None, win::IDI_APPLICATION) }) else {
        return false;
    };
    let mut data = icon(window);
    data.hIcon = handle;
    data.uCallbackMessage = MESSAGE;
    data.uFlags = shell::NIF_ICON | shell::NIF_MESSAGE | shell::NIF_TIP;
    set_tip(&mut data, "CatPlay Receiver");
    unsafe { shell::Shell_NotifyIconW(shell::NIM_ADD, &data).as_bool() }
}

fn set_tip(data: &mut shell::NOTIFYICONDATAW, text: &str) {
    for (target, unit) in data.szTip[..127].iter_mut().zip(text.encode_utf16()) {
        *target = unit;
    }
}

pub fn status(window: HWND, text: &str) {
    let mut data = icon(window);
    data.uFlags = shell::NIF_TIP;
    set_tip(&mut data, text);
    unsafe { let _ = shell::Shell_NotifyIconW(shell::NIM_MODIFY, &data); }
}

pub fn remove(window: HWND) {
    unsafe { let _ = shell::Shell_NotifyIconW(shell::NIM_DELETE, &icon(window)); }
}

pub fn menu(window: HWND, entries: &[(i32, bool, PCWSTR)]) -> windows::core::Result<i32> {
    struct Menu(win::HMENU);
    impl Drop for Menu {
        fn drop(&mut self) {
            unsafe { let _ = win::DestroyMenu(self.0); }
        }
    }
    unsafe {
        let menu = Menu(win::CreatePopupMenu()?);
        for &(id, enabled, label) in entries {
            let state = if enabled { win::MF_ENABLED } else { win::MF_GRAYED };
            win::AppendMenuW(menu.0, win::MF_STRING | state, id as usize, label)?;
        }
        let mut point = POINT::default();
        win::GetCursorPos(&mut point)?;
        let _ = win::SetForegroundWindow(window);
        let command = win::TrackPopupMenu(
            menu.0, win::TPM_RETURNCMD | win::TPM_RIGHTBUTTON,
            point.x, point.y, 0, window, None,
        );
        let _ = win::PostMessageW(window, win::WM_NULL, windows::Win32::Foundation::WPARAM(0), windows::Win32::Foundation::LPARAM(0));
        Ok(command.0)
    }
}

const RUN_KEY: PCWSTR = w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
const RUN_NAME: PCWSTR = w!("CatPlayReceiverControl");

fn login_command() -> Result<Vec<u16>, Box<dyn Error>> {
    let exe = std::env::current_exe()?;
    let mut command = vec![u16::from(b'"')];
    command.extend(exe.as_os_str().encode_wide());
    command.extend("\" --setup".encode_utf16());
    command.push(0);
    Ok(command)
}

fn registered_command() -> Result<Option<Vec<u16>>, Box<dyn Error>> {
    let mut data = vec![0u16; 1024];
    let mut bytes = (data.len() * 2) as u32;
    let result = unsafe {
        reg::RegGetValueW(
            reg::HKEY_CURRENT_USER, RUN_KEY, RUN_NAME, reg::RRF_RT_REG_SZ,
            None, Some(data.as_mut_ptr().cast()), Some(&mut bytes),
        )
    };
    if result == ERROR_FILE_NOT_FOUND { return Ok(None); }
    result.ok()?;
    data.truncate(bytes as usize / 2);
    Ok(Some(data))
}

pub fn login_enabled() -> Result<bool, Box<dyn Error>> {
    let expected = login_command()?;
    match registered_command()? {
        None => Ok(false),
        Some(command) if command == expected => Ok(true),
        Some(_) => Err("Login startup is registered by another CatPlay installation".into()),
    }
}

pub fn set_login_enabled(enabled: bool) -> Result<(), Box<dyn Error>> {
    struct RunKey(reg::HKEY);
    impl Drop for RunKey {
        fn drop(&mut self) {
            unsafe { let _ = reg::RegCloseKey(self.0); }
        }
    }
    if login_enabled()? == enabled { return Ok(()); }
    let mut key = RunKey(reg::HKEY::default());
    if enabled {
        unsafe {
            reg::RegCreateKeyExW(
                reg::HKEY_CURRENT_USER, RUN_KEY, 0, PCWSTR::null(), reg::REG_OPTION_NON_VOLATILE,
                reg::KEY_SET_VALUE, None, &mut key.0, None,
            ).ok()?;
        }
        let command: Vec<u8> = login_command()?.into_iter().flat_map(u16::to_le_bytes).collect();
        unsafe { reg::RegSetValueExW(key.0, RUN_NAME, 0, reg::REG_SZ, Some(&command)).ok()?; }
    } else {
        unsafe {
            reg::RegOpenKeyExW(reg::HKEY_CURRENT_USER, RUN_KEY, 0, reg::KEY_SET_VALUE, &mut key.0).ok()?;
            reg::RegDeleteValueW(key.0, RUN_NAME).ok()?;
        }
    }
    Ok(())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_starts_only_setup_and_quotes_the_executable() {
        let command = login_command().unwrap();
        assert_eq!(command.last(), Some(&0));
        let command = String::from_utf16(&command[..command.len() - 1]).unwrap();
        let (exe, args) = command.strip_prefix('"').unwrap().split_once('"').unwrap();
        assert_eq!(std::path::Path::new(exe), std::env::current_exe().unwrap());
        assert_eq!(args, " --setup");
    }
}
