//! “钉在桌面”的窗口级操作。
//!
//! 只做两件事，不碰 WebView2，也不改窗口层级归属：
//!
//! 1. 加上 `WS_EX_TOOLWINDOW`、去掉 `WS_EX_APPWINDOW`：
//!    窗口从任务栏与 Alt+Tab 列表里消失，同时保持普通顶层窗口的合成方式，
//!    透明圆角与阴影都不受影响。
//! 2. 用 `SetWindowPos(HWND_BOTTOM)` 压到所有窗口之下。
//!
//! 这里刻意不用 tauri 的 `set_skip_taskbar`：它在 Windows 上走
//! `ITaskbarList::DeleteTab`（Shell 层操作），实测会让窗口在最小化 /
//! 显示桌面往返后整块渲染成黑色；而直接改扩展样式没有这个副作用。
//!
//! 也不用 `SetParent` 挂到 Explorer 的 Progman/WorkerW：WebView2 的
//! DirectComposition 内容在桌面子窗口里不会被合成，屏幕上只剩黑矩形。

use std::ffi::c_void;

pub type Handle = *mut c_void;

const GWL_EXSTYLE: i32 = -20;
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
const WS_EX_APPWINDOW: isize = 0x0004_0000;
/// `SetWindowPos` 的 `HWND_BOTTOM`。
const HWND_BOTTOM: Handle = 1 as Handle;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;

#[link(name = "user32")]
extern "system" {
    fn GetWindowLongPtrW(hwnd: Handle, index: i32) -> isize;
    fn SetWindowLongPtrW(hwnd: Handle, index: i32, value: isize) -> isize;
    fn SetWindowPos(
        hwnd: Handle,
        insert_after: Handle,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
}

/// 加上/去掉“工具窗口”样式，并按需要压到底层。
pub fn apply(hwnd: Handle, enabled: bool) -> Result<(), String> {
    if hwnd.is_null() {
        return Err("窗口句柄无效".to_string());
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = if enabled {
            (style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW
        } else {
            (style & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW
        };
        if next != style {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        }
    }
    // 让系统按新的扩展样式重算窗口（任务栏/Alt+Tab 归属随之更新）。
    nudge(hwnd);
    if enabled {
        keep_bottom(hwnd);
    }
    Ok(())
}

/// 重新压回所有窗口之下；用于窗口被点击激活后。
pub fn keep_bottom(hwnd: Handle) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_BOTTOM,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// 当前是否处于“工具窗口”（已钉住）状态。
pub fn is_pinned(hwnd: Handle) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let style = unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) };
    style & WS_EX_TOOLWINDOW != 0
}

fn nudge(hwnd: Handle) {
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
}
