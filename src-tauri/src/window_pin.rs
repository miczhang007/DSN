//! “钉在桌面”（降级版：置底）的窗口级操作。
//!
//! 只做一件事：用 `SetWindowPos(HWND_BOTTOM)` 把窗口压到所有普通窗口之下。
//!
//! 刻意保留任务栏入口——按 Win+D 会把它一并隐藏，用户需要靠任务栏把便签叫回来；
//! 早先试过加 `WS_EX_TOOLWINDOW` 隐藏任务栏，结果窗口无处可回，体验更差。
//!
//! 也不用 tauri 的 `set_skip_taskbar`：它在 Windows 上走 `ITaskbarList::DeleteTab`，
//! 实测会让窗口在最小化 / 显示桌面往返后整块渲染成黑色。
//!
//! 更不用 `SetParent` 挂到 Explorer 的 Progman/WorkerW：WebView2 的
//! DirectComposition 内容在桌面子窗口里不会被合成，屏幕上只剩黑矩形。

use std::ffi::c_void;

pub type Handle = *mut c_void;

/// `SetWindowPos` 的 `HWND_BOTTOM` / `HWND_TOP`。
const HWND_BOTTOM: Handle = 1 as Handle;
const HWND_TOP: Handle = 0 as Handle;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;

#[link(name = "user32")]
extern "system" {
    fn SetWindowPos(
        hwnd: Handle,
        insert_after: Handle,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn IsIconic(hwnd: Handle) -> i32;
}

/// 窗口是否处于最小化（被 Win+D 或最小化收起来）。
pub fn is_minimized(hwnd: Handle) -> bool {
    if hwnd.is_null() {
        return false;
    }
    unsafe { IsIconic(hwnd) != 0 }
}

/// 用 Win32 直接挪动窗口。
///
/// 刻意不走 tauri 的 `set_position`：本方法会在窗口事件回调里被调用，而 tauri
/// 的窗口操作要回到同一个事件循环执行，容易自锁（表现为界面卡死无响应）。
pub fn move_to(hwnd: Handle, x: i32, y: i32) {
    if hwnd.is_null() {
        return;
    }
    unsafe {
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            x,
            y,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

/// 进入/退出置底状态；退出时把窗口抬回最前，避免“取消钉住后还在所有窗口后面”。
pub fn apply(hwnd: Handle, enabled: bool) -> Result<(), String> {
    if hwnd.is_null() {
        return Err("窗口句柄无效".to_string());
    }
    if enabled {
        keep_bottom(hwnd);
    } else {
        raise(hwnd);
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

/// 取消钉住时抬回最前。
fn raise(hwnd: Handle) {
    unsafe {
        SetWindowPos(
            hwnd,
            HWND_TOP,
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

