use anyhow::{bail, Context, Result};
use std::cell::Cell;
use std::io;
use std::mem::size_of;
use std::ptr::{self, null, null_mut};
use std::time::Duration;
use tokio::task::JoinHandle;
use windows_sys::Win32::Foundation::{GetLastError, GlobalFree, SetLastError, HGLOBAL, HWND, LPARAM, LRESULT, POINT, WPARAM};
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
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
    DispatchMessageW, GetCursorPos, GetMessageW, GetWindowLongPtrW, IsWindow, KillTimer, LoadIconW,
    MessageBoxW, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SetForegroundWindow, SetMenuDefaultItem, SetTimer, SetWindowLongPtrW, TrackPopupMenu,
    TranslateMessage, GWLP_USERDATA, HICON, IDI_APPLICATION, MB_ICONERROR, MB_OK,
    MF_SEPARATOR, MF_STRING, MSG, SW_SHOWNORMAL, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    WM_APP, WM_CLOSE, WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONDBLCLK,
    WM_NCDESTROY, WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_POPUP,
};

const APP_NAME: &str = "栗子 Harness";
const ICON_ID: u32 = 1;
const TRAY_EVENT: u32 = WM_APP + 1;
const SERVICE_TIMER: usize = 1;
const MENU_OPEN: i32 = 1;
const MENU_COPY: i32 = 2;
const MENU_EXIT: i32 = 3;
const CF_UNICODETEXT: u32 = 13;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

pub(super) fn run(url: &str, server: &JoinHandle<Result<()>>, no_open: bool) -> Result<()> {
    let window_class = wide("LiziStudioTrayWindow");
    let name = wide(APP_NAME);
    let instance = unsafe { GetModuleHandleW(null()) };
    if instance.is_null() {
        return Err(io::Error::last_os_error()).context("无法定位托盘窗口模块");
    }

    let icon = unsafe { LoadIconW(null_mut(), IDI_APPLICATION) };
    let state = TrayState {
        url,
        server,
        icon,
        taskbar_created: unsafe { RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()) },
        installed: Cell::new(false),
        version_four: Cell::new(false),
    };
    let class = WNDCLASSW {
        hInstance: instance,
        hIcon: icon,
        lpszClassName: window_class.as_ptr(),
        lpfnWndProc: Some(window_proc),
        ..WNDCLASSW::default()
    };
    if unsafe { RegisterClassW(&class) } == 0 {
        return Err(io::Error::last_os_error()).context("无法注册托盘窗口");
    }

    // A hidden top-level window receives the Explorer restart broadcast.
    // It remains hidden for the lifetime of the service.
    let window = Window(unsafe {
        CreateWindowExW(
            0,
            window_class.as_ptr(),
            name.as_ptr(),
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
    if window.0.is_null() {
        return Err(io::Error::last_os_error()).context("无法创建托盘窗口");
    }
    // The state stays on this thread's stack until the hidden window has closed.
    unsafe { SetLastError(0) };
    if unsafe { SetWindowLongPtrW(window.0, GWLP_USERDATA, ptr::from_ref(&state) as isize) } == 0
        && unsafe { GetLastError() } != 0
    {
        return Err(io::Error::last_os_error()).context("无法初始化托盘窗口状态");
    }
    if !state.install_icon(window.0) && !no_open {
        bail!("无法在 Windows 通知区域创建托盘图标");
    }
    if unsafe { SetTimer(window.0, SERVICE_TIMER, 250, None) } == 0 {
        return Err(io::Error::last_os_error()).context("无法监测工作台服务状态");
    }

    if !no_open {
        show_action_error(window.0, open_url(url));
    }

    let mut message = MSG::default();
    loop {
        match unsafe { GetMessageW(&mut message, null_mut(), 0, 0) } {
            -1 => return Err(io::Error::last_os_error()).context("托盘消息读取失败"),
            0 => return Ok(()),
            _ => unsafe {
                TranslateMessage(&message);
                DispatchMessageW(&message);
            },
        }
    }
}

struct TrayState<'a> {
    url: &'a str,
    server: &'a JoinHandle<Result<()>>,
    icon: HICON,
    taskbar_created: u32,
    installed: Cell<bool>,
    version_four: Cell<bool>,
}

impl TrayState<'_> {
    fn install_icon(&self, hwnd: HWND) -> bool {
        let mut data = icon_identity(hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = TRAY_EVENT;
        data.hIcon = self.icon;
        let tooltip = format!("{APP_NAME}  {}", self.url);
        for (index, unit) in tooltip.encode_utf16().take(data.szTip.len() - 1).enumerate() {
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
            NIN_SELECT | NIN_KEYSELECT if versioned => show_action_error(hwnd, open_url(self.url)),
            WM_LBUTTONDBLCLK if !versioned => show_action_error(hwnd, open_url(self.url)),
            _ => {}
        }
    }

    fn menu(&self, hwnd: HWND, anchor: Option<WPARAM>) {
        let result = choose_action(hwnd, anchor);
        match result {
            Ok(MENU_OPEN) => show_action_error(hwnd, open_url(self.url)),
            Ok(MENU_COPY) => show_action_error(hwnd, copy_to_clipboard(hwnd, self.url)),
            Ok(MENU_EXIT) => {
                unsafe { DestroyWindow(hwnd) };
            }
            Ok(_) => {}
            Err(error) => show_action_error(hwnd, Err(error)),
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let state = unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const TrayState<'_>).as_ref() };
    let Some(state) = state else {
        return unsafe { DefWindowProcW(hwnd, message, wparam, lparam) };
    };

    match message {
        TRAY_EVENT => state.handle_icon(hwnd, wparam, lparam),
        WM_TIMER if wparam == SERVICE_TIMER => {
            if state.server.is_finished() {
                unsafe { DestroyWindow(hwnd) };
            }
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
        }
        WM_ENDSESSION if wparam != 0 => {
            unsafe { DestroyWindow(hwnd) };
        }
        WM_DESTROY => {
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
        let open = wide("打开工作台");
        let copy = wide("复制工作台地址");
        let exit = wide("退出服务");
        if unsafe {
            AppendMenuW(menu, MF_STRING, MENU_OPEN as usize, open.as_ptr()) == 0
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
            // Clear the active owner after dismissing a notification area menu.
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
        bail!("无法使用默认浏览器打开工作台（错误代码 {}）", result as isize);
    }
    Ok(())
}

fn copy_to_clipboard(hwnd: HWND, text: &str) -> Result<()> {
    let units = wide(text);
    let allocation = ClipboardMemory(unsafe { GlobalAlloc(GMEM_MOVEABLE, units.len() * size_of::<u16>()) });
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
            // SetClipboardData owns the movable allocation after success.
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
