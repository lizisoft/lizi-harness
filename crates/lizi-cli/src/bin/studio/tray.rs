#[path = "webview.rs"]
mod webview;

use anyhow::{bail, Context, Result};
use std::cell::{Cell, RefCell};
use std::io;
use std::mem::size_of;
use std::path::Path;
use std::ptr::{self, null, null_mut};
use std::rc::Rc;
use std::time::Duration;
use tokio::task::JoinHandle;
use windows_sys::Win32::Foundation::{
    GetLastError, GlobalFree, SetLastError, HGLOBAL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{CreateSolidBrush, DeleteObject, HBRUSH};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows_sys::Win32::UI::Shell::{
    ShellExecuteW, Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_SHOWTIP, NIF_TIP, NIM_ADD,
    NIM_DELETE, NIM_SETVERSION, NINF_KEY, NIN_SELECT, NOTIFYICONDATAW, NOTIFYICON_VERSION_4,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, FindWindowExW, GetClientRect,
    GetCursorPos, GetMessageW, GetWindowLongPtrW, GetWindowThreadProcessId, IsIconic, IsWindow,
    KillTimer, LoadCursorW, LoadIconW, MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SendMessageW, SetForegroundWindow, SetMenuDefaultItem, SetTimer,
    SetWindowLongPtrW, ShowWindow, SystemParametersInfoW, TrackPopupMenu, TranslateMessage,
    GWLP_USERDATA, HICON, ICON_BIG, ICON_SMALL, IDC_ARROW, IDI_APPLICATION, MB_ICONERROR, MB_OK,
    MF_SEPARATOR, MF_STRING, MSG, SPI_GETWORKAREA, SW_HIDE, SW_RESTORE, SW_SHOW, SW_SHOWNORMAL,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, WA_INACTIVE, WM_ACTIVATE, WM_APP, WM_CLOSE,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK, WM_MOVE, WM_MOVING, WM_NCDESTROY,
    WM_NULL, WM_RBUTTONUP, WM_SETICON, WM_SIZE, WM_TIMER, WNDCLASSW, WS_CLIPCHILDREN,
    WS_OVERLAPPEDWINDOW, WS_POPUP,
};

const APP_NAME: &str = "栗子工作台";
const TRAY_WINDOW_CLASS: &str = "LiziStudioTrayWindow";
const APP_WINDOW_CLASS: &str = "LiziStudioAppWindow";
const ICON_ID: u32 = 1;
const TRAY_EVENT: u32 = WM_APP + 1;
const WM_SHOW_STUDIO: u32 = WM_APP + 2;
const WM_FALLBACK_BROWSER: u32 = WM_APP + 3;
const SERVICE_TIMER: usize = 1;
const MENU_OPEN: i32 = 1;
const MENU_BROWSER: i32 = 2;
const MENU_COPY: i32 = 3;
const MENU_EXIT: i32 = 4;
const CF_UNICODETEXT: u32 = 13;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

pub(super) fn focus_existing(url: &str) -> bool {
    let class = wide(TRAY_WINDOW_CLASS);
    let title = wide(&format!("{TRAY_WINDOW_CLASS}|{url}"));
    let hwnd = unsafe { FindWindowExW(null_mut(), null_mut(), class.as_ptr(), title.as_ptr()) };
    if hwnd.is_null() {
        return false;
    }
    unsafe {
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, &mut process);
        if process != 0 {
            AllowSetForegroundWindow(process);
        }
        PostMessageW(hwnd, WM_SHOW_STUDIO, 0, 0) != 0
    }
}

pub(super) fn run(
    url: &str,
    server: &JoinHandle<Result<()>>,
    no_open: bool,
    browser_only: bool,
    workspace: &Path,
) -> Result<()> {
    webview::enable_dpi_awareness();
    let com = webview::ComInitGuard::init_sta().ok();

    let tray_class_name = wide(TRAY_WINDOW_CLASS);
    let tray_title = wide(&format!("{TRAY_WINDOW_CLASS}|{url}"));
    let app_class_name = wide(APP_WINDOW_CLASS);
    let instance = unsafe { GetModuleHandleW(null()) };
    if instance.is_null() {
        return Err(io::Error::last_os_error()).context("无法定位托盘窗口模块");
    }

    let custom_small = webview::load_app_icon(16);
    let custom_large = webview::load_app_icon(48);
    let fallback_icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    let tray_icon = if !custom_small.is_null() {
        custom_small
    } else {
        fallback_icon
    };
    let app_icon_big = if !custom_large.is_null() {
        custom_large
    } else {
        fallback_icon
    };
    let app_icon_small = tray_icon;
    let owns_small = !custom_small.is_null();
    let owns_large = !custom_large.is_null();

    let bg_brush = unsafe { CreateSolidBrush(webview::WARM_BG_COLORREF) };
    let _icon_cleanup = IconCleanup {
        small: if owns_small { custom_small } else { null_mut() },
        large: if owns_large { custom_large } else { null_mut() },
        brush: bg_brush,
    };

    let tray_class = WNDCLASSW {
        hInstance: instance,
        hIcon: app_icon_big,
        lpszClassName: tray_class_name.as_ptr(),
        lpfnWndProc: Some(tray_window_proc),
        ..WNDCLASSW::default()
    };
    if unsafe { RegisterClassW(&tray_class) } == 0 {
        return Err(io::Error::last_os_error()).context("无法注册托盘窗口");
    }

    let app_class = WNDCLASSW {
        hInstance: instance,
        hIcon: app_icon_big,
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: bg_brush,
        lpszClassName: app_class_name.as_ptr(),
        lpfnWndProc: Some(app_window_proc),
        ..WNDCLASSW::default()
    };
    if unsafe { RegisterClassW(&app_class) } == 0 {
        return Err(io::Error::last_os_error()).context("无法注册工作台窗口");
    }

    // Keep the hidden top-level tray window for Explorer restarts,
    // single-instance activation, and clean shutdown via WM_CLOSE.
    let tray_window = Window(unsafe {
        CreateWindowExW(
            0,
            tray_class_name.as_ptr(),
            tray_title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        )
    });
    if tray_window.0.is_null() {
        return Err(io::Error::last_os_error()).context("无法创建托盘窗口");
    }

    let state = TrayState {
        url,
        server,
        instance,
        tray_hwnd: tray_window.0,
        tray_icon,
        app_icon_big,
        app_icon_small,
        app_class_name: &app_class_name,
        taskbar_created: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        installed: Cell::new(false),
        version_four: Cell::new(false),
        browser_only: Cell::new(browser_only || com.is_none()),
        workspace,
        app_hwnd: Cell::new(null_mut()),
        webview: RefCell::new(None),
    };

    unsafe { SetLastError(0) };
    if unsafe { SetWindowLongPtrW(tray_window.0, GWLP_USERDATA, ptr::from_ref(&state) as isize) }
        == 0
        && unsafe { GetLastError() } != 0
    {
        return Err(io::Error::last_os_error()).context("无法初始化托盘窗口状态");
    }
    if !state.install_icon(tray_window.0) && !no_open {
        bail!("无法在 Windows 通知区域创建托盘图标");
    }
    if unsafe { SetTimer(tray_window.0, SERVICE_TIMER, 250, None) } == 0 {
        return Err(io::Error::last_os_error()).context("无法监测工作台服务状态");
    }

    if !no_open {
        state.open_default();
    }

    let mut message = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } {
            -1 => return Err(io::Error::last_os_error()).context("托盘消息读取失败"),
            0 => {
                state.destroy_app_window();
                return Ok(());
            }
            _ => unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    }
}

struct IconCleanup {
    small: HICON,
    large: HICON,
    brush: HBRUSH,
}

impl Drop for IconCleanup {
    fn drop(&mut self) {
        unsafe {
            if !self.small.is_null() {
                DestroyIcon(self.small);
            }
            if !self.large.is_null() {
                DestroyIcon(self.large);
            }
            if !self.brush.is_null() {
                DeleteObject(self.brush);
            }
        }
    }
}

struct TrayState<'a> {
    url: &'a str,
    server: &'a JoinHandle<Result<()>>,
    instance: *mut core::ffi::c_void,
    tray_hwnd: HWND,
    tray_icon: HICON,
    app_icon_big: HICON,
    app_icon_small: HICON,
    app_class_name: &'a [u16],
    taskbar_created: u32,
    installed: Cell<bool>,
    version_four: Cell<bool>,
    browser_only: Cell<bool>,
    workspace: &'a Path,
    app_hwnd: Cell<HWND>,
    webview: RefCell<Option<Rc<webview::WebViewHost>>>,
}

impl TrayState<'_> {
    fn open_default(&self) {
        if self.browser_only.get() {
            show_action_error(self.tray_hwnd, open_url(self.url));
        } else {
            self.show_desktop_window();
        }
    }

    fn show_desktop_window(&self) {
        let existing = self.app_hwnd.get();
        if !existing.is_null() && unsafe { IsWindow(existing) } != 0 {
            unsafe {
                if IsIconic(existing) != 0 {
                    ShowWindow(existing, SW_RESTORE);
                } else {
                    ShowWindow(existing, SW_SHOW);
                }
                SetForegroundWindow(existing);
            }
            if let Some(wv) = self.webview.borrow().as_ref() {
                wv.set_visible(true);
            }
            return;
        }

        let (x, y, width, height) = centered_window_rect(1280, 820);
        let title = wide(APP_NAME);
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                self.app_class_name.as_ptr(),
                title.as_ptr(),
                WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN,
                x,
                y,
                width,
                height,
                null_mut(),
                null_mut(),
                self.instance,
                null(),
            )
        };
        if hwnd.is_null() {
            self.fallback_to_browser();
            return;
        }

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ptr::from_ref(self) as isize);
            SendMessageW(
                hwnd,
                WM_SETICON,
                ICON_BIG as usize,
                self.app_icon_big as isize,
            );
            SendMessageW(
                hwnd,
                WM_SETICON,
                ICON_SMALL as usize,
                self.app_icon_small as isize,
            );
            ShowWindow(hwnd, SW_SHOW);
            SetForegroundWindow(hwnd);
        }
        self.app_hwnd.set(hwnd);

        let tray_hwnd = self.tray_hwnd;
        let fallback = Box::new(move || unsafe {
            PostMessageW(tray_hwnd, WM_FALLBACK_BROWSER, hwnd as usize, 0);
        });
        match webview::WebViewHost::init(hwnd, self.url.to_string(), self.workspace, fallback) {
            Ok(host) => {
                *self.webview.borrow_mut() = Some(host);
            }
            Err(_) => {
                self.fallback_to_browser();
            }
        }
    }

    fn fallback_to_browser(&self) {
        self.browser_only.set(true);
        self.destroy_app_window();
        show_action_error(self.tray_hwnd, open_url(self.url));
    }

    fn destroy_app_window(&self) {
        let host = self.webview.borrow_mut().take();
        if let Some(host) = host {
            host.close();
        }
        let hwnd = self.app_hwnd.replace(null_mut());
        if !hwnd.is_null() && unsafe { IsWindow(hwnd) } != 0 {
            unsafe {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                DestroyWindow(hwnd);
            }
        }
    }

    fn install_icon(&self, hwnd: HWND) -> bool {
        let mut data = icon_identity(hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_EVENT;
        data.hIcon = self.tray_icon;
        let tooltip = format!("{APP_NAME}  {}", self.url);
        for (index, unit) in tooltip
            .encode_utf16()
            .take(data.szTip.len() - 1)
            .enumerate()
        {
            data.szTip[index] = unit;
        }

        let installed = unsafe { Shell_NotifyIconW(NIM_ADD, &data) } != 0;
        self.installed.set(installed);
        if installed {
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            let versioned = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &data) } != 0;
            self.version_four.set(versioned);
        }
        installed
    }

    fn remove_icon(&self, hwnd: HWND) {
        if self.installed.replace(false) {
            unsafe { Shell_NotifyIconW(NIM_DELETE, &icon_identity(hwnd)) };
        }
    }

    fn handle_icon(&self, hwnd: HWND, wparam: WPARAM, lparam: LPARAM) {
        let event = lparam as u16 as u32;
        let versioned = self.version_four.get();
        match event {
            WM_CONTEXTMENU if versioned => self.menu(hwnd, Some(wparam)),
            WM_RBUTTONUP if !versioned => self.menu(hwnd, None),
            NIN_SELECT | NIN_KEYSELECT if versioned => self.open_default(),
            WM_LBUTTONDBLCLK if !versioned => self.open_default(),
            _ => {}
        }
    }

    fn menu(&self, hwnd: HWND, anchor: Option<WPARAM>) {
        let result = choose_action(hwnd, anchor);
        match result {
            Ok(MENU_OPEN) => self.open_default(),
            Ok(MENU_BROWSER) => show_action_error(hwnd, open_url(self.url)),
            Ok(MENU_COPY) => show_action_error(hwnd, copy_to_clipboard(hwnd, self.url)),
            Ok(MENU_EXIT) => {
                unsafe { DestroyWindow(hwnd) };
            }
            Ok(_) => {}
            Err(error) => show_action_error(hwnd, Err(error)),
        }
    }
}

impl Drop for TrayState<'_> {
    fn drop(&mut self) {
        // On early returns the HWNDs must be detached while their shared state is still alive.
        self.destroy_app_window();
        if unsafe { IsWindow(self.tray_hwnd) } != 0 {
            self.remove_icon(self.tray_hwnd);
            unsafe {
                KillTimer(self.tray_hwnd, SERVICE_TIMER);
                SetWindowLongPtrW(self.tray_hwnd, GWLP_USERDATA, 0);
            }
        }
    }
}

fn centered_window_rect(desired_w: i32, desired_h: i32) -> (i32, i32, i32, i32) {
    let mut work = RECT {
        left: 0,
        top: 0,
        right: 1440,
        bottom: 900,
    };
    unsafe {
        let _ = SystemParametersInfoW(SPI_GETWORKAREA, 0, (&mut work as *mut RECT).cast(), 0);
    }
    let avail_w = (work.right - work.left).max(640);
    let avail_h = (work.bottom - work.top).max(480);
    let width = desired_w.min((avail_w * 92) / 100);
    let height = desired_h.min((avail_h * 92) / 100);
    let x = work.left + (avail_w - width) / 2;
    let y = work.top + (avail_h - height) / 2;
    (x, y, width, height)
}

unsafe extern "system" fn tray_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state =
        unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState<'_>).as_ref() };
    let Some(state) = state else {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    match message {
        TRAY_EVENT => state.handle_icon(hwnd, wparam, lparam),
        WM_SHOW_STUDIO => state.open_default(),
        WM_FALLBACK_BROWSER if state.app_hwnd.get() as usize == wparam => {
            state.fallback_to_browser()
        }
        WM_TIMER if wparam == SERVICE_TIMER => {
            if state.server.is_finished() {
                unsafe { DestroyWindow(hwnd) };
            } else {
                let expired = state
                    .webview
                    .borrow()
                    .as_ref()
                    .is_some_and(|view| view.startup_expired());
                if expired {
                    state.fallback_to_browser();
                }
            }
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
        }
        WM_ENDSESSION if wparam != 0 => {
            unsafe { DestroyWindow(hwnd) };
        }
        WM_DESTROY => {
            state.destroy_app_window();
            state.remove_icon(hwnd);
            unsafe {
                KillTimer(hwnd, SERVICE_TIMER);
                PostQuitMessage(0);
            }
        }
        WM_NCDESTROY => {
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
            return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
        }
        message if message == state.taskbar_created && message != 0 => {
            state.install_icon(hwnd);
        }
        _ => return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
    0
}

unsafe extern "system" fn app_window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state =
        unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState<'_>).as_ref() };
    let Some(state) = state else {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    match message {
        WM_CLOSE => {
            // Hide the desktop window into the system tray instead of stopping the service.
            if let Some(wv) = state.webview.borrow().as_ref() {
                wv.set_visible(false);
            }
            unsafe { ShowWindow(hwnd, SW_HIDE) };
            return 0;
        }
        WM_SIZE => {
            let mut rect = RECT::default();
            unsafe { GetClientRect(hwnd, &mut rect) };
            if let Some(wv) = state.webview.borrow().as_ref() {
                wv.resize(rect);
            }
            return 0;
        }
        WM_MOVE | WM_MOVING => {
            if let Some(wv) = state.webview.borrow().as_ref() {
                wv.notify_moved();
            }
        }
        WM_ACTIVATE => {
            if (wparam & 0xFFFF) != WA_INACTIVE as usize {
                if let Some(wv) = state.webview.borrow().as_ref() {
                    wv.move_focus();
                }
            }
        }
        WM_NCDESTROY => {
            unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) };
        }
        _ => {}
    }
    unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
}

struct Window(HWND);

impl Drop for Window {
    fn drop(&mut self) {
        if !self.0.is_null() && unsafe { IsWindow(self.0) } != 0 {
            unsafe { DestroyWindow(self.0) };
        }
    }
}

fn icon_identity(hwnd: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: ICON_ID,
        ..NOTIFYICONDATAW::default()
    }
}

fn choose_action(hwnd: HWND, anchor: Option<WPARAM>) -> Result<i32> {
    let menu = unsafe { CreatePopupMenu() };
    if menu.is_null() {
        return Err(io::Error::last_os_error()).context("无法创建托盘菜单");
    }
    let result = (|| {
        let open = wide("打开工作台窗口");
        let browser = wide("在浏览器中打开");
        let copy = wide("复制工作台地址");
        let exit = wide("退出服务");
        if unsafe {
            AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, open.as_ptr()) == 0
                || AppendMenuW(menu, MF_STRING, MENU_BROWSER as usize, browser.as_ptr()) == 0
                || AppendMenuW(menu, MF_STRING, MENU_COPY as usize, copy.as_ptr()) == 0
                || AppendMenuW(menu, MF_SEPARATOR, 0, null()) == 0
                || AppendMenuW(menu, MF_STRING, MENU_EXIT as usize, exit.as_ptr()) == 0
        } {
            return Err(io::Error::last_os_error()).context("无法添加托盘菜单项");
        }
        let position = menu_position(anchor)?;
        let selected = unsafe {
            SetMenuDefaultItem(menu, MENU_OPEN as u32, 0);
            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                position.x,
                position.y,
                0,
                hwnd,
                null(),
            );
            PostMessageW(hwnd, WM_NULL, 0, 0);
            selected
        };
        Ok(selected)
    })();
    unsafe { DestroyMenu(menu) };
    result
}

fn menu_position(anchor: Option<WPARAM>) -> Result<POINT> {
    if let Some(anchor) = anchor {
        let point = POINT {
            x: (anchor as u16 as i16).into(),
            y: ((anchor >> 16) as u16 as i16).into(),
        };
        if point.x != -1 || point.y != -1 {
            return Ok(point);
        }
    }
    let mut point = POINT::default();
    if unsafe { GetCursorPos(&mut point) } == 0 {
        return Err(io::Error::last_os_error()).context("无法定位托盘菜单");
    }
    Ok(point)
}

pub(super) fn open_url(url: &str) -> Result<()> {
    let operation = wide("open");
    let url = wide(url);
    let result = unsafe {
        ShellExecuteW(
            null_mut(),
            operation.as_ptr(),
            url.as_ptr(),
            null(),
            null(),
            SW_SHOWNORMAL,
        )
    };
    if (result as isize) <= 32 {
        bail!(
            "无法使用默认浏览器打开工作台（错误代码 {}）",
            result as isize
        );
    }
    Ok(())
}

fn copy_to_clipboard(hwnd: HWND, text: &str) -> Result<()> {
    let units = wide(text);
    let allocation =
        ClipboardMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE, units.len() * size_of::<u16>()) });
    if allocation.0.is_null() {
        return Err(io::Error::last_os_error()).context("无法分配剪贴板内存");
    }
    let data = unsafe { GlobalLock(allocation.0) }.cast::<u16>();
    if data.is_null() {
        return Err(io::Error::last_os_error()).context("无法写入剪贴板内存");
    }
    unsafe {
        ptr::copy_nonoverlapping(units.as_ptr(), data, units.len());
        GlobalUnlock(allocation.0);
    }

    for attempt in 0..5 {
        if unsafe { OpenClipboard(hwnd) } != 0 {
            let _clipboard = Clipboard;
            if unsafe { EmptyClipboard() } == 0 {
                return Err(io::Error::last_os_error()).context("无法清空剪贴板");
            }
            if unsafe { SetClipboardData(CF_UNICODETEXT, allocation.0) }.is_null() {
                return Err(io::Error::last_os_error()).context("无法复制工作台地址");
            }
            std::mem::forget(allocation);
            return Ok(());
        }
        if attempt < 4 {
            std::thread::sleep(Duration::from_millis(12));
        }
    }
    bail!("剪贴板正在被占用，请重试");
}

struct Clipboard;

impl Drop for Clipboard {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct ClipboardMemory(HGLOBAL);

impl Drop for ClipboardMemory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

fn show_action_error(hwnd: HWND, result: Result<()>) {
    if let Err(error) = result {
        show_message(hwnd, &format!("{error:#}"));
    }
}

pub(super) fn show_error(message: &str) {
    show_message(null_mut(), message);
}

fn show_message(hwnd: HWND, message: &str) {
    let title = wide(APP_NAME);
    let message = wide(message);
    unsafe { MessageBoxW(hwnd, message.as_ptr(), title.as_ptr(), MB_OK | MB_ICONERROR) };
}

fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}
