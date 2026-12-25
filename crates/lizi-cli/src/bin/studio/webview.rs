use anyhow::{anyhow, Context, Result};
use std::cell::Cell;
use std::ffi::{c_char, c_void, OsStr};
use std::fs;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::rc::Rc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::System::LibraryLoader::{
    GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR, LOAD_LIBRARY_SEARCH_SYSTEM32,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateIconFromResourceEx, GetClientRect, IsWindowVisible, HICON, LR_DEFAULTCOLOR,
};

type HResult = i32;

const S_OK: HResult = 0;
const E_NOINTERFACE: HResult = 0x8000_4002_u32 as i32;
const E_POINTER: HResult = 0x8000_4003_u32 as i32;
const COINIT_APARTMENTTHREADED: u32 = 0x2;
const COINIT_DISABLE_OLE1DDE: u32 = 0x4;
const COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC: i32 = 0;

pub(super) const WARM_BG_COLORREF: u32 = 0x00EE_F7FF; // #FFF7EE in BGR

#[repr(C)]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Guid {
    data1: u32,
    data2: u16,
    data3: u16,
    data4: [u8; 8],
}

const IID_IUNKNOWN: Guid = Guid {
    data1: 0x0000_0000,
    data2: 0x0000,
    data3: 0x0000,
    data4: [0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46],
};

// 4e8a3389-c9d8-4bd2-b6b5-124fee6cc14d
const IID_ENV_COMPLETED: Guid = Guid {
    data1: 0x4E8A_3389,
    data2: 0xC9D8,
    data3: 0x4BD2,
    data4: [0xB6, 0xB5, 0x12, 0x4F, 0xEE, 0x6C, 0xC1, 0x4D],
};

// 6c4819f3-c9b7-4260-8127-c9f5bde7f68c
const IID_CTRL_COMPLETED: Guid = Guid {
    data1: 0x6C48_19F3,
    data2: 0xC9B7,
    data3: 0x4260,
    data4: [0x81, 0x27, 0xC9, 0xF5, 0xBD, 0xE7, 0xF6, 0x8C],
};

// 9adbe429-f36d-432b-9ddc-f8881fbd76e3
const IID_NAV_STARTING: Guid = Guid {
    data1: 0x9ADB_E429,
    data2: 0xF36D,
    data3: 0x432B,
    data4: [0x9D, 0xDC, 0xF8, 0x88, 0x1F, 0xBD, 0x76, 0xE3],
};

// d4c185fe-c81c-4989-97af-2d3fa7ab5651
const IID_NEW_WINDOW: Guid = Guid {
    data1: 0xD4C1_85FE,
    data2: 0xC81C,
    data3: 0x4989,
    data4: [0x97, 0xAF, 0x2D, 0x3F, 0xA7, 0xAB, 0x56, 0x51],
};

#[link(name = "ole32")]
extern "system" {
    fn CoInitializeEx(pv_reserved: *mut c_void, dw_co_init: u32) -> HResult;
    fn CoUninitialize();
    fn CoTaskMemFree(pv: *mut c_void);
}

type CreateEnvInternalFn = unsafe extern "system" fn(
    check_edge_install: bool,
    runtime_type: i32,
    user_data_folder: *const u16,
    environment_options: *mut c_void,
    handler: *mut c_void,
) -> HResult;

#[repr(C)]
struct ComObject {
    vtable: *const *const c_void,
}

unsafe fn com_add_ref(ptr: *mut c_void) {
    if !ptr.is_null() {
        let obj = ptr.cast::<ComObject>();
        let add_ref: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*(*obj).vtable.add(1));
        add_ref(ptr);
    }
}

unsafe fn com_release(ptr: *mut c_void) {
    if !ptr.is_null() {
        let obj = ptr.cast::<ComObject>();
        let release: unsafe extern "system" fn(*mut c_void) -> u32 =
            std::mem::transmute(*(*obj).vtable.add(2));
        release(ptr);
    }
}

pub(super) struct ComInitGuard(bool);

impl ComInitGuard {
    pub(super) fn init_sta() -> Result<Self> {
        let hr = unsafe {
            CoInitializeEx(
                null_mut(),
                COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE,
            )
        };
        if hr < 0 {
            return Err(anyhow!("CoInitializeEx 失败（0x{:08x}）", hr as u32));
        }
        Ok(Self(hr >= 0))
    }
}

impl Drop for ComInitGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

#[repr(C)]
struct HandlerVtbl {
    query_interface:
        unsafe extern "system" fn(*mut c_void, *const Guid, *mut *mut c_void) -> HResult,
    add_ref: unsafe extern "system" fn(*mut c_void) -> u32,
    release: unsafe extern "system" fn(*mut c_void) -> u32,
    invoke: *const c_void,
}

// Holds only immutable static function pointers for COM vtables.
unsafe impl Sync for HandlerVtbl {}

#[repr(C)]
struct EnvHandler {
    vtable: *const HandlerVtbl,
    refs: AtomicU32,
    iid: Guid,
    callback: Cell<Option<Box<dyn FnOnce(HResult, *mut c_void)>>>,
}

#[repr(C)]
struct NavHandler {
    vtable: *const HandlerVtbl,
    refs: AtomicU32,
    iid: Guid,
    callback: Box<dyn Fn(*mut c_void, *mut c_void) -> HResult>,
}

unsafe extern "system" fn env_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = null_mut();
    if riid.is_null() {
        return E_NOINTERFACE;
    }
    let handler = &*this.cast::<EnvHandler>();
    if *riid == IID_IUNKNOWN || *riid == handler.iid {
        *ppv = this;
        env_add_ref(this);
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn env_add_ref(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<EnvHandler>();
    handler.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn env_release(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<EnvHandler>();
    let prev = handler.refs.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this.cast::<EnvHandler>()));
    }
    prev - 1
}

unsafe extern "system" fn env_invoke(this: *mut c_void, hr: HResult, arg: *mut c_void) -> HResult {
    let handler = &*this.cast::<EnvHandler>();
    if let Some(cb) = handler.callback.take() {
        cb(hr, arg);
    }
    S_OK
}

unsafe extern "system" fn nav_query_interface(
    this: *mut c_void,
    riid: *const Guid,
    ppv: *mut *mut c_void,
) -> HResult {
    if ppv.is_null() {
        return E_POINTER;
    }
    *ppv = null_mut();
    if riid.is_null() {
        return E_NOINTERFACE;
    }
    let handler = &*this.cast::<NavHandler>();
    if *riid == IID_IUNKNOWN || *riid == handler.iid {
        *ppv = this;
        nav_add_ref(this);
        S_OK
    } else {
        E_NOINTERFACE
    }
}

unsafe extern "system" fn nav_add_ref(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<NavHandler>();
    handler.refs.fetch_add(1, Ordering::Relaxed) + 1
}

unsafe extern "system" fn nav_release(this: *mut c_void) -> u32 {
    let handler = &*this.cast::<NavHandler>();
    let prev = handler.refs.fetch_sub(1, Ordering::Release);
    if prev == 1 {
        std::sync::atomic::fence(Ordering::Acquire);
        drop(Box::from_raw(this.cast::<NavHandler>()));
    }
    prev - 1
}

unsafe extern "system" fn nav_invoke(
    this: *mut c_void,
    sender: *mut c_void,
    args: *mut c_void,
) -> HResult {
    let handler = &*this.cast::<NavHandler>();
    (handler.callback)(sender, args)
}

static ENV_VTBL: HandlerVtbl = HandlerVtbl {
    query_interface: env_query_interface,
    add_ref: env_add_ref,
    release: env_release,
    invoke: env_invoke as *const c_void,
};

static NAV_VTBL: HandlerVtbl = HandlerVtbl {
    query_interface: nav_query_interface,
    add_ref: nav_add_ref,
    release: nav_release,
    invoke: nav_invoke as *const c_void,
};

fn make_env_handler(iid: Guid, cb: impl FnOnce(HResult, *mut c_void) + 'static) -> *mut c_void {
    let boxed = Box::new(EnvHandler {
        vtable: &ENV_VTBL,
        refs: AtomicU32::new(1),
        iid,
        callback: Cell::new(Some(Box::new(cb))),
    });
    Box::into_raw(boxed).cast()
}

fn make_nav_handler(
    iid: Guid,
    cb: impl Fn(*mut c_void, *mut c_void) -> HResult + 'static,
) -> *mut c_void {
    let boxed = Box::new(NavHandler {
        vtable: &NAV_VTBL,
        refs: AtomicU32::new(1),
        iid,
        callback: Box::new(cb),
    });
    Box::into_raw(boxed).cast()
}

pub(super) struct WebViewHost {
    app_hwnd: HWND,
    controller: Cell<*mut c_void>,
    webview: Cell<*mut c_void>,
    closed: Cell<bool>,
    ready: Cell<bool>,
    started_at: Instant,
}

impl WebViewHost {
    pub(super) fn init(
        app_hwnd: HWND,
        url: String,
        workspace: &Path,
        on_fallback: Box<dyn FnOnce()>,
    ) -> Result<Rc<Self>> {
        let user_data_dir = workspace.join(".lizi").join("webview2");
        fs::create_dir_all(&user_data_dir)
            .with_context(|| format!("无法创建 WebView2 数据目录 {}", user_data_dir.display()))?;
        let dll_path = find_webview2_runtime_dll()
            .ok_or_else(|| anyhow!("未检测到 Microsoft Edge WebView2 运行时"))?;
        // Keep the DLL mapped for the process lifetime: its callbacks may outlive a closed view.
        let module = unsafe {
            LoadLibraryExW(
                wide_os(dll_path.as_os_str()).as_ptr(),
                null_mut(),
                LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return Err(anyhow!(
                "无法加载 WebView2 运行时（{}）",
                std::io::Error::last_os_error()
            ));
        }
        let proc = unsafe {
            GetProcAddress(
                module,
                b"CreateWebViewEnvironmentWithOptionsInternal\0"
                    .as_ptr()
                    .cast::<u8>(),
            )
        };
        let Some(proc) = proc else {
            return Err(anyhow!(
                "WebView2 运行时缺少 CreateWebViewEnvironmentWithOptionsInternal 入口"
            ));
        };
        let create_env: CreateEnvInternalFn = unsafe { std::mem::transmute(proc) };

        let host = Rc::new(Self {
            app_hwnd,
            controller: Cell::new(null_mut()),
            webview: Cell::new(null_mut()),
            closed: Cell::new(false),
            ready: Cell::new(false),
            started_at: Instant::now(),
        });

        let host_for_env = Rc::clone(&host);
        let fallback_cell = Rc::new(Cell::new(Some(on_fallback)));
        let fallback_for_env = Rc::clone(&fallback_cell);

        let env_handler = make_env_handler(IID_ENV_COMPLETED, move |hr, env| {
            if host_for_env.closed.get() {
                return;
            }
            if hr < 0 || env.is_null() {
                if let Some(cb) = fallback_for_env.take() {
                    cb();
                }
                return;
            }
            let host_for_ctrl = Rc::clone(&host_for_env);
            let fallback_for_ctrl = Rc::clone(&fallback_for_env);
            let target_url = url.clone();
            let ctrl_handler = make_env_handler(IID_CTRL_COMPLETED, move |hr, controller| {
                if host_for_ctrl.closed.get() {
                    return;
                }
                if hr < 0 || controller.is_null() {
                    if let Some(cb) = fallback_for_ctrl.take() {
                        cb();
                    }
                    return;
                }
                if unsafe { host_for_ctrl.attach(controller, &target_url) }.is_err() {
                    if let Some(cb) = fallback_for_ctrl.take() {
                        cb();
                    }
                }
            });
            let create_ctrl: unsafe extern "system" fn(*mut c_void, HWND, *mut c_void) -> HResult =
                unsafe { std::mem::transmute(*(*env.cast::<ComObject>()).vtable.add(3)) };
            let call_hr = unsafe { create_ctrl(env, host_for_env.app_hwnd, ctrl_handler) };
            unsafe { com_release(ctrl_handler) };
            if call_hr < 0 {
                if let Some(cb) = fallback_for_env.take() {
                    cb();
                }
            }
        });

        let user_data_w = wide_os(user_data_dir.as_os_str());
        let hr = unsafe { create_env(true, 0, user_data_w.as_ptr(), null_mut(), env_handler) };
        unsafe { com_release(env_handler) };
        if hr < 0 {
            return Err(anyhow!("初始化 WebView2 环境失败（0x{:08x}）", hr as u32));
        }

        Ok(host)
    }

    unsafe fn attach(&self, controller: *mut c_void, url: &str) -> Result<()> {
        com_add_ref(controller);
        self.controller.set(controller);

        let mut rect = RECT::default();
        GetClientRect(self.app_hwnd, &mut rect);
        let put_bounds: unsafe extern "system" fn(*mut c_void, RECT) -> HResult =
            std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(6));
        let _ = put_bounds(controller, rect);

        let put_visible: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
            std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(4));
        let _ = put_visible(controller, IsWindowVisible(self.app_hwnd));

        let get_webview: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult =
            std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(25));
        let mut webview: *mut c_void = null_mut();
        let hr = get_webview(controller, &mut webview);
        if hr < 0 || webview.is_null() {
            return Err(anyhow!("get_CoreWebView2 失败（0x{:08x}）", hr as u32));
        }
        self.webview.set(webview);

        // Hide the bottom-left URL hover status bar for a clean desktop feel.
        let get_settings: unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> HResult =
            std::mem::transmute(*(*webview.cast::<ComObject>()).vtable.add(3));
        let mut settings: *mut c_void = null_mut();
        if get_settings(webview, &mut settings) >= 0 && !settings.is_null() {
            let put_status_bar: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
                std::mem::transmute(*(*settings.cast::<ComObject>()).vtable.add(10));
            let _ = put_status_bar(settings, 0);
            com_release(settings);
        }

        // Keep the embedded window on this Studio listener, including when another local service exists.
        let studio_url = url.to_owned();
        let nav_handler = make_nav_handler(IID_NAV_STARTING, move |_sender, args| {
            if args.is_null() {
                return E_POINTER;
            }
            let uri = event_uri(args);
            if uri
                .as_deref()
                .is_some_and(|uri| is_studio_uri(&studio_url, uri))
            {
                return S_OK;
            }
            let put_cancel: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
                std::mem::transmute(*(*args.cast::<ComObject>()).vtable.add(8));
            let hr = put_cancel(args, 1);
            if hr >= 0 && user_initiated(args, 4) {
                if let Some(uri) = uri.filter(|uri| is_http_uri(uri)) {
                    let _ = super::open_url(&uri);
                }
            }
            hr
        });
        // A target=_blank link (including a screenshot preview) opens in the system browser.
        let popup_handler = make_nav_handler(IID_NEW_WINDOW, |_sender, args| {
            if args.is_null() {
                return E_POINTER;
            }
            let put_handled: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
                std::mem::transmute(*(*args.cast::<ComObject>()).vtable.add(6));
            let hr = put_handled(args, 1);
            if hr >= 0 && user_initiated(args, 8) {
                if let Some(uri) = event_uri(args).filter(|uri| is_http_uri(uri)) {
                    let _ = super::open_url(&uri);
                }
            }
            hr
        });
        let add_nav: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HResult =
            std::mem::transmute(*(*webview.cast::<ComObject>()).vtable.add(7));
        let mut token: i64 = 0;
        let nav_result = add_nav(webview, nav_handler, &mut token);
        com_release(nav_handler);
        let add_popup: unsafe extern "system" fn(*mut c_void, *mut c_void, *mut i64) -> HResult =
            std::mem::transmute(*(*webview.cast::<ComObject>()).vtable.add(44));
        let popup_result = add_popup(webview, popup_handler, &mut token);
        com_release(popup_handler);
        if nav_result < 0 || popup_result < 0 {
            return Err(anyhow!("无法注册 WebView2 导航处理器"));
        }

        let navigate: unsafe extern "system" fn(*mut c_void, *const u16) -> HResult =
            std::mem::transmute(*(*webview.cast::<ComObject>()).vtable.add(5));
        let url_w = wide_str(url);
        let nav_hr = navigate(webview, url_w.as_ptr());
        if nav_hr < 0 {
            return Err(anyhow!("Navigate 失败（0x{:08x}）", nav_hr as u32));
        }

        self.ready.set(true);
        if IsWindowVisible(self.app_hwnd) != 0 {
            self.move_focus();
        }
        Ok(())
    }

    pub(super) fn startup_expired(&self) -> bool {
        !self.ready.get() && self.started_at.elapsed() >= Duration::from_secs(20)
    }

    pub(super) fn resize(&self, bounds: RECT) {
        let controller = self.controller.get();
        if !controller.is_null() && !self.closed.get() {
            unsafe {
                let put_bounds: unsafe extern "system" fn(*mut c_void, RECT) -> HResult =
                    std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(6));
                let _ = put_bounds(controller, bounds);
            }
        }
    }

    pub(super) fn notify_moved(&self) {
        let controller = self.controller.get();
        if !controller.is_null() && !self.closed.get() {
            unsafe {
                let notify: unsafe extern "system" fn(*mut c_void) -> HResult =
                    std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(23));
                let _ = notify(controller);
            }
        }
    }

    pub(super) fn set_visible(&self, visible: bool) {
        let controller = self.controller.get();
        if !controller.is_null() && !self.closed.get() {
            unsafe {
                let put_visible: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
                    std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(4));
                let _ = put_visible(controller, i32::from(visible));
            }
            if visible {
                self.move_focus();
            }
        }
    }

    pub(super) fn move_focus(&self) {
        let controller = self.controller.get();
        if !controller.is_null() && !self.closed.get() {
            unsafe {
                let move_focus: unsafe extern "system" fn(*mut c_void, i32) -> HResult =
                    std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(12));
                let _ = move_focus(controller, COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC);
            }
        }
    }

    pub(super) fn close(&self) {
        if self.closed.replace(true) {
            return;
        }
        let webview = self.webview.replace(null_mut());
        if !webview.is_null() {
            unsafe { com_release(webview) };
        }
        let controller = self.controller.replace(null_mut());
        if !controller.is_null() {
            unsafe {
                let close_fn: unsafe extern "system" fn(*mut c_void) -> HResult =
                    std::mem::transmute(*(*controller.cast::<ComObject>()).vtable.add(24));
                let _ = close_fn(controller);
                com_release(controller);
            }
        }
    }
}

impl Drop for WebViewHost {
    fn drop(&mut self) {
        self.close();
    }
}

unsafe fn event_uri(args: *mut c_void) -> Option<String> {
    let get_uri: unsafe extern "system" fn(*mut c_void, *mut *mut u16) -> HResult =
        std::mem::transmute(*(*args.cast::<ComObject>()).vtable.add(3));
    let mut raw_uri: *mut u16 = null_mut();
    if get_uri(args, &mut raw_uri) < 0 || raw_uri.is_null() {
        return None;
    }
    let mut len = 0;
    while *raw_uri.add(len) != 0 {
        len += 1;
    }
    let uri = String::from_utf16_lossy(std::slice::from_raw_parts(raw_uri, len));
    CoTaskMemFree(raw_uri.cast());
    Some(uri)
}

unsafe fn user_initiated(args: *mut c_void, slot: usize) -> bool {
    let get_flag: unsafe extern "system" fn(*mut c_void, *mut i32) -> HResult =
        std::mem::transmute(*(*args.cast::<ComObject>()).vtable.add(slot));
    let mut flag = 0;
    get_flag(args, &mut flag) >= 0 && flag != 0
}

fn is_http_uri(uri: &str) -> bool {
    let lower = uri.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn is_studio_uri(studio_url: &str, uri: &str) -> bool {
    let origin = studio_url.strip_suffix(":80").unwrap_or(studio_url);
    let candidate = uri.strip_prefix(origin);
    candidate.is_some_and(|rest| {
        let suffix = if studio_url.ends_with(":80") {
            rest.strip_prefix(":80").unwrap_or(rest)
        } else {
            rest
        };
        suffix.is_empty() || suffix.starts_with(['/', '?', '#'])
    })
}

fn find_webview2_runtime_dll() -> Option<PathBuf> {
    let arch_dir = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let mut roots = Vec::new();
    for var in ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"] {
        if let Some(base) = std::env::var_os(var) {
            roots.push(
                PathBuf::from(base)
                    .join("Microsoft")
                    .join("EdgeWebView")
                    .join("Application"),
            );
        }
    }
    let mut best: Option<(Vec<u64>, PathBuf)> = None;
    for root in roots {
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(version) = parse_version(name.to_str().unwrap_or("")) else {
                continue;
            };
            let dll = entry
                .path()
                .join("EBWebView")
                .join(arch_dir)
                .join("EmbeddedBrowserWebView.dll");
            if dll.is_file() && best.as_ref().is_none_or(|(v, _)| version > *v) {
                best = Some((version, dll));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn parse_version(name: &str) -> Option<Vec<u64>> {
    let mut parts = Vec::new();
    for seg in name.split('.') {
        if seg.is_empty() || !seg.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(seg.parse().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

pub(super) fn enable_dpi_awareness() {
    let user32 = unsafe {
        windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(wide_str("user32.dll").as_ptr())
    };
    if user32.is_null() {
        return;
    }
    let proc = unsafe {
        GetProcAddress(
            user32,
            b"SetProcessDpiAwarenessContext\0"
                .as_ptr()
                .cast::<c_char>()
                .cast::<u8>(),
        )
    };
    if let Some(proc) = proc {
        // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = -4
        let set_dpi: unsafe extern "system" fn(*mut c_void) -> i32 =
            unsafe { std::mem::transmute(proc) };
        unsafe { set_dpi((-4isize) as *mut c_void) };
    }
}

pub(super) fn load_app_icon(target_size: i32) -> HICON {
    let ico: &[u8] = include_bytes!("../../../../../packaging/icon.ico");
    if ico.len() < 6 {
        return null_mut();
    }
    let icon_type = u16::from_le_bytes([ico[2], ico[3]]);
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    if icon_type != 1 || count == 0 || ico.len() < 6 + count * 16 {
        return null_mut();
    }

    let mut chosen: Option<(i32, usize, usize)> = None;
    for i in 0..count {
        let base = 6 + i * 16;
        let width = if ico[base] == 0 {
            256
        } else {
            ico[base] as i32
        };
        let size =
            u32::from_le_bytes([ico[base + 8], ico[base + 9], ico[base + 10], ico[base + 11]])
                as usize;
        let offset = u32::from_le_bytes([
            ico[base + 12],
            ico[base + 13],
            ico[base + 14],
            ico[base + 15],
        ]) as usize;
        if offset.checked_add(size).is_none_or(|end| end > ico.len()) {
            continue;
        }
        let diff = (width - target_size).abs();
        let better = match chosen {
            None => true,
            Some((best_diff, _, _)) => diff < best_diff,
        };
        if better {
            chosen = Some((diff, offset, size));
        }
    }

    if let Some((_, offset, size)) = chosen {
        let slice = &ico[offset..offset + size];
        let handle = unsafe {
            CreateIconFromResourceEx(
                slice.as_ptr(),
                slice.len() as u32,
                1,
                0x0003_0000,
                target_size,
                target_size,
                LR_DEFAULTCOLOR,
            )
        };
        if !handle.is_null() {
            return handle;
        }
    }
    null_mut()
}

fn wide_os(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain([0]).collect()
}

fn wide_str(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn studio_navigation_preserves_the_listener_origin() {
        assert!(is_studio_uri("http://127.0.0.1:80", "http://127.0.0.1/a"));
        assert!(!is_studio_uri(
            "http://127.0.0.1:80",
            "http://127.0.0.1:8080/a"
        ));
        let origin = "http://127.0.0.1:7860";
        for uri in [
            origin,
            "http://127.0.0.1:7860/a",
            "http://127.0.0.1:7860?x=1",
        ] {
            assert!(is_studio_uri(origin, uri));
        }
        for uri in [
            "http://127.0.0.1:78601/",
            "http://127.0.0.1:7860@evil.test/",
            "http://127.0.0.1:7861/",
            "file:///local",
        ] {
            assert!(!is_studio_uri(origin, uri));
        }
    }
}
