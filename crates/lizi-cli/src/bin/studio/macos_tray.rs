use anyhow::{bail, Result};
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::Path;
use tokio::task::JoinHandle;

const APP_NAME: &str = "栗子工作台";

extern "C" {
    fn lizi_macos_open_url(url_utf8: *const c_char) -> c_int;
    fn lizi_macos_focus_existing(url_utf8: *const c_char) -> c_int;
    fn lizi_macos_show_error(title_utf8: *const c_char, message_utf8: *const c_char);
    fn lizi_macos_run_tray(
        url_utf8: *const c_char,
        no_open: c_int,
        browser_only: c_int,
        is_server_finished: extern "C" fn(*mut c_void) -> c_int,
        ctx: *mut c_void,
    ) -> c_int;
}

extern "C" fn is_server_finished(ctx: *mut c_void) -> c_int {
    if ctx.is_null() {
        return 1;
    }
    let server = unsafe { &*(ctx as *const JoinHandle<Result<()>>) };
    c_int::from(server.is_finished())
}

pub(super) fn focus_existing(url: &str) -> bool {
    CString::new(url).is_ok_and(|url| unsafe { lizi_macos_focus_existing(url.as_ptr()) != 0 })
}

pub(super) fn run(
    url: &str,
    server: &JoinHandle<Result<()>>,
    no_open: bool,
    browser_only: bool,
    _workspace: &Path,
) -> Result<()> {
    let url_c = CString::new(url.replace('\0', ""))?;
    let ctx = (server as *const JoinHandle<Result<()>>).cast_mut().cast();
    let code = unsafe {
        lizi_macos_run_tray(
            url_c.as_ptr(),
            c_int::from(no_open),
            c_int::from(browser_only),
            is_server_finished,
            ctx,
        )
    };
    if code != 0 {
        bail!("macOS 桌面启动器异常退出（代码 {code}）");
    }
    Ok(())
}

pub(super) fn open_url(url: &str) -> Result<()> {
    let url_c = CString::new(url.replace('\0', ""))?;
    let ok = unsafe { lizi_macos_open_url(url_c.as_ptr()) };
    if ok == 0 {
        bail!("无法使用默认浏览器打开工作台：{url}");
    }
    Ok(())
}

pub(super) fn show_error(message: &str) {
    let title = CString::new(APP_NAME).unwrap_or_default();
    let body = CString::new(message.replace('\0', " ")).unwrap_or_default();
    unsafe { lizi_macos_show_error(title.as_ptr(), body.as_ptr()) };
}
