use anyhow::Result;
use std::path::{Path, PathBuf};

/// Open the native OS folder selection dialog so users can pick a local project
/// folder with a single click (just like VS Code / Codex / Antigravity).
///
/// Returns:
/// - `Ok(Some(path))` if the user selected a folder
/// - `Ok(None)` if the user cancelled the dialog
/// - `Err(_)` if no native GUI dialog is available in the current environment
pub fn pick_folder(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    pick_folder_impl(initial_dir)
}

#[cfg(windows)]
fn pick_folder_impl(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    use anyhow::anyhow;
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    type HResult = i32;
    type Hwnd = *mut c_void;

    const COINIT_APARTMENTTHREADED: u32 = 0x2;
    const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
    const CLSCTX_INPROC_SERVER: u32 = 0x1;
    const FOS_PICKFOLDERS: u32 = 0x0000_0020;
    const FOS_FORCEFILESYSTEM: u32 = 0x0000_0040;
    const FOS_PATHMUSTEXIST: u32 = 0x0000_0800;
    const SIGDN_FILESYSPATH: u32 = 0x8005_8000;
    const HRESULT_CANCELLED: HResult = 0x8007_04C7_u32 as i32;
    const RPC_E_CHANGED_MODE: HResult = 0x8001_0106_u32 as i32;

    const CLSID_FILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xDC1C_5A9C,
        data2: 0xE88A,
        data3: 0x4DDE,
        data4: [0xA5, 0xA1, 0x60, 0xF8, 0x2A, 0x20, 0xAE, 0xF7],
    };

    const IID_IFILE_OPEN_DIALOG: Guid = Guid {
        data1: 0xD57C_7288,
        data2: 0xD4AD,
        data3: 0x4768,
        data4: [0xBE, 0x02, 0x9D, 0x96, 0x95, 0x32, 0xD9, 0x60],
    };

    const IID_ISHELL_ITEM: Guid = Guid {
        data1: 0x4382_6D1E,
        data2: 0xE718,
        data3: 0x42EE,
        data4: [0xBC, 0x55, 0xA1, 0xE2, 0x61, 0xC3, 0x7B, 0xFE],
    };

    #[link(name = "ole32")]
    extern "system" {
        fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> HResult;
        fn CoUninitialize();
        fn CoCreateInstance(
            rclsid: *const Guid,
            p_unk_outer: *mut c_void,
            dw_cls_context: u32,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult;
        fn CoTaskMemFree(pv: *mut c_void);
    }

    #[link(name = "shell32")]
    extern "system" {
        fn SHCreateItemFromParsingName(
            psz_path: *const u16,
            pbc: *mut c_void,
            riid: *const Guid,
            ppv: *mut *mut c_void,
        ) -> HResult;
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetForegroundWindow() -> Hwnd;
    }

    #[repr(C)]
    struct ComObject {
        vtable: *const *const c_void,
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }

    struct ComPtr(*mut ComObject);
    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    let release: extern "system" fn(*mut ComObject) -> u32 =
                        std::mem::transmute(*(*self.0).vtable.add(2));
                    release(self.0);
                }
            }
        }
    }

    fn to_wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe {
        let hr_init = CoInitializeEx(
            ptr::null_mut(),
            COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
        );
        if hr_init < 0 && hr_init != RPC_E_CHANGED_MODE {
            return Err(anyhow!("CoInitializeEx failed: 0x{:08x}", hr_init as u32));
        }
        let _com_guard = ComGuard(hr_init >= 0);

        let mut raw_dialog: *mut c_void = ptr::null_mut();
        let hr_create = CoCreateInstance(
            &CLSID_FILE_OPEN_DIALOG,
            ptr::null_mut(),
            CLSCTX_INPROC_SERVER,
            &IID_IFILE_OPEN_DIALOG,
            &mut raw_dialog,
        );
        if hr_create < 0 || raw_dialog.is_null() {
            return Err(anyhow!(
                "CoCreateInstance(FileOpenDialog) failed: 0x{:08x}",
                hr_create as u32
            ));
        }
        let dialog = ComPtr(raw_dialog as *mut ComObject);
        let vtbl = (*dialog.0).vtable;

        // IFileDialog::GetOptions (slot 10) & SetOptions (slot 9)
        let get_options: extern "system" fn(*mut ComObject, *mut u32) -> HResult =
            std::mem::transmute(*vtbl.add(10));
        let set_options: extern "system" fn(*mut ComObject, u32) -> HResult =
            std::mem::transmute(*vtbl.add(9));
        let mut opts: u32 = 0;
        let _ = get_options(dialog.0, &mut opts);
        let hr_opts = set_options(
            dialog.0,
            opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST,
        );
        if hr_opts < 0 {
            return Err(anyhow!(
                "IFileDialog::SetOptions failed: 0x{:08x}",
                hr_opts as u32
            ));
        }

        // IFileDialog::SetTitle (slot 17) & SetOkButtonLabel (slot 18)
        let set_title: extern "system" fn(*mut ComObject, *const u16) -> HResult =
            std::mem::transmute(*vtbl.add(17));
        let title_w = to_wide_null(OsStr::new("选择项目文件夹"));
        let _ = set_title(dialog.0, title_w.as_ptr());

        let set_ok: extern "system" fn(*mut ComObject, *const u16) -> HResult =
            std::mem::transmute(*vtbl.add(18));
        let ok_w = to_wide_null(OsStr::new("选择文件夹"));
        let _ = set_ok(dialog.0, ok_w.as_ptr());

        // IFileDialog::SetFolder (slot 12) when an initial directory is available
        if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
            let raw = dir.to_string_lossy();
            let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
            let path_w = to_wide_null(OsStr::new(clean));
            let mut raw_item: *mut c_void = ptr::null_mut();
            let hr_item = SHCreateItemFromParsingName(
                path_w.as_ptr(),
                ptr::null_mut(),
                &IID_ISHELL_ITEM,
                &mut raw_item,
            );
            if hr_item >= 0 && !raw_item.is_null() {
                let folder_item = ComPtr(raw_item as *mut ComObject);
                let set_folder: extern "system" fn(*mut ComObject, *mut ComObject) -> HResult =
                    std::mem::transmute(*vtbl.add(12));
                let _ = set_folder(dialog.0, folder_item.0);
            }
        }

        // IModalWindow::Show (slot 3) anchored to the active browser window
        let show: extern "system" fn(*mut ComObject, Hwnd) -> HResult =
            std::mem::transmute(*vtbl.add(3));
        let owner = GetForegroundWindow();
        let hr_show = show(dialog.0, owner);
        if hr_show == HRESULT_CANCELLED {
            return Ok(None);
        }
        if hr_show < 0 {
            return Err(anyhow!(
                "IFileDialog::Show failed: 0x{:08x}",
                hr_show as u32
            ));
        }

        // IFileDialog::GetResult (slot 20)
        let get_result: extern "system" fn(*mut ComObject, *mut *mut ComObject) -> HResult =
            std::mem::transmute(*vtbl.add(20));
        let mut raw_result: *mut ComObject = ptr::null_mut();
        let hr_res = get_result(dialog.0, &mut raw_result);
        if hr_res < 0 || raw_result.is_null() {
            return Err(anyhow!(
                "IFileDialog::GetResult failed: 0x{:08x}",
                hr_res as u32
            ));
        }
        let item = ComPtr(raw_result);

        // IShellItem::GetDisplayName (slot 5)
        let get_display_name: extern "system" fn(*mut ComObject, u32, *mut *mut u16) -> HResult =
            std::mem::transmute(*(*item.0).vtable.add(5));
        let mut psz_path: *mut u16 = ptr::null_mut();
        let hr_name = get_display_name(item.0, SIGDN_FILESYSPATH, &mut psz_path);
        if hr_name < 0 || psz_path.is_null() {
            return Err(anyhow!(
                "IShellItem::GetDisplayName failed: 0x{:08x}",
                hr_name as u32
            ));
        }

        let mut len = 0usize;
        while *psz_path.add(len) != 0 {
            len += 1;
        }
        let slice = std::slice::from_raw_parts(psz_path, len);
        let path_str = String::from_utf16_lossy(slice);
        CoTaskMemFree(psz_path as *mut c_void);

        if path_str.trim().is_empty() {
            Ok(None)
        } else {
            Ok(Some(PathBuf::from(path_str)))
        }
    }
}

#[cfg(target_os = "macos")]
fn pick_folder_impl(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    use anyhow::anyhow;
    use std::process::Command;

    let script = if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
        let escaped = dir.to_string_lossy().replace('"', "\\\"");
        format!(
            "POSIX path of (choose folder with prompt \"选择项目文件夹\" default location POSIX file \"{}\")",
            escaped
        )
    } else {
        "POSIX path of (choose folder with prompt \"选择项目文件夹\")".to_string()
    };

    let out = Command::new("osascript").args(["-e", &script]).output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.contains("-128") || err.to_lowercase().contains("cancel") {
            return Ok(None);
        }
        return Err(anyhow!("osascript folder picker failed: {}", err.trim()));
    }
    let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if picked.is_empty() {
        Ok(None)
    } else {
        Ok(Some(PathBuf::from(picked)))
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn pick_folder_impl(initial_dir: Option<&Path>) -> Result<Option<PathBuf>> {
    use anyhow::anyhow;
    use std::process::Command;

    let mut zenity = Command::new("zenity");
    zenity.args(["--file-selection", "--directory", "--title=选择项目文件夹"]);
    if let Some(dir) = initial_dir.filter(|p| p.is_dir()) {
        zenity.arg(format!("--filename={}/", dir.to_string_lossy()));
    }
    if let Ok(out) = zenity.output() {
        if out.status.success() {
            let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok((!picked.is_empty()).then(|| PathBuf::from(picked)));
        }
        if out.status.code() == Some(1) {
            return Ok(None);
        }
    }

    let start = initial_dir
        .filter(|p| p.is_dir())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| ".".to_string());
    if let Ok(out) = Command::new("kdialog")
        .args(["--getexistingdirectory", &start, "--title", "选择项目文件夹"])
        .output()
    {
        if out.status.success() {
            let picked = String::from_utf8_lossy(&out.stdout).trim().to_string();
            return Ok((!picked.is_empty()).then(|| PathBuf::from(picked)));
        }
        if out.status.code() == Some(1) {
            return Ok(None);
        }
    }

    Err(anyhow!("未检测到可用的桌面文件夹选择器 (zenity/kdialog)"))
}
