//! 把窗口钉到桌面层（实验特性）。
//!
//! Windows 的“桌面”是 Explorer 维护的一层窗口：`Progman` 下面挂着一个
//! `WorkerW`，壁纸和图标都画在它上面。把应用窗口 `SetParent` 到这层之后：
//!
//! - 永远位于普通窗口下方，不遮挡应用；
//! - 按 Win+D 不会把它一起最小化（它已经不是顶层窗口）；
//! - 但会被任何普通窗口盖住，桌面图标也可能压在它上面。
//!
//! 代价是 Explorer 重启后 `WorkerW` 会重建，窗口会掉出来，需要重新挂载；
//! 这也是这里提供 `is_attached` 供上层做失效检测的原因。
//!
//! 这里全部用 `extern "system"` 直接声明所需的 user32 函数，与 lib.rs 里
//! 单实例互斥量的写法保持一致，避免为一个特性引入整个 windows crate。

use std::ffi::c_void;

/// 窗口句柄。只在本模块内部使用，外部通过 tauri 窗口拿到。
pub type Handle = *mut c_void;

const GWL_EXSTYLE: i32 = -20;
const GWL_STYLE: i32 = -16;
const WS_CHILD: isize = 0x4000_0000;
const WS_POPUP: isize = 0x8000_0000;
const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
const WS_EX_APPWINDOW: isize = 0x0004_0000;
/// `GetAncestor` 的取值：真正的父窗口。`GetParent` 对 WS_POPUP 顶层窗口返回的是 owner，
/// 用它校验挂载结果会误判成“没挂上”。
const GA_PARENT: u32 = 1;
const SWP_NOSIZE: u32 = 0x0001;
const SWP_NOMOVE: u32 = 0x0002;
const SWP_NOZORDER: u32 = 0x0004;
const SWP_NOACTIVATE: u32 = 0x0010;
const SWP_FRAMECHANGED: u32 = 0x0020;
const WM_SIZE: u32 = 0x0005;
const SIZE_RESTORED: usize = 0;
/// Explorer 收到它会生成承载壁纸的 WorkerW（未公开消息）。
const WM_SPAWN_WORKER: u32 = 0x052C;
const SMTO_NORMAL: u32 = 0x0000;
// 桌面窗口层级只在这些系统上存在；其余平台只有空实现（见 lib.rs 的 cfg）。
#[cfg(windows)]
#[link(name = "user32")]
extern "system" {
    fn FindWindowW(class_name: *const u16, window_name: *const u16) -> Handle;
    fn FindWindowExW(
        parent: Handle,
        after: Handle,
        class_name: *const u16,
        window_name: *const u16,
    ) -> Handle;
    fn EnumWindows(callback: Option<unsafe extern "system" fn(Handle, isize) -> i32>, lparam: isize)
        -> i32;
    fn SendMessageTimeoutW(
        hwnd: Handle,
        msg: u32,
        wparam: usize,
        lparam: isize,
        flags: u32,
        timeout_ms: u32,
        result: *mut usize,
    ) -> isize;
    fn SetParent(child: Handle, parent: Handle) -> Handle;
    fn GetAncestor(hwnd: Handle, flags: u32) -> Handle;
    fn GetDesktopWindow() -> Handle;
    fn SetWindowLongPtrW(hwnd: Handle, index: i32, value: isize) -> isize;
    fn GetWindowLongPtrW(hwnd: Handle, index: i32) -> isize;
    fn SetWindowPos(
        hwnd: Handle,
        insert_after: Handle,
        x: i32,
        y: i32,
        cx: i32,
        cy: i32,
        flags: u32,
    ) -> i32;
    fn SendMessageW(hwnd: Handle, msg: u32, wparam: usize, lparam: isize) -> isize;
    fn GetClassNameW(hwnd: Handle, buffer: *mut u16, max_count: i32) -> i32;
}

/// 转成以 0 结尾的宽字符，供 Win32 的 W 系列接口使用。
fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 读取窗口类名；失败时返回空串。
fn class_name(hwnd: Handle) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buffer[..len as usize])
}

struct WorkerSearch {
    defview: Vec<u16>,
    workerw: Vec<u16>,
    found: Handle,
}

unsafe extern "system" fn enum_worker_windows(top: Handle, lparam: isize) -> i32 {
    let search = &mut *(lparam as *mut WorkerSearch);
    // 图标视图（SHELLDLL_DefView）所在的窗口，它的下一个兄弟就是壁纸层 WorkerW。
    let defview = FindWindowExW(top, std::ptr::null_mut(), search.defview.as_ptr(), std::ptr::null());
    if defview.is_null() {
        return 1;
    }
    let workerw = FindWindowExW(
        std::ptr::null_mut(),
        top,
        search.workerw.as_ptr(),
        std::ptr::null(),
    );
    if workerw.is_null() {
        return 1;
    }
    search.found = workerw;
    0
}

/// 找到承载壁纸的 WorkerW；必要时先让 Explorer 生成一个。
fn find_worker_wallpaper() -> Option<Handle> {
    let progman = unsafe { FindWindowW(wide("Progman").as_ptr(), std::ptr::null()) };
    if progman.is_null() {
        return None;
    }
    let mut result = 0usize;
    unsafe {
        SendMessageTimeoutW(
            progman,
            WM_SPAWN_WORKER,
            0,
            0,
            SMTO_NORMAL,
            1000,
            &mut result,
        );
    }

    let mut search = WorkerSearch {
        defview: wide("SHELLDLL_DefView"),
        workerw: wide("WorkerW"),
        found: std::ptr::null_mut(),
    };
    unsafe {
        EnumWindows(Some(enum_worker_windows), &mut search as *mut _ as isize);
    }
    // 少数环境（如部分远程桌面/虚拟机）没有独立的 WorkerW，退回 Progman 本身。
    if search.found.is_null() {
        Some(progman)
    } else {
        Some(search.found)
    }
}

/// 真正的父窗口；顶层窗口返回桌面窗口，而不是 null。
fn parent_of(hwnd: Handle) -> Handle {
    unsafe { GetAncestor(hwnd, GA_PARENT) }
}

/// 把窗口挂到桌面层，并从任务栏 / Alt+Tab 列表里隐去。
pub fn attach(hwnd: Handle) -> Result<(), String> {
    if hwnd.is_null() {
        return Err("窗口句柄无效".to_string());
    }
    let target = find_worker_wallpaper().ok_or_else(|| "找不到桌面窗口".to_string())?;
    unsafe {
        SetParent(hwnd, target);
    }
    let parent = parent_of(hwnd);
    if parent != target {
        return Err(format!(
            "挂到桌面层失败（目标 {:?}，实际父窗口 {:?}，其类名 {}）",
            target,
            parent,
            class_name(parent)
        ));
    }
    unsafe {
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = (style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);

        // 关键：只 SetParent 不改样式时，窗口仍是“有父窗口的顶层窗口”，
        // WebView2 的合成与命中测试都会错位（表现为内容被裁、点击无响应）。
        // 真正切成子窗口，并让系统重算非客户区。
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let next = (style & !WS_POPUP) | WS_CHILD;
        SetWindowLongPtrW(hwnd, GWL_STYLE, next);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    Ok(())
}

/// 让 WebView2 按当前窗口尺寸重新排版一次。
///
/// 窗口被重新挂载后，WebView2 里记录的还是挂载前的尺寸/合成信息，
/// 必须收到一次 `WM_SIZE` 才会按新的父窗口重算，否则会出现“内容缩放错、点不动”。
pub fn relayout(hwnd: Handle, width: u32, height: u32) {
    if hwnd.is_null() {
        return;
    }
    let lparam = (((height & 0xFFFF) << 16) | (width & 0xFFFF)) as isize;
    unsafe {
        SendMessageW(hwnd, WM_SIZE, SIZE_RESTORED, lparam);
    }
}

/// 取消钉桌面，恢复成普通顶层窗口。
pub fn detach(hwnd: Handle) -> Result<(), String> {
    if hwnd.is_null() {
        return Err("窗口句柄无效".to_string());
    }
    unsafe {
        SetParent(hwnd, std::ptr::null_mut());
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE);
        let next = (style & !WS_CHILD) | WS_POPUP;
        SetWindowLongPtrW(hwnd, GWL_STYLE, next);
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let next = (style & !WS_EX_TOOLWINDOW) | WS_EX_APPWINDOW;
        SetWindowLongPtrW(hwnd, GWL_EXSTYLE, next);
        SetWindowPos(
            hwnd,
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
        );
    }
    Ok(())
}

/// 当前是否还挂在桌面层；Explorer 重启后这里会变成 false。
pub fn is_attached(hwnd: Handle) -> bool {
    if hwnd.is_null() {
        return false;
    }
    let parent = parent_of(hwnd);
    if parent.is_null() || parent == unsafe { GetDesktopWindow() } {
        return false;
    }
    class_name(parent) == "WorkerW"
}
