//! Windows installer for `everyrust`.
//!
//! Installs `everyrust-gui.exe` to `C:\Program Files\EveryRust\everyrust-gui.exe`
//! and creates a Start Menu shortcut at
//! `C:\ProgramData\Microsoft\Windows\Start Menu\Programs\EveryRust.lnk`.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    if let Err(error) = windows::run() {
        windows::show_error(&format!("Installation failed:\n\n{error:#}"));
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("everyrust-installer is only supported on Windows.");
    std::process::exit(1);
}

#[cfg(windows)]
mod windows {
    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use anyhow::{bail, Context, Result};

    const APP_NAME: &str = "EveryRust";
    const VERSION: &str = env!("CARGO_PKG_VERSION");

    fn install_dir() -> PathBuf {
        let base = std::env::var_os("ProgramFiles")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
        base.join(APP_NAME)
    }

    fn shortcut_path() -> PathBuf {
        let base = std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"));
        base.join(r"Microsoft\Windows\Start Menu\Programs")
            .join(format!("{APP_NAME}.lnk"))
    }

    #[cfg(has_embedded_payload)]
    fn payload_bytes() -> Result<&'static [u8]> {
        Ok(include_bytes!(env!("EVERYRUST_INSTALLER_PAYLOAD")))
    }

    #[cfg(not(has_embedded_payload))]
    fn payload_bytes() -> Result<&'static [u8]> {
        bail!("installer was built without EVERYRUST_INSTALLER_PAYLOAD")
    }

    pub fn run() -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let silent = args
            .iter()
            .any(|arg| arg.eq_ignore_ascii_case("/S") || arg.eq_ignore_ascii_case("--silent"));
        let uninstall = args
            .iter()
            .any(|arg| arg.eq_ignore_ascii_case("--uninstall"));

        if !is_elevated() {
            if relaunch_as_admin(&args) {
                return Ok(());
            }
            bail!("Administrator privileges are required to install into Program Files.");
        }

        if uninstall {
            return run_uninstall(silent);
        }

        let dir = install_dir();
        let exe_path = dir.join("everyrust-gui.exe");
        let lnk_path = shortcut_path();

        if !silent {
            let prompt = format!(
                "Install {APP_NAME} {VERSION}?\n\n\
                 Install folder:\n{}\n\n\
                 Start Menu shortcut:\n{}",
                dir.display(),
                lnk_path.display()
            );
            if !ask_ok_cancel(&prompt) {
                return Ok(());
            }
        }

        let bytes = payload_bytes()?;
        std::fs::create_dir_all(&dir)
            .with_context(|| format!("cannot create {}", dir.display()))?;

        let tmp_path = dir.join("everyrust-gui.exe.tmp");
        std::fs::write(&tmp_path, bytes)
            .with_context(|| format!("cannot write {}", tmp_path.display()))?;
        if let Err(error) = std::fs::rename(&tmp_path, &exe_path) {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(error).with_context(|| {
                format!(
                    "cannot replace {} (close {APP_NAME} if it is running and try again)",
                    exe_path.display()
                )
            });
        }

        if let Some(parent) = lnk_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("cannot create {}", parent.display()))?;
        }
        create_shortcut(
            &lnk_path,
            &exe_path,
            &dir,
            "Fast local file search for Windows",
        )
        .with_context(|| format!("cannot create shortcut {}", lnk_path.display()))?;

        if !silent {
            let done = format!("{APP_NAME} {VERSION} has been installed.\n\nLaunch {APP_NAME} now?");
            if ask_yes_no(&done) {
                let _ = std::process::Command::new(&exe_path).spawn();
            }
        }
        Ok(())
    }

    fn run_uninstall(silent: bool) -> Result<()> {
        let dir = install_dir();
        let exe_path = dir.join("everyrust-gui.exe");
        let lnk_path = shortcut_path();

        if !silent && !ask_ok_cancel(&format!("Uninstall {APP_NAME}?")) {
            return Ok(());
        }
        if lnk_path.exists() {
            std::fs::remove_file(&lnk_path)
                .with_context(|| format!("cannot remove {}", lnk_path.display()))?;
        }
        if exe_path.exists() {
            std::fs::remove_file(&exe_path)
                .with_context(|| format!("cannot remove {}", exe_path.display()))?;
        }
        let _ = std::fs::remove_dir(&dir);
        if !silent {
            show_info(&format!("{APP_NAME} has been uninstalled."));
        }
        Ok(())
    }

    fn to_wide_null(text: &std::ffi::OsStr) -> Result<Vec<u16>> {
        let mut wide: Vec<u16> = text.encode_wide().collect();
        if wide.contains(&0) {
            bail!("unexpected NUL character in path");
        }
        wide.push(0);
        Ok(wide)
    }

    fn str_to_wide_null(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(crate) fn create_shortcut(
        shortcut: &Path,
        target: &Path,
        working_dir: &Path,
        description: &str,
    ) -> Result<()> {
        use windows_sys::core::GUID;
        use windows_sys::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };

        const CLSID_SHELL_LINK: GUID = GUID::from_u128(0x0002_1401_0000_0000_C000_0000_0000_0046);
        const IID_ISHELL_LINK_W: GUID = GUID::from_u128(0x0002_14F9_0000_0000_C000_0000_0000_0046);
        const IID_IPERSIST_FILE: GUID = GUID::from_u128(0x0000_010B_0000_0000_C000_0000_0000_0046);

        #[repr(C)]
        struct IUnknownVtbl {
            query_interface:
                unsafe extern "system" fn(*mut c_void, *const GUID, *mut *mut c_void) -> i32,
            add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
            release: unsafe extern "system" fn(*mut c_void) -> u32,
        }

        #[repr(C)]
        struct IShellLinkWVtbl {
            base: IUnknownVtbl,
            get_path: *const c_void,
            get_id_list: *const c_void,
            set_id_list: *const c_void,
            get_description: *const c_void,
            set_description: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
            get_working_directory: *const c_void,
            set_working_directory: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
            get_arguments: *const c_void,
            set_arguments: *const c_void,
            get_hotkey: *const c_void,
            set_hotkey: *const c_void,
            get_show_cmd: *const c_void,
            set_show_cmd: *const c_void,
            get_icon_location: *const c_void,
            set_icon_location: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
            set_relative_path: *const c_void,
            resolve: *const c_void,
            set_path: unsafe extern "system" fn(*mut c_void, *const u16) -> i32,
        }

        #[repr(C)]
        struct IPersistFileVtbl {
            base: IUnknownVtbl,
            get_class_id: *const c_void,
            is_dirty: *const c_void,
            load: *const c_void,
            save: unsafe extern "system" fn(*mut c_void, *const u16, i32) -> i32,
        }

        let target_w = to_wide_null(target.as_os_str())?;
        let work_w = to_wide_null(working_dir.as_os_str())?;
        let shortcut_w = to_wide_null(shortcut.as_os_str())?;
        let desc_w = str_to_wide_null(description);

        // SAFETY: COM is initialized on this thread and all interface pointers are checked
        // for non-null/HRESULT success and released before `CoUninitialize`.
        unsafe {
            let hr = CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32);
            let need_uninit = hr >= 0;

            let mut link_ptr: *mut c_void = std::ptr::null_mut();
            let hr = CoCreateInstance(
                &CLSID_SHELL_LINK,
                std::ptr::null_mut(),
                CLSCTX_INPROC_SERVER,
                &IID_ISHELL_LINK_W,
                &mut link_ptr,
            );
            if hr < 0 || link_ptr.is_null() {
                if need_uninit {
                    CoUninitialize();
                }
                bail!("CoCreateInstance(IShellLinkW) failed: {hr:#x}");
            }

            let link_vtbl = &**(link_ptr as *const *const IShellLinkWVtbl);
            let result = (|| -> Result<()> {
                let hr = (link_vtbl.set_path)(link_ptr, target_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetPath failed: {hr:#x}");
                let hr = (link_vtbl.set_working_directory)(link_ptr, work_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetWorkingDirectory failed: {hr:#x}");
                let hr = (link_vtbl.set_description)(link_ptr, desc_w.as_ptr());
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetDescription failed: {hr:#x}");
                let hr = (link_vtbl.set_icon_location)(link_ptr, target_w.as_ptr(), 0);
                anyhow::ensure!(hr >= 0, "IShellLinkW::SetIconLocation failed: {hr:#x}");

                let mut file_ptr: *mut c_void = std::ptr::null_mut();
                let hr = (link_vtbl.base.query_interface)(
                    link_ptr,
                    &IID_IPERSIST_FILE,
                    &mut file_ptr,
                );
                anyhow::ensure!(
                    hr >= 0 && !file_ptr.is_null(),
                    "QueryInterface(IPersistFile) failed: {hr:#x}"
                );
                let file_vtbl = &**(file_ptr as *const *const IPersistFileVtbl);
                let save_hr = (file_vtbl.save)(file_ptr, shortcut_w.as_ptr(), 1);
                (file_vtbl.base.release)(file_ptr);
                anyhow::ensure!(save_hr >= 0, "IPersistFile::Save failed: {save_hr:#x}");
                Ok(())
            })();

            (link_vtbl.base.release)(link_ptr);
            if need_uninit {
                CoUninitialize();
            }
            result
        }
    }

    fn is_elevated() -> bool {
        #[link(name = "shell32")]
        extern "system" {
            fn IsUserAnAdmin() -> i32;
        }
        // SAFETY: `IsUserAnAdmin` takes no parameters and returns a BOOL.
        unsafe { IsUserAnAdmin() != 0 }
    }

    fn relaunch_as_admin(arguments: &[String]) -> bool {
        #[link(name = "shell32")]
        extern "system" {
            fn ShellExecuteW(
                hwnd: isize,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        const SW_SHOWNORMAL: i32 = 1;

        let Ok(executable) = std::env::current_exe() else {
            return false;
        };
        let Ok(file) = to_wide_null(executable.as_os_str()) else {
            return false;
        };
        let params_text = arguments
            .iter()
            .map(|arg| quote_windows_argument(arg))
            .collect::<Vec<_>>()
            .join(" ");
        let operation = str_to_wide_null("runas");
        let params = str_to_wide_null(&params_text);
        // SAFETY: `operation`, `file`, and `params` are valid NUL-terminated UTF-16 buffers.
        let result = unsafe {
            ShellExecuteW(
                0,
                operation.as_ptr(),
                file.as_ptr(),
                params.as_ptr(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        result > 32
    }

    fn quote_windows_argument(argument: &str) -> String {
        if !argument.is_empty() && !argument.contains([' ', '\t', '\n', '\u{b}', '"']) {
            return argument.to_owned();
        }
        let mut quoted = String::with_capacity(argument.len() + 2);
        quoted.push('"');
        let mut backslashes = 0;
        for ch in argument.chars() {
            match ch {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes * 2 + 1));
                    quoted.push('"');
                    backslashes = 0;
                }
                _ => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes));
                    quoted.push(ch);
                    backslashes = 0;
                }
            }
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes * 2));
        quoted.push('"');
        quoted
    }

    fn message_box(text: &str, flags: u32) -> i32 {
        #[link(name = "user32")]
        extern "system" {
            fn MessageBoxW(hwnd: isize, text: *const u16, caption: *const u16, flags: u32) -> i32;
        }
        let text_w = str_to_wide_null(text);
        let title_w = str_to_wide_null(&format!("{APP_NAME} {VERSION} Setup"));
        // SAFETY: `text_w` and `title_w` are valid NUL-terminated UTF-16 strings.
        unsafe { MessageBoxW(0, text_w.as_ptr(), title_w.as_ptr(), flags) }
    }

    fn ask_ok_cancel(text: &str) -> bool {
        const MB_OKCANCEL: u32 = 0x1;
        const MB_ICONINFORMATION: u32 = 0x40;
        const IDOK: i32 = 1;
        message_box(text, MB_OKCANCEL | MB_ICONINFORMATION) == IDOK
    }

    fn ask_yes_no(text: &str) -> bool {
        const MB_YESNO: u32 = 0x4;
        const MB_ICONINFORMATION: u32 = 0x40;
        const IDYES: i32 = 6;
        message_box(text, MB_YESNO | MB_ICONINFORMATION) == IDYES
    }

    fn show_info(text: &str) {
        const MB_OK: u32 = 0x0;
        const MB_ICONINFORMATION: u32 = 0x40;
        message_box(text, MB_OK | MB_ICONINFORMATION);
    }

    pub fn show_error(text: &str) {
        const MB_OK: u32 = 0x0;
        const MB_ICONERROR: u32 = 0x10;
        message_box(text, MB_OK | MB_ICONERROR);
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::windows::create_shortcut;

    #[test]
    fn creates_valid_shell_link_file() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("everyrust-gui.exe");
        std::fs::write(&target, b"stub").unwrap();
        let shortcut = dir.path().join("EveryRust.lnk");

        create_shortcut(&shortcut, &target, dir.path(), "Fast local file search").unwrap();

        let bytes = std::fs::read(&shortcut).unwrap();
        assert!(bytes.len() > 76);
        assert_eq!(&bytes[0..4], &[0x4C, 0x00, 0x00, 0x00]);
    }
}
