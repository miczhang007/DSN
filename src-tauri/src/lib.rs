use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveTime, TimeZone, Utc};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::process::Command;
use std::sync::Mutex;
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, State};

mod data_transfer;
mod task_merge;
#[cfg(windows)]
mod window_pin;

/// 是否处于“钉在桌面”（置底）状态：窗口被激活后需要重新压回底层。
static PINNED_TO_DESKTOP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);
/// 钉住时使用的窗口不透明底色；窗口重新显示后用它补齐背景，避免露出黑底。
static PIN_BACKGROUND: Mutex<Option<(u8, u8, u8)>> = Mutex::new(None);
/// 钉住时锁定的窗口位置（物理像素）；期间任何位移都会被拉回。
static PIN_POSITION: Mutex<Option<(i32, i32)>> = Mutex::new(None);

const AUTO_START_REG_PATH: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const AUTO_START_VALUE_NAME: &str = "StickyNote";
// Local\ 前缀表示仅当前登录会话可见；进程退出时由内核释放，不会残留死锁。
// 开发版用独立互斥量，避免和已安装的正式版互相顶掉（正式版常驻开机自启）。
#[cfg(not(debug_assertions))]
const SINGLE_INSTANCE_MUTEX: &str = r"Local\DesktopStickyNote.SingleInstance";
#[cfg(debug_assertions)]
const SINGLE_INSTANCE_MUTEX: &str = r"Local\DesktopStickyNote.SingleInstance.Dev";

struct DbState {
    conn: Mutex<Connection>,
}

#[derive(Serialize)]
struct Task {
    id: String,
    owner: String,
    title: String,
    /// 简单描述：与标题一起编辑和展示，可为空。
    description: Option<String>,
    deadline_at: Option<String>,
    is_urgent: bool,
    created_at: String,
    updated_at: String,
    completed_at: Option<String>,
    archived_at: Option<String>,
    next_milestone_title: Option<String>,
    next_milestone_planned_at: Option<String>,
    recurring_setting_id: Option<String>,
    occurrence_date: Option<String>,
    is_recurring: bool,
    suspended_at: Option<String>,
    start_at: Option<String>,
    started_at: Option<String>,
    reactivated_at: Option<String>,
    status: String,
}

#[derive(Serialize)]
struct RecurringTaskSetting {
    id: String,
    owner: String,
    title: String,
    is_urgent: bool,
    date_range_type: String,
    start_date: String,
    end_date: Option<String>,
    frequency_type: String,
    weekdays: String,
    generate_time: String,
    repeat_count: i64,
    created_at: String,
    updated_at: String,
    status: String,
    voided_at: Option<String>,
}

#[derive(Serialize)]
struct RecurringSettingEvent {
    id: i64,
    setting_id: String,
    event_type: String,
    created_at: String,
}

#[derive(Serialize)]
struct Milestone {
    id: i64,
    task_id: String,
    title: String,
    planned_at: Option<String>,
    completed_at: Option<String>,
    /// 节点开始执行时间：为空表示未开始，有值且 completed_at 为空表示进行中。
    started_at: Option<String>,
    created_at: String,
    updated_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MilestoneInput {
    title: String,
    planned_at: Option<String>,
}

#[derive(Serialize)]
struct TaskEvent {
    id: i64,
    task_id: String,
    event_type: String,
    before_value: Option<String>,
    after_value: Option<String>,
    created_at: String,
}

/// 单实例保护：避免同一用户同时跑两个进程写同一个 SQLite 文件。
///
/// Windows 用命名互斥量实现；进程退出（含崩溃）时由内核释放，
/// 不会像锁文件那样留下死锁。
#[cfg(windows)]
mod single_instance {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;

    type Handle = *mut core::ffi::c_void;

    #[link(name = "kernel32")]
    extern "system" {
        fn CreateMutexW(
            attributes: *mut core::ffi::c_void,
            initial_owner: i32,
            name: *const u16,
        ) -> Handle;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn MessageBoxW(window: Handle, text: *const u16, caption: *const u16, flags: u32) -> i32;
    }

    const ERROR_ALREADY_EXISTS: u32 = 183;
    const MB_OK: u32 = 0x0000_0000;
    const MB_ICONINFORMATION: u32 = 0x0000_0040;

    pub struct InstanceGuard {
        handle: Handle,
    }

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }

    fn wide(value: &str) -> Vec<u16> {
        OsStr::new(value)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// 取得单实例锁；已有实例在运行时返回 `None`。
    pub fn acquire(name: &str) -> Option<InstanceGuard> {
        let name = wide(name);
        let handle = unsafe { CreateMutexW(null_mut(), 0, name.as_ptr()) };
        if handle.is_null() {
            // 创建失败时不阻止启动，避免误伤正常使用。
            return Some(InstanceGuard { handle });
        }
        // 必须紧接着 CreateMutexW 读取，不能被其他调用覆盖。
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            return None;
        }
        Some(InstanceGuard { handle })
    }

    /// 提示用户已有实例在运行。
    pub fn inform_already_running() {
        let text = wide("桌面便签已在运行，请使用已打开的窗口。");
        let caption = wide("桌面便签");
        unsafe {
            MessageBoxW(
                null_mut(),
                text.as_ptr(),
                caption.as_ptr(),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }
}

#[cfg(not(windows))]
mod single_instance {
    pub struct InstanceGuard;

    /// 非 Windows 平台（含 CI 的 Linux 构建）不启用单实例保护。
    pub fn acquire(_name: &str) -> Option<InstanceGuard> {
        Some(InstanceGuard)
    }

    pub fn inform_already_running() {}
}

pub fn run() {
    install_panic_logger();

    // 单实例保护：拿不到锁说明已有实例在运行，直接退出，
    // 避免两个进程同时写同一个数据库。
    let _instance_guard = match single_instance::acquire(SINGLE_INSTANCE_MUTEX) {
        Some(guard) => guard,
        None => {
            write_startup_log("检测到已有实例在运行，本次启动退出");
            single_instance::inform_already_running();
            return;
        }
    };

    let result = tauri::Builder::default()
        .setup(|app| {
            let app_data_dir = app
                .path()
                .app_data_dir()
                .map_err(|err| format!("应用初始化失败：{err}"))?;
            // 开发版用独立数据目录：既不碰正式版的数据库，也便于从空库验证迁移。
            #[cfg(debug_assertions)]
            let app_data_dir = app_data_dir.join("dev");
            fs::create_dir_all(&app_data_dir).map_err(|err| format!("应用初始化失败：{err}"))?;
            let db_path = app_data_dir.join("desktop-sticky-note.sqlite3");
            let conn = open_database(&db_path).map_err(|err| format!("无法打开数据库：{err}"))?;
            migrate(&conn).map_err(|err| format!("应用初始化失败：{err}"))?;
            initialize_progress_boost(&conn)
                .map_err(|err| format!("应用初始化失败：{err}"))?;
            app.manage(DbState {
                conn: Mutex::new(conn),
            });
            // 钉住时窗口应始终保持在所有普通窗口之下。这里在“失去焦点”时压回底层：
            // 用户从任务栏点回来时窗口会被系统抬到前面（这是找回来的唯一途径），
            // 等他切走再落回底层，既不会紧跟抢焦点，也不会赖在最上面。
            //
            // 注意：回调里只用 Win32 直接操作窗口，不调用 tauri 的窗口方法——
            // tauri 的窗口操作要回到同一个事件循环执行，在事件回调里调用会自锁，
            // 表现为“按 Win+D / 最小化后程序卡死不响应”。
            if let Some(window) = app.get_webview_window("main") {
                let window_for_event = window.clone();
                window.on_window_event(move |event| {
                    if !PINNED_TO_DESKTOP.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    #[cfg(windows)]
                    let hwnd = match window_for_event.hwnd() {
                        Ok(handle) => handle.0 as window_pin::Handle,
                        Err(_) => return,
                    };
                    #[cfg(windows)]
                    match event {
                        tauri::WindowEvent::Focused(false) => {
                            // 最小化（含 Win+D）时窗口已经不可见，不必再调层级，
                            // 避免在窗口不可见时触碰窗口状态。
                            if !window_pin::is_minimized(hwnd) {
                                window_pin::keep_bottom(hwnd);
                            }
                        }
                        // 钉住期间位置锁定：系统级挪动（Win+方向键、贴边等）也拉回原位。
                        tauri::WindowEvent::Moved(position) => {
                            if window_pin::is_minimized(hwnd) {
                                return;
                            }
                            let locked = PIN_POSITION.lock().ok().and_then(|guard| *guard);
                            if let Some((x, y)) = locked {
                                if position.x != x || position.y != y {
                                    window_pin::move_to(hwnd, x, y);
                                }
                            }
                        }
                        _ => {}
                    }
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            list_active_tasks,
            list_archived_tasks,
            list_all_archived_tasks,
            get_task,
            get_task_events,
            create_task,
            update_task,
            update_archived_task,
            add_task_progress,
            delete_task_event,
            delete_task,
            delete_archived_tasks,
            archive_task,
            suspend_task,
            activate_task,
            start_task,
            restore_archived_task,
            complete_task,
            undo_complete_task,
            reorder_tasks,
            list_milestones,
            add_milestone,
            update_milestone,
            complete_milestone,
            undo_complete_milestone,
            start_milestone,
            undo_start_milestone,
            delete_milestone,
            reorder_milestones,
            rename_category_data,
            delete_category_data,
            create_recurring_task_setting,
            list_recurring_task_settings,
            update_recurring_task_setting,
            void_recurring_task_setting,
            delete_recurring_task_setting,
            list_recurring_setting_tasks,
            list_recurring_setting_events,
            set_note_size,
            set_note_position,
            set_pin_to_desktop,
            is_pin_to_desktop,
            is_auto_start_enabled,
            set_auto_start_enabled,
            open_external_link,
            exit_app,
            data_transfer::get_data_overview,
            data_transfer::export_data,
            data_transfer::inspect_import_file,
            data_transfer::import_data,
            task_merge::merge_tasks
        ])
        .run(tauri::generate_context!());

    if let Err(error) = result {
        eprintln!("Tauri runtime failed: {error}");
        write_startup_log(&format!("Tauri runtime failed: {error}"));
    }
}

fn install_panic_logger() {
    // 保留默认 panic 输出，便于开发环境定位启动问题；同时写入本地启动日志。
    std::panic::set_hook(Box::new(|panic_info| {
        eprintln!("Unhandled panic: {panic_info}");
        write_startup_log(&format!("Unhandled panic: {panic_info}"));
    }));
}

fn write_startup_log(message: &str) {
    let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let log_dir = std::path::PathBuf::from(local_app_data).join("DesktopStickyNote");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    // 开发版单独记日志，避免和正式版混在一起排查。
    #[cfg(debug_assertions)]
    let log_path = log_dir.join("startup-dev.log");
    #[cfg(not(debug_assertions))]
    let log_path = log_dir.join("startup.log");
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(log_path) {
        let _ = writeln!(file, "{} | {message}", Utc::now().to_rfc3339());
    }
}

/// 打开本地数据库并应用连接级参数。
///
/// - `journal_mode=WAL`：读写不互相阻塞，降低后台写入与界面读取之间的锁冲突；
/// - `foreign_keys=ON`：SQLite 默认不启用外键约束，schema 里声明的约束需显式开启；
/// - `busy_timeout`：短暂锁等待，避免瞬时 SQLITE_BUSY 直接让命令失败。
fn open_database(path: &std::path::Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    configure_connection(&conn)?;
    Ok(conn)
}

fn configure_connection(conn: &Connection) -> rusqlite::Result<()> {
    // journal_mode 会返回实际生效的模式；内存库不支持 WAL，失败可忽略。
    let _ = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get::<_, String>(0));
    conn.execute_batch("PRAGMA foreign_keys=ON;")?;
    conn.busy_timeout(std::time::Duration::from_millis(5_000))?;
    Ok(())
}

/// 外链白名单：只允许 http/https，拒绝空白、控制字符与脚本伪协议。
///
/// 传入 `cmd /c start` 之前必须校验，避免 `javascript:`、`file:`
/// 这类伪协议或含分隔符的参数被当作命令执行。
fn validate_external_url(url: &str) -> Result<(), String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("链接为空".to_string());
    }
    if trimmed
        .chars()
        .any(|c| c.is_control() || c.is_whitespace())
    {
        return Err("链接包含非法字符".to_string());
    }
    let lowered = trimmed.to_ascii_lowercase();
    if !(lowered.starts_with("http://") || lowered.starts_with("https://")) {
        return Err("仅支持打开 http/https 链接".to_string());
    }
    Ok(())
}

fn place_window(window: &tauri::WebviewWindow, position: &str) -> Result<(), String> {
    let monitor = window
        .current_monitor()
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "无法获取当前显示器".to_string())?;
    let window_size = window.outer_size().map_err(|err| err.to_string())?;
    let work_area = monitor.work_area();
    let margin = 24_i32;
    let left = work_area.position.x + margin;
    let top = work_area.position.y + margin;
    let right =
        work_area.position.x + work_area.size.width as i32 - window_size.width as i32 - margin;
    let bottom =
        work_area.position.y + work_area.size.height as i32 - window_size.height as i32 - margin;
    let center_x =
        work_area.position.x + (work_area.size.width as i32 - window_size.width as i32) / 2;
    let center_y =
        work_area.position.y + (work_area.size.height as i32 - window_size.height as i32) / 2;
    let (x, y) = match position {
        "center" => (center_x, center_y),
        "bottom-right" => (right, bottom),
        "top-left" => (left, top),
        "bottom-left" => (left, bottom),
        _ => (right, top),
    };
    window
        .set_position(PhysicalPosition::new(
            x.max(work_area.position.x),
            y.max(work_area.position.y),
        ))
        .map_err(|err| err.to_string())
}

fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS tasks (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL DEFAULT 'default',
            title TEXT NOT NULL,
            deadline_at TEXT,
            is_urgent INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            completed_at TEXT,
            archived_at TEXT
            , deleted_at TEXT
        );

        CREATE TABLE IF NOT EXISTS task_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            event_type TEXT NOT NULL,
            before_value TEXT,
            after_value TEXT,
            created_at TEXT NOT NULL,
            FOREIGN KEY(task_id) REFERENCES tasks(id)
        );

        CREATE TABLE IF NOT EXISTS task_milestones (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            title TEXT NOT NULL,
            planned_at TEXT,
            completed_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            FOREIGN KEY(task_id) REFERENCES tasks(id)
        );

        CREATE TABLE IF NOT EXISTS recurring_task_settings (
            id TEXT PRIMARY KEY,
            owner TEXT NOT NULL,
            title TEXT NOT NULL,
            is_urgent INTEGER NOT NULL DEFAULT 0,
            date_range_type TEXT NOT NULL,
            start_date TEXT NOT NULL,
            end_date TEXT,
            frequency_type TEXT NOT NULL,
            weekdays TEXT NOT NULL DEFAULT '',
            generate_time TEXT NOT NULL DEFAULT '06:00',
            repeat_count INTEGER NOT NULL DEFAULT 1,
            voided_at TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS recurring_setting_events (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            setting_id TEXT NOT NULL,
            event_type TEXT NOT NULL,
            created_at TEXT NOT NULL
        );

        -- 应用级元数据：记录最近一次导入时间等无法从业务行直接推导的信息。
        CREATE TABLE IF NOT EXISTS app_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        ",
    )?;

    conn.execute_batch("ALTER TABLE tasks ADD COLUMN owner TEXT NOT NULL DEFAULT 'default';")
        .or_else(|err| {
            if is_duplicate_column_error(&err) {
                Ok(())
            } else {
                Err(err)
            }
        })?;

    conn.execute_batch("ALTER TABLE tasks ADD COLUMN sort_order INTEGER;")
        .or_else(|err| {
            if is_duplicate_column_error(&err) {
                Ok(())
            } else {
                Err(err)
            }
        })?;

    // 进行中任务临时置顶前的手工排序位置：恢复时写回，不改动其他任务的手工顺序。
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN sort_order_before_progress INTEGER;")
        .or_else(|err| {
            if is_duplicate_column_error(&err) {
                Ok(())
            } else {
                Err(err)
            }
        })?;

    conn.execute_batch("ALTER TABLE tasks ADD COLUMN recurring_setting_id TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN occurrence_date TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN deleted_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN suspended_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN start_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN started_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN reactivated_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE task_milestones ADD COLUMN sort_order INTEGER;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    // 节点“进行中”状态：记录开始执行时间，撤销进行时清空。
    conn.execute_batch("ALTER TABLE task_milestones ADD COLUMN started_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE recurring_task_settings ADD COLUMN repeat_count INTEGER NOT NULL DEFAULT 1;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    conn.execute_batch("ALTER TABLE recurring_task_settings ADD COLUMN voided_at TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;
    // 任务简单描述：v1.6 新增，历史任务为空值。
    conn.execute_batch("ALTER TABLE tasks ADD COLUMN description TEXT;")
        .or_else(|err| if is_duplicate_column_error(&err) { Ok(()) } else { Err(err) })?;

    migrate_legacy_deadlines(conn)?;
    migrate_milestone_event_types(conn)?;
    Ok(())
}

/// 历史兼容：早期“完成节点/撤销完成节点”以进度记录形式写入，现迁移为独立事件类型（仅进度类可删除），并去除 after_value 前缀保留节点名。
fn migrate_milestone_event_types(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE task_events SET event_type='milestone_completed', after_value=substr(after_value, 6)
         WHERE event_type='progress_updated' AND after_value LIKE '完成节点：%'",
        [],
    )?;
    conn.execute(
        "UPDATE task_events SET event_type='milestone_completed_undone', after_value=substr(after_value, 8)
         WHERE event_type='progress_updated' AND after_value LIKE '撤销完成节点：%'",
        [],
    )?;
    Ok(())
}

/// 将历史任务上的截止时间字段迁移为首个节点，避免升级后旧计划信息丢失。
fn migrate_legacy_deadlines(conn: &Connection) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "
        SELECT id, deadline_at
        FROM tasks
        WHERE deadline_at IS NOT NULL
          AND id NOT IN (SELECT task_id FROM task_milestones)
        ",
    )?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let legacy: Vec<(String, String)> = rows.collect::<rusqlite::Result<_>>()?;
    for (task_id, planned_at) in legacy {
        let now = now_string();
        conn.execute(
            "
            INSERT INTO task_milestones (task_id, title, planned_at, completed_at, created_at, updated_at)
            VALUES (?1, ?2, ?3, NULL, ?4, ?4)
            ",
            params![task_id, "截止时间", planned_at, now],
        )?;
    }
    Ok(())
}

/// 升级到“进行中临时置顶”规则后，对已存在的进行中任务补一次置顶初始化。
/// 只执行一次，避免用户之后手工拖拽覆盖置顶状态时又被开机重置。
fn initialize_progress_boost(conn: &Connection) -> Result<(), String> {
    let initialized: Option<String> = conn
        .query_row(
            "SELECT value FROM app_meta WHERE key = 'progress_boost_initialized'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|err| err.to_string())?;
    if initialized.is_some() {
        return Ok(());
    }

    let tasks: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare(
                "SELECT id, owner FROM tasks
                 WHERE archived_at IS NULL AND deleted_at IS NULL",
            )
            .map_err(|err| err.to_string())?;
        let rows = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(|err| err.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|err| err.to_string())?
    };
    for (task_id, owner) in tasks {
        let task = query_task(conn, &owner, &task_id)?;
        if task.status == "in_progress" {
            boost_task_progress_order(conn, &owner, &task_id)?;
        }
    }
    conn.execute(
        "INSERT INTO app_meta (key, value) VALUES ('progress_boost_initialized', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![now_string()],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
// 查询前会做定时维护：补齐当天周期任务、归档过期实例、记录到点开始的执行事件。
// 维护逻辑幂等（见 recurring_refresh_is_idempotent_across_repeated_calls），
// 因此前端轮询调用是安全的；这里刻意不拆成独立命令，避免遗漏某个入口导致任务不生成。
fn list_active_tasks(state: State<DbState>, owner: String) -> Result<Vec<Task>, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    refresh_recurring_tasks(&conn, &owner)?;
    auto_archive_completed_tasks(&conn, &owner)?;
    record_task_start_events(&conn, &owner)?;
    query_tasks(
        &conn,
        "
        SELECT t.id, t.owner, t.title, t.deadline_at, t.is_urgent, t.created_at, t.updated_at, t.completed_at, t.archived_at,
          (SELECT m.title FROM task_milestones m
            WHERE m.task_id = t.id AND m.completed_at IS NULL
            ORDER BY m.sort_order IS NULL ASC, m.sort_order ASC,
              CASE WHEN m.planned_at IS NULL THEN 1 ELSE 0 END, m.planned_at ASC, m.id ASC
            LIMIT 1),
          (SELECT m.planned_at FROM task_milestones m
            WHERE m.task_id = t.id AND m.completed_at IS NULL
            ORDER BY m.sort_order IS NULL ASC, m.sort_order ASC,
              CASE WHEN m.planned_at IS NULL THEN 1 ELSE 0 END, m.planned_at ASC, m.id ASC
            LIMIT 1),
          t.recurring_setting_id, t.occurrence_date,
          CASE WHEN t.recurring_setting_id IS NULL THEN 0 ELSE 1 END,
          t.suspended_at, t.start_at, t.deleted_at, t.started_at, t.reactivated_at, t.description
        FROM tasks t
        WHERE t.owner = ?1 AND t.archived_at IS NULL AND t.deleted_at IS NULL
        ORDER BY t.sort_order IS NULL ASC, t.sort_order ASC,
          t.is_urgent DESC,
          CASE WHEN COALESCE(
            (SELECT MIN(m.planned_at) FROM task_milestones m
              WHERE m.task_id = t.id AND m.completed_at IS NULL),
            t.deadline_at) IS NULL THEN 1 ELSE 0 END ASC,
          COALESCE(
            (SELECT MIN(m.planned_at) FROM task_milestones m
              WHERE m.task_id = t.id AND m.completed_at IS NULL),
            t.deadline_at) ASC,
          t.created_at ASC
        ",
        &owner,
    )
}

#[tauri::command]
// 同样会先做周期任务补齐与隔天自动归档，理由见 list_active_tasks。
fn list_archived_tasks(state: State<DbState>, owner: String) -> Result<Vec<Task>, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    refresh_recurring_tasks(&conn, &owner)?;
    auto_archive_completed_tasks(&conn, &owner)?;
    query_tasks(
        &conn,
        "
        SELECT t.id, t.owner, t.title, t.deadline_at, t.is_urgent, t.created_at, t.updated_at, t.completed_at, t.archived_at,
          NULL, NULL, t.recurring_setting_id, t.occurrence_date,
          CASE WHEN t.recurring_setting_id IS NULL THEN 0 ELSE 1 END,
          t.suspended_at, t.start_at, t.deleted_at, t.started_at, t.reactivated_at, t.description
        FROM tasks t
        WHERE t.owner = ?1 AND t.archived_at IS NOT NULL AND t.deleted_at IS NULL
        ORDER BY t.archived_at DESC
        ",
        &owner,
    )
}

/// 历史任务跨分类视图：先对每个出现过的分类做一次定时维护，再返回全部分类的归档任务。
#[tauri::command]
fn list_all_archived_tasks(state: State<DbState>) -> Result<Vec<Task>, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    for owner in distinct_data_owners(&conn)? {
        refresh_recurring_tasks(&conn, &owner)?;
        auto_archive_completed_tasks(&conn, &owner)?;
    }
    query_all_archived_tasks(&conn)
}

fn distinct_data_owners(conn: &Connection) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare(
            "SELECT owner FROM tasks
             UNION
             SELECT owner FROM recurring_task_settings",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())
}

fn query_all_archived_tasks(conn: &Connection) -> Result<Vec<Task>, String> {
    let mut stmt = conn
        .prepare(
            "
            SELECT t.id, t.owner, t.title, t.deadline_at, t.is_urgent, t.created_at, t.updated_at, t.completed_at, t.archived_at,
              NULL, NULL, t.recurring_setting_id, t.occurrence_date,
              CASE WHEN t.recurring_setting_id IS NULL THEN 0 ELSE 1 END,
              t.suspended_at, t.start_at, t.deleted_at, t.started_at, t.reactivated_at, t.description
            FROM tasks t
            WHERE t.archived_at IS NOT NULL AND t.deleted_at IS NULL
            ORDER BY t.archived_at DESC
            ",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt.query_map([], map_task).map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn get_task(state: State<DbState>, owner: String, task_id: String) -> Result<Task, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    auto_archive_completed_tasks(&conn, &owner)?;
    record_task_start_events(&conn, &owner)?;
    let mut stmt = conn
        .prepare(
            "
            SELECT t.id, t.owner, t.title, t.deadline_at, t.is_urgent, t.created_at, t.updated_at, t.completed_at, t.archived_at,
              (SELECT m.title FROM task_milestones m
                WHERE m.task_id = t.id AND m.completed_at IS NULL
                ORDER BY m.sort_order IS NULL ASC, m.sort_order ASC,
                  CASE WHEN m.planned_at IS NULL THEN 1 ELSE 0 END, m.planned_at ASC, m.id ASC
                LIMIT 1),
              (SELECT m.planned_at FROM task_milestones m
                WHERE m.task_id = t.id AND m.completed_at IS NULL
                ORDER BY m.sort_order IS NULL ASC, m.sort_order ASC,
                  CASE WHEN m.planned_at IS NULL THEN 1 ELSE 0 END, m.planned_at ASC, m.id ASC
                LIMIT 1),
              t.recurring_setting_id, t.occurrence_date,
              CASE WHEN t.recurring_setting_id IS NULL THEN 0 ELSE 1 END,
              t.suspended_at, t.start_at, t.deleted_at, t.started_at, t.reactivated_at, t.description
            FROM tasks t
            WHERE t.id = ?1 AND t.owner = ?2 AND t.deleted_at IS NULL
            ",
        )
        .map_err(|err| err.to_string())?;
    stmt.query_row(params![task_id, owner], map_task)
        .optional()
        .map_err(|err| err.to_string())?
        .ok_or_else(|| "任务不存在".to_string())
}

#[tauri::command]
fn get_task_events(
    state: State<DbState>,
    owner: String,
    task_id: String,
) -> Result<Vec<TaskEvent>, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let mut stmt = conn
        .prepare(
            "
            SELECT id, task_id, event_type, before_value, after_value, created_at
            FROM task_events
            WHERE task_id = ?1
              AND EXISTS (
                SELECT 1 FROM tasks
                WHERE tasks.id = task_events.task_id AND tasks.owner = ?2
              )
            ORDER BY created_at ASC, id ASC
            ",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map(params![task_id, owner], map_event)
        .map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn create_task(
    state: State<DbState>,
    owner: String,
    title: String,
    description: Option<String>,
    deadline_at: Option<String>,
    is_urgent: bool,
    start_at: Option<String>,
    milestones: Option<Vec<MilestoneInput>>,
) -> Result<Task, String> {
    let owner = normalize_owner(&owner)?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err("任务标题不能为空".to_string());
    }
    let description = normalize_description(description.as_deref())?;

    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let now = now_string();
    let id = uuid::Uuid::new_v4().to_string();
    // 新任务默认排到当前任务第一位：现有已排序的活动任务整体后移一位。
    // 进行中任务的临时负数排序（置顶占位）不参与后移，避免破坏进入前位置。
    conn.execute(
        "UPDATE tasks SET sort_order = sort_order + 1, updated_at = ?1
         WHERE owner = ?2 AND archived_at IS NULL AND deleted_at IS NULL
           AND sort_order IS NOT NULL AND sort_order >= 0",
        params![now, owner],
    )
    .map_err(|err| err.to_string())?;
    // 新任务插到 0 会让原手工排序整体后移；进行中任务的“进入前位置”也同步后移，
    // 否则它撤出后会回到错误的位置。
    conn.execute(
        "UPDATE tasks SET sort_order_before_progress = sort_order_before_progress + 1
         WHERE owner = ?1 AND sort_order < 0 AND sort_order_before_progress IS NOT NULL",
        params![owner],
    )
    .map_err(|err| err.to_string())?;
    conn.execute(
        "
        INSERT INTO tasks (id, owner, title, description, deadline_at, is_urgent, start_at, created_at, updated_at, sort_order)
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, 0)
        ",
        params![
            id,
            owner,
            trimmed_title,
            description,
            deadline_at,
            bool_to_i64(is_urgent),
            start_at,
            now
        ],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&conn, &id, "created", None, Some(trimmed_title))?;
    if let Some(task_description) = description.as_deref() {
        insert_event(&conn, &id, "description_changed", None, Some(task_description))?;
    }
    if let Some(task_deadline) = query_task(&conn, &owner, &id)?.deadline_at {
        insert_event(&conn, &id, "deadline_changed", None, Some(&task_deadline))?;
    }
    if is_urgent {
        insert_event(&conn, &id, "urgent_changed", Some("false"), Some("true"))?;
    }
    if let Some(start) = start_at.as_deref() {
        insert_event(&conn, &id, "start_at_changed", None, Some(start))?;
    }

    if let Some(items) = milestones {
        for item in items {
            let milestone_title = item.title.trim();
            if milestone_title.is_empty() {
                return Err("节点名称不能为空".to_string());
            }
            if milestone_title.chars().count() > 40 {
                return Err("节点名称不能超过 40 个字符".to_string());
            }
            let milestone_now = now_string();
            conn.execute(
                "
                INSERT INTO task_milestones (task_id, title, planned_at, completed_at, created_at, updated_at)
                VALUES (?1, ?2, ?3, NULL, ?4, ?4)
                ",
                params![id, milestone_title, item.planned_at, milestone_now],
            )
            .map_err(|err| err.to_string())?;
        }
    }

    query_task(&conn, &owner, &id)
}

#[tauri::command]
fn update_task(
    state: State<DbState>,
    owner: String,
    task_id: String,
    title: String,
    description: Option<String>,
    deadline_at: Option<String>,
    is_urgent: bool,
    start_at: Option<String>,
    new_owner: Option<String>,
) -> Result<Task, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err("任务标题不能为空".to_string());
    }
    let description = normalize_description(description.as_deref())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_some() && !task.is_recurring {
        return Err("已归档任务不能修改".to_string());
    }

    let now = now_string();
    if task.title != trimmed_title {
        insert_event(
            &conn,
            &task_id,
            "title_changed",
            Some(&task.title),
            Some(trimmed_title),
        )?;
    }
    if task.deadline_at != deadline_at {
        insert_event(
            &conn,
            &task_id,
            "deadline_changed",
            task.deadline_at.as_deref(),
            deadline_at.as_deref(),
        )?;
    }
    if task.description != description {
        insert_event(
            &conn,
            &task_id,
            "description_changed",
            task.description.as_deref(),
            description.as_deref(),
        )?;
    }
    if !task.is_recurring && task.is_urgent != is_urgent {
        insert_event(
            &conn,
            &task_id,
            "urgent_changed",
            Some(if task.is_urgent { "true" } else { "false" }),
            Some(if is_urgent { "true" } else { "false" }),
        )?;
    }
    if !task.is_recurring && task.start_at != start_at {
        insert_event(
            &conn,
            &task_id,
            "start_at_changed",
            task.start_at.as_deref(),
            start_at.as_deref(),
        )?;
    }

    conn.execute(
        "
        UPDATE tasks
        SET title = ?1, description = ?2, deadline_at = ?3, is_urgent = ?4, start_at = ?5, updated_at = ?6
        WHERE id = ?7 AND owner = ?8
        ",
        params![
            trimmed_title,
            description,
            deadline_at,
            bool_to_i64(if task.is_recurring { task.is_urgent } else { is_urgent }),
            if task.is_recurring { task.start_at.clone() } else { start_at },
            now,
            task_id,
            owner
        ],
    )
    .map_err(|err| err.to_string())?;

    // 分类迁移放在字段更新之后：前面按旧分类定位任务，迁移后按新分类返回。
    let final_owner = match new_owner.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        Some(target) => {
            let target = normalize_owner(target)?;
            change_task_owner(&conn, &owner, &task_id, &target)?;
            target
        }
        None => owner,
    };

    // 修改开始执行时间可能让任务进入/离开进行中；只在真正跨越状态时调整临时置顶，
    // 避免普通编辑把用户手工拖拽的覆盖结果重新置顶。
    let previous_status = task.status.clone();
    let updated = query_task(&conn, &final_owner, &task_id)?;
    if updated.status == "in_progress" && previous_status != "in_progress" {
        boost_task_progress_order(&conn, &final_owner, &task_id)?;
    } else if previous_status == "in_progress" && updated.status != "in_progress" {
        restore_task_progress_order(&conn, &final_owner, &task_id)?;
    }
    Ok(updated)
}

/// 把任务迁移到另一个分类：只改 tasks.owner，任务的事件/节点等数据随 task_id 一起保留。
fn change_task_owner(
    conn: &Connection,
    owner: &str,
    task_id: &str,
    new_owner: &str,
) -> Result<(), String> {
    let task = query_task(conn, owner, task_id)?;
    if task.owner == new_owner {
        return Ok(());
    }
    let affected = conn
        .execute(
            "UPDATE tasks SET owner = ?1, updated_at = ?2 WHERE id = ?3 AND owner = ?4",
            params![new_owner, now_string(), task_id, owner],
        )
        .map_err(|err| err.to_string())?;
    if affected == 0 {
        return Err("任务不存在".to_string());
    }
    insert_event(
        conn,
        task_id,
        "owner_changed",
        Some(&task.owner),
        Some(new_owner),
    )?;
    Ok(())
}

/// 已归档任务的受限编辑：只允许修改任务名称、描述与所属分类，
/// 完成/归档等状态字段保持原样，保存后不改变历史状态。
#[tauri::command]
fn update_archived_task(
    state: State<DbState>,
    owner: String,
    task_id: String,
    title: String,
    description: Option<String>,
    new_owner: Option<String>,
) -> Result<Task, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_update_archived_task(
        &conn,
        &owner,
        &task_id,
        &title,
        description.as_deref(),
        new_owner.as_deref(),
    )
}

fn apply_update_archived_task(
    conn: &Connection,
    owner: &str,
    task_id: &str,
    title: &str,
    description: Option<&str>,
    new_owner: Option<&str>,
) -> Result<Task, String> {
    let owner = normalize_owner(owner)?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err("任务标题不能为空".to_string());
    }
    if trimmed_title.chars().count() > 80 {
        return Err("任务标题不能超过 80 个字符".to_string());
    }
    let description = normalize_description(description)?;

    let task = query_task(conn, &owner, task_id)?;
    if task.archived_at.is_none() {
        return Err("只有已归档任务可以使用该编辑操作".to_string());
    }

    if task.title != trimmed_title {
        insert_event(
            conn,
            task_id,
            "title_changed",
            Some(&task.title),
            Some(trimmed_title),
        )?;
    }
    if task.description != description {
        insert_event(
            conn,
            task_id,
            "description_changed",
            task.description.as_deref(),
            description.as_deref(),
        )?;
    }
    conn.execute(
        "UPDATE tasks SET title = ?1, description = ?2, updated_at = ?3 WHERE id = ?4 AND owner = ?5",
        params![trimmed_title, description, now_string(), task_id, owner],
    )
    .map_err(|err| err.to_string())?;

    // 只迁移归属分类，不触碰 completed_at / archived_at 等状态字段。
    let final_owner = match new_owner.map(str::trim).filter(|value| !value.is_empty()) {
        Some(target) => {
            let target = normalize_owner(target)?;
            change_task_owner(conn, &owner, task_id, &target)?;
            target
        }
        None => owner,
    };
    query_task(conn, &final_owner, task_id)
}

#[tauri::command]
fn add_task_progress(
    state: State<DbState>,
    owner: String,
    task_id: String,
    progress: String,
    recorded_at: Option<String>,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let progress = progress.trim();
    if progress.is_empty() {
        return Err("进度内容不能为空".to_string());
    }
    if progress.chars().count() > 240 {
        return Err("进度内容不能超过 240 个字符".to_string());
    }

    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_some() {
        return Err("已归档任务不能维护进度".to_string());
    }
    // 支持自定义记录时间；未指定时使用当前时间。
    let event_time = recorded_at.unwrap_or_else(now_string);
    conn.execute(
        "
        INSERT INTO task_events (task_id, event_type, before_value, after_value, created_at)
        VALUES (?1, 'progress_updated', NULL, ?2, ?3)
        ",
        params![task_id, progress, event_time],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// 删除一条生命周期日志：覆盖所有事件类型（创建、状态流转、进度、节点、字段修改等），
/// 只删日志行，不改动任务与节点本身的数据。
#[tauri::command]
fn delete_task_event(
    state: State<DbState>,
    owner: String,
    task_id: String,
    event_id: i64,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_delete_task_event(&conn, &owner, &task_id, event_id)
}

fn apply_delete_task_event(
    conn: &Connection,
    owner: &str,
    task_id: &str,
    event_id: i64,
) -> Result<(), String> {
    // 先确认任务归属，避免跨用户删除事件。
    query_task(conn, owner, task_id)?;
    let affected = conn
        .execute(
            "DELETE FROM task_events WHERE id = ?1 AND task_id = ?2",
            params![event_id, task_id],
        )
        .map_err(|err| err.to_string())?;
    if affected == 0 {
        return Err("记录不存在".to_string());
    }
    Ok(())
}

#[tauri::command]
fn complete_task(
    state: State<DbState>,
    owner: String,
    task_id: String,
    completed_at: Option<String>,
) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    let now = now_string();
    // 支持自定义完成时间；未指定时使用当前时间。
    let completed = completed_at.unwrap_or_else(|| now.clone());
    if task.archived_at.is_some() {
        // 已归档任务：仅周期任务支持从历史列表补记完成。
        if task.is_recurring && task.completed_at.is_none() {
            conn.execute(
                "UPDATE tasks SET completed_at=?1, updated_at=?2 WHERE id=?3 AND owner=?4",
                params![completed, now, task_id, owner],
            ).map_err(|err| err.to_string())?;
            insert_event(&conn, &task_id, "completed", None, None)?;
            restore_task_progress_order(&conn, &owner, &task_id)?;
        }
        return Ok(());
    }
    if task.completed_at.is_some() {
        return Ok(());
    }
    // 完成后保留在当前任务列表（划线展示），由手工归档或系统隔天自动归档移入历史。
    conn.execute(
        "
        UPDATE tasks
        SET completed_at = ?1, updated_at = ?2
        WHERE id = ?3 AND owner = ?4
        ",
        params![completed, now, task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&conn, &task_id, "completed", None, None)?;
    restore_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

#[tauri::command]
fn undo_complete_task(state: State<DbState>, owner: String, task_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    let now = now_string();
    if task.archived_at.is_some() {
        let sql = if task.is_recurring && task.occurrence_date.as_deref() != Some(&local_today_string()) {
            "UPDATE tasks SET completed_at = NULL, updated_at = ?1 WHERE id = ?2 AND owner = ?3"
        } else {
            "UPDATE tasks SET completed_at = NULL, archived_at = NULL, updated_at = ?1 WHERE id = ?2 AND owner = ?3"
        };
        conn.execute(sql, params![now, task_id, owner])
        .map_err(|err| err.to_string())?;
        insert_event(&conn, &task_id, "completion_undone", None, None)?;
        sync_task_progress_order(&conn, &owner, &task_id)?;
        return Ok(());
    }
    if task.completed_at.is_none() {
        return Ok(());
    }
    conn.execute(
        "UPDATE tasks SET completed_at = NULL, updated_at = ?1 WHERE id = ?2 AND owner = ?3",
        params![now, task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&conn, &task_id, "completion_undone", None, None)?;
    sync_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

#[tauri::command]
fn reorder_tasks(state: State<DbState>, owner: String, ordered_ids: Vec<String>) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_reorder_tasks(&conn, &owner, &ordered_ids)
}

/// 手工拖拽排序：写入新的手工顺序，同时清空“进行中临时置顶”标记。
/// 手工顺序优先级最高，因此拖拽会覆盖自动置顶；撤出时也不会再恢复旧位置。
fn apply_reorder_tasks(
    conn: &Connection,
    owner: &str,
    ordered_ids: &[String],
) -> Result<(), String> {
    let owner = normalize_owner(owner)?;
    let now = now_string();
    for (index, task_id) in ordered_ids.iter().enumerate() {
        conn.execute(
            "
            UPDATE tasks
            SET sort_order = ?1, sort_order_before_progress = NULL, updated_at = ?2
            WHERE id = ?3 AND owner = ?4 AND archived_at IS NULL
            ",
            params![index as i64, now, task_id, owner],
        )
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[tauri::command]
// 分类重命名：分类在本地数据模型里就是任务归属键 owner，改名等于批量迁移该分类下的任务。
fn rename_category_data(
    state: State<DbState>,
    old_owner: String,
    new_owner: String,
) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_rename_category_data(&conn, &old_owner, &new_owner)
}

fn apply_rename_category_data(
    conn: &Connection,
    old_owner: &str,
    new_owner: &str,
) -> Result<(), String> {
    let old_owner = normalize_owner(old_owner)?;
    let new_owner = normalize_owner(new_owner)?;
    if old_owner == new_owner {
        return Ok(());
    }

    let now = now_string();
    conn.execute(
        "
        UPDATE tasks
        SET owner = ?1, updated_at = ?2
        WHERE owner = ?3
        ",
        params![new_owner, now, old_owner],
    )
    .map_err(|err| err.to_string())?;
    // 周期规则同样以分类作为归属键，规则与自动生成实例一起改名。
    conn.execute(
        "UPDATE recurring_task_settings SET owner = ?1, updated_at = ?2 WHERE owner = ?3",
        params![new_owner, now, old_owner],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
// 删除分类：连同该分类下的任务、节点、生命周期记录与周期规则一并清除。
fn delete_category_data(state: State<DbState>, owner: String) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    conn.execute(
        "
        DELETE FROM task_events
        WHERE task_id IN (
          SELECT id FROM tasks WHERE owner = ?1
        )
        ",
        params![owner],
    )
    .map_err(|err| err.to_string())?;
    conn.execute(
        "
        DELETE FROM task_milestones
        WHERE task_id IN (
          SELECT id FROM tasks WHERE owner = ?1
        )
        ",
        params![owner],
    )
    .map_err(|err| err.to_string())?;
    conn.execute("DELETE FROM tasks WHERE owner = ?1", params![owner])
        .map_err(|err| err.to_string())?;
    conn.execute("DELETE FROM recurring_task_settings WHERE owner = ?1", params![owner])
        .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
fn archive_task(state: State<DbState>, owner: String, task_id: String, is_completed: bool) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_some() { return Ok(()); }
    let now = now_string();
    // 已完成任务归档时保留原完成时间；未完成任务按 is_completed 决定是否同时标记完成。
    let completed_at = if task.completed_at.is_some() {
        task.completed_at.clone()
    } else if is_completed {
        Some(now.clone())
    } else {
        None
    };
    conn.execute(
        "UPDATE tasks SET completed_at=?1, archived_at=?2, updated_at=?2 WHERE id=?3 AND owner=?4",
        params![completed_at, now, task_id, owner],
    ).map_err(|err| err.to_string())?;
    if is_completed && task.completed_at.is_none() {
        insert_event(&conn, &task_id, "completed", None, None)?;
    }
    insert_event(&conn, &task_id, "archived", None, None)?;
    restore_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

#[tauri::command]
fn suspend_task(state: State<DbState>, owner: String, task_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_some() || task.completed_at.is_some() {
        return Err("已完成或已归档任务不能挂起".to_string());
    }
    if task.suspended_at.is_some() {
        return Ok(());
    }
    // 挂起仅适用于待完成与进行中任务；未开始任务不能挂起。
    if task.start_at.as_deref().map(is_future_utc).unwrap_or(false) {
        return Err("未开始任务不能挂起".to_string());
    }
    let now = now_string();
    conn.execute(
        "UPDATE tasks SET suspended_at=?1, updated_at=?1 WHERE id=?2 AND owner=?3",
        params![now, task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&conn, &task_id, "suspended", None, None)?;
    restore_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

#[tauri::command]
fn activate_task(state: State<DbState>, owner: String, task_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.suspended_at.is_none() {
        return Err("只有已挂起任务可以激活".to_string());
    }
    let now = now_string();
    // 激活后变更为待完成状态；记录激活标记，避免未来任务因开始时间已过再次自动进入进行中。
    conn.execute(
        "UPDATE tasks SET suspended_at=NULL, started_at=NULL, reactivated_at=?1, updated_at=?1 WHERE id=?2 AND owner=?3",
        params![now, task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&conn, &task_id, "activated", None, None)?;
    restore_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

/// 进入「进行中」时把任务临时插到手工排序最顶部。
///
/// 正常手工排序值为非负；临时置顶统一使用负数，因此不需要挪动其他任务，
/// 撤出时能把原值精确写回。手工拖拽会重写整张列表的非负排序，从而覆盖临时置顶。
fn boost_task_progress_order(
    conn: &Connection,
    owner: &str,
    task_id: &str,
) -> Result<(), String> {
    let current: Option<Option<i64>> = conn
        .query_row(
            "SELECT sort_order FROM tasks WHERE id = ?1 AND owner = ?2",
            params![task_id, owner],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()
        .map_err(|err| err.to_string())?;
    let Some(current_rank) = current else {
        return Err("任务不存在".to_string());
    };
    // 已经是临时置顶状态（负数）时不重复记录，避免覆盖进入前的位置。
    if current_rank.is_some_and(|value| value < 0) {
        return Ok(());
    }

    let min_rank: Option<i64> = conn
        .query_row(
            "SELECT MIN(sort_order) FROM tasks
             WHERE owner = ?1 AND archived_at IS NULL AND deleted_at IS NULL
               AND sort_order IS NOT NULL",
            params![owner],
            |row| row.get(0),
        )
        .map_err(|err| err.to_string())?;
    let top_rank = min_rank.map_or(-1, |value| value.min(0) - 1);
    conn.execute(
        "UPDATE tasks
         SET sort_order_before_progress = sort_order, sort_order = ?1, updated_at = ?2
         WHERE id = ?3 AND owner = ?4",
        params![top_rank, now_string(), task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// 撤出「进行中」时恢复进入前的手工排序位置（可能为空，回到自动排序区）。
fn restore_task_progress_order(
    conn: &Connection,
    owner: &str,
    task_id: &str,
) -> Result<(), String> {
    let row: Option<(Option<i64>, Option<i64>)> = conn
        .query_row(
            "SELECT sort_order, sort_order_before_progress
             FROM tasks WHERE id = ?1 AND owner = ?2",
            params![task_id, owner],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|err| err.to_string())?;
    let Some((current_rank, saved_rank)) = row else {
        return Err("任务不存在".to_string());
    };
    if !current_rank.is_some_and(|value| value < 0) {
        return Ok(());
    }
    conn.execute(
        "UPDATE tasks
         SET sort_order = ?1, sort_order_before_progress = NULL, updated_at = ?2
         WHERE id = ?3 AND owner = ?4",
        params![saved_rank, now_string(), task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

/// 按最新状态同步临时置顶：进行中则置顶，其他状态则恢复原手工位置。
pub(crate) fn sync_task_progress_order(
    conn: &Connection,
    owner: &str,
    task_id: &str,
) -> Result<(), String> {
    let task = query_task(conn, owner, task_id)?;
    if task.archived_at.is_none() && task.status == "in_progress" {
        boost_task_progress_order(conn, owner, task_id)
    } else {
        restore_task_progress_order(conn, owner, task_id)
    }
}

#[tauri::command]
fn start_task(state: State<DbState>, owner: String, task_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_start_task(&conn, &owner, &task_id)
}

/// 手动标记“进行中”：写入状态后把任务临时置顶（进入前手工位置会保存，撤出时恢复）。
fn apply_start_task(conn: &Connection, owner: &str, task_id: &str) -> Result<(), String> {
    let owner = normalize_owner(owner)?;
    let task = query_task(conn, &owner, task_id)?;
    if task.archived_at.is_some() || task.completed_at.is_some() {
        return Err("已完成或已归档任务不能开始执行".to_string());
    }
    if task.suspended_at.is_some() {
        return Err("已挂起任务不能开始执行，请先激活".to_string());
    }
    if task.start_at.as_deref().map(is_future_utc).unwrap_or(false) {
        return Err("未开始任务不能手动开始执行".to_string());
    }
    if task.started_at.is_some() {
        return Ok(());
    }
    let now = now_string();
    let tx = conn.unchecked_transaction().map_err(|err| err.to_string())?;
    tx.execute(
        "UPDATE tasks SET started_at=?1, reactivated_at=NULL, updated_at=?1 WHERE id=?2 AND owner=?3",
        params![now, task_id, owner],
    )
    .map_err(|err| err.to_string())?;
    insert_event(&tx, task_id, "started", None, None)?;
    boost_task_progress_order(&tx, &owner, task_id)?;
    tx.commit().map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
fn restore_archived_task(state: State<DbState>, owner: String, task_id: String, action: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_none() { return Ok(()); }
    let recurring_overdue = task.is_recurring && !recurring_task_is_current(&conn, &task)?;
    let now = now_string();
    match action.as_str() {
        "undo_completion_only" if task.completed_at.is_some() => {
            // 仅撤销完成，保留归档状态（任务仍留在历史列表）。
            conn.execute("UPDATE tasks SET completed_at=NULL, updated_at=?1 WHERE id=?2 AND owner=?3", params![now, task_id, owner]).map_err(|err| err.to_string())?;
            insert_event(&conn, &task_id, "completion_undone", None, None)?;
        }
        "undo_completion" if task.completed_at.is_some() => {
            let archived_at = if recurring_overdue { task.archived_at.clone() } else { None };
            conn.execute("UPDATE tasks SET completed_at=NULL, archived_at=?1, updated_at=?2 WHERE id=?3 AND owner=?4", params![archived_at, now, task_id, owner]).map_err(|err| err.to_string())?;
            if !recurring_overdue { conn.execute("UPDATE tasks SET archived_at=NULL WHERE id=?1", params![task_id]).map_err(|err| err.to_string())?; }
            insert_event(&conn, &task_id, "completion_undone", None, None)?;
        }
        "mark_completed" if task.completed_at.is_none() => {
            conn.execute("UPDATE tasks SET completed_at=?1, updated_at=?1 WHERE id=?2 AND owner=?3", params![now, task_id, owner]).map_err(|err| err.to_string())?;
            insert_event(&conn, &task_id, "completed", None, None)?;
        }
        "undo_archive" if task.completed_at.is_none() && !recurring_overdue => {
            conn.execute("UPDATE tasks SET archived_at=NULL, updated_at=?1 WHERE id=?2 AND owner=?3", params![now, task_id, owner]).map_err(|err| err.to_string())?;
            insert_event(&conn, &task_id, "archive_undone", None, None)?;
        }
        _ => return Err("当前任务状态不支持该操作".to_string()),
    }
    sync_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

fn recurring_task_is_current(conn: &Connection, task: &Task) -> Result<bool, String> {
    let Some(setting_id) = task.recurring_setting_id.as_deref() else { return Ok(true); };
    let setting = query_recurring_setting_by_id(conn, setting_id)?;
    let today = Local::now().date_naive();
    Ok(task.occurrence_date.as_deref().map(|value| value.split('#').next().unwrap_or(value) == today.to_string()).unwrap_or(false) && setting_applies_on(&setting, today))
}

#[tauri::command]
fn delete_task(state: State<DbState>, owner: String, task_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.archived_at.is_none() { return Err("只能删除已归档任务".to_string()); }
    conn.execute("UPDATE tasks SET deleted_at=?1, updated_at=?1 WHERE id=?2 AND owner=?3", params![now_string(), task_id, owner]).map_err(|err| err.to_string())?;
    insert_event(&conn, &task_id, "deleted", None, Some(&task.title))?;
    restore_task_progress_order(&conn, &owner, &task_id)?;
    Ok(())
}

/// 历史任务批量删除：一次事务内软删除多条归档任务，任一条不是已归档任务则整体回滚。
#[tauri::command]
fn delete_archived_tasks(state: State<DbState>, task_ids: Vec<String>) -> Result<usize, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_delete_archived_tasks(&conn, &task_ids)
}

fn apply_delete_archived_tasks(conn: &Connection, task_ids: &[String]) -> Result<usize, String> {
    let tx = conn.unchecked_transaction().map_err(|err| err.to_string())?;
    let now = now_string();
    let mut seen = HashSet::new();
    let mut deleted = 0usize;
    for raw_id in task_ids {
        let task_id = raw_id.trim();
        if task_id.is_empty() || !seen.insert(task_id.to_string()) {
            continue;
        }
        let record: Option<(String, String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT owner, title, archived_at, deleted_at FROM tasks WHERE id = ?1",
                params![task_id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(|err| err.to_string())?;
        let Some((owner, title, archived_at, deleted_at)) = record else {
            return Err(format!("任务不存在：{task_id}"));
        };
        if deleted_at.is_some() {
            continue;
        }
        if archived_at.is_none() {
            return Err("只能删除已归档任务".to_string());
        }
        tx.execute(
            "UPDATE tasks SET deleted_at = ?1, updated_at = ?1 WHERE id = ?2",
            params![now, task_id],
        )
        .map_err(|err| err.to_string())?;
        insert_event(&tx, task_id, "deleted", None, Some(&title))?;
        restore_task_progress_order(&tx, &owner, task_id)?;
        deleted += 1;
    }
    tx.commit().map_err(|err| err.to_string())?;
    Ok(deleted)
}

#[tauri::command]
fn create_recurring_task_setting(
    state: State<DbState>,
    owner: String,
    title: String,
    _is_urgent: bool,
    date_range_type: String,
    start_date: String,
    end_date: Option<String>,
    frequency_type: String,
    weekdays: Vec<i64>,
    generate_time: String,
    repeat_count: i64,
) -> Result<RecurringTaskSetting, String> {
    let owner = normalize_owner(&owner)?;
    validate_recurring_setting(&title, &date_range_type, &start_date, end_date.as_deref(), &frequency_type, &weekdays, &generate_time, repeat_count)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let id = uuid::Uuid::new_v4().to_string();
    let now = now_string();
    conn.execute(
        "INSERT INTO recurring_task_settings (id, owner, title, is_urgent, date_range_type, start_date, end_date, frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?12)",
        params![id, owner, title.trim(), 0_i64, date_range_type, start_date, end_date, frequency_type, weekdays_to_string(&weekdays), generate_time, repeat_count, now],
    ).map_err(|err| err.to_string())?;
    conn.execute("INSERT INTO recurring_setting_events (setting_id,event_type,created_at) VALUES (?1,'created',?2)", params![id, now]).map_err(|err| err.to_string())?;
    refresh_recurring_tasks(&conn, &owner)?;
    query_recurring_setting(&conn, &owner, &id)
}

#[tauri::command]
fn void_recurring_task_setting(state: State<DbState>, owner: String, setting_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let setting = query_recurring_setting(&conn, &owner, &setting_id)?;
    if setting.status != "生效中" { return Err("只有生效中的周期任务设置可以作废".to_string()); }
    let now = now_string();
    conn.execute("UPDATE recurring_task_settings SET voided_at=?1, updated_at=?1 WHERE id=?2 AND owner=?3", params![now, setting_id, owner]).map_err(|err| err.to_string())?;
    conn.execute("INSERT INTO recurring_setting_events (setting_id,event_type,created_at) VALUES (?1,'voided',?2)", params![setting_id, now]).map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
fn delete_recurring_task_setting(state: State<DbState>, owner: String, setting_id: String) -> Result<(), String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let setting = query_recurring_setting(&conn, &owner, &setting_id)?;
    if setting.status != "已作废" { return Err("只有已作废的周期任务规则可以删除".to_string()); }
    let active_task_count: i64 = conn.query_row("SELECT COUNT(1) FROM tasks WHERE owner=?1 AND recurring_setting_id=?2 AND deleted_at IS NULL", params![owner, setting_id], |row| row.get(0)).map_err(|err| err.to_string())?;
    if active_task_count > 0 { return Err(format!("该规则仍被 {} 条未删除任务引用，无法删除。请先处理相关任务。", active_task_count)); }
    // 软删除任务不会再出现在界面中，但会随备份导出；先解除引用，避免产生“任务引用的规则不存在”的孤儿数据。
    conn.execute(
        "UPDATE tasks SET recurring_setting_id=NULL, updated_at=?1 WHERE owner=?2 AND recurring_setting_id=?3 AND deleted_at IS NOT NULL",
        params![now_string(), owner, setting_id],
    ).map_err(|err| err.to_string())?;
    conn.execute("DELETE FROM recurring_setting_events WHERE setting_id=?1", params![setting_id]).map_err(|err| err.to_string())?;
    conn.execute("DELETE FROM recurring_task_settings WHERE id=?1 AND owner=?2", params![setting_id, owner]).map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
// 同样会先做周期任务补齐，保证规则列表页看到的实例是最新的。
fn list_recurring_task_settings(state: State<DbState>, owner: String) -> Result<Vec<RecurringTaskSetting>, String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    refresh_recurring_tasks(&conn, &owner)?;
    let mut stmt = conn.prepare(
        "SELECT id, owner, title, is_urgent, date_range_type, start_date, end_date, frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at, voided_at
         FROM recurring_task_settings WHERE owner = ?1 ORDER BY created_at DESC"
    ).map_err(|err| err.to_string())?;
    let rows = stmt.query_map(params![owner], map_recurring_setting).map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|err| err.to_string())
}

#[tauri::command]
fn update_recurring_task_setting(
    state: State<DbState>, owner: String, setting_id: String, title: String, _is_urgent: bool,
    date_range_type: String, start_date: String, end_date: Option<String>, frequency_type: String,
    weekdays: Vec<i64>, generate_time: String, repeat_count: i64, new_owner: Option<String>,
) -> Result<RecurringTaskSetting, String> {
    let owner = normalize_owner(&owner)?;
    validate_recurring_setting(&title, &date_range_type, &start_date, end_date.as_deref(), &frequency_type, &weekdays, &generate_time, repeat_count)?;
    let target_owner = match new_owner.as_deref().map(str::trim).filter(|value| !value.is_empty()) {
        Some(target) => normalize_owner(target)?,
        None => owner.clone(),
    };
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let tx = conn.unchecked_transaction().map_err(|err| err.to_string())?;
    let current = query_recurring_setting(&tx, &owner, &setting_id)?;
    if current.status == "已作废" { return Err("已作废的周期任务规则不可编辑".to_string()); }
    let affected = tx.execute(
        "UPDATE recurring_task_settings SET title=?1, is_urgent=?2, date_range_type=?3, start_date=?4, end_date=?5, frequency_type=?6, weekdays=?7, generate_time=?8, repeat_count=?9, updated_at=?10 WHERE id=?11 AND owner=?12",
        params![title.trim(), 0_i64, date_range_type, start_date, end_date, frequency_type, weekdays_to_string(&weekdays), generate_time, repeat_count, now_string(), setting_id, owner],
    ).map_err(|err| err.to_string())?;
    if affected == 0 { return Err("周期任务设置不存在".to_string()); }

    if target_owner != owner {
        // 规则改分类：规则、已生成的实例任务一起迁移，保证规则详情里的相关任务完整。
        move_recurring_setting_owner(&tx, &owner, &setting_id, &target_owner)?;
    }

    tx.execute("INSERT INTO recurring_setting_events (setting_id,event_type,created_at) VALUES (?1,'updated',?2)", params![setting_id, now_string()]).map_err(|err| err.to_string())?;
    refresh_recurring_tasks(&tx, &target_owner)?;
    tx.commit().map_err(|err| err.to_string())?;
    query_recurring_setting(&conn, &target_owner, &setting_id)
}

/// 把周期规则及其已生成的任务实例迁移到另一个分类。
/// 任务历史与生命周期事件随 task_id 保留；规则层记录一条分类变更日志。
fn move_recurring_setting_owner(
    conn: &Connection,
    owner: &str,
    setting_id: &str,
    new_owner: &str,
) -> Result<(), String> {
    let setting = query_recurring_setting(conn, owner, setting_id)?;
    if setting.owner == new_owner {
        return Ok(());
    }
    let now = now_string();
    conn.execute(
        "UPDATE recurring_task_settings SET owner = ?1, updated_at = ?2 WHERE id = ?3 AND owner = ?4",
        params![new_owner, now, setting_id, owner],
    )
    .map_err(|err| err.to_string())?;
    conn.execute(
        "UPDATE tasks SET owner = ?1, updated_at = ?2 WHERE recurring_setting_id = ?3",
        params![new_owner, now, setting_id],
    )
    .map_err(|err| err.to_string())?;
    conn.execute(
        "INSERT INTO recurring_setting_events (setting_id, event_type, created_at) VALUES (?1, 'owner_changed', ?2)",
        params![setting_id, now],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

#[tauri::command]
fn list_recurring_setting_events(state: State<DbState>, owner: String, setting_id: String) -> Result<Vec<RecurringSettingEvent>, String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    query_recurring_setting(&conn, &owner, &setting_id)?;
    let mut stmt = conn.prepare("SELECT id, setting_id, event_type, created_at FROM recurring_setting_events WHERE setting_id=?1 ORDER BY created_at ASC, id ASC").map_err(|err| err.to_string())?;
    let events = stmt.query_map(params![setting_id], |row| Ok(RecurringSettingEvent { id: row.get(0)?, setting_id: row.get(1)?, event_type: row.get(2)?, created_at: row.get(3)? })).map_err(|err| err.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(|err| err.to_string())?;
    Ok(events)
}

#[tauri::command]
fn list_recurring_setting_tasks(state: State<DbState>, owner: String, setting_id: String) -> Result<Vec<Task>, String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    query_recurring_setting(&conn, &owner, &setting_id)?;
    let mut stmt = conn.prepare(
        "SELECT id, owner, title, deadline_at, is_urgent, created_at, updated_at, completed_at, archived_at, NULL, NULL, recurring_setting_id, occurrence_date, 1, suspended_at, start_at, deleted_at, started_at, reactivated_at
         FROM tasks WHERE owner=?1 AND recurring_setting_id=?2 AND deleted_at IS NULL ORDER BY occurrence_date DESC, created_at DESC"
    ).map_err(|err| err.to_string())?;
    let rows = stmt.query_map(params![owner, setting_id], map_task).map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|err| err.to_string())
}

#[tauri::command]
fn list_milestones(
    state: State<DbState>,
    owner: String,
    task_id: String,
) -> Result<Vec<Milestone>, String> {
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let owner = normalize_owner(&owner)?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    let mut stmt = conn
        .prepare(
            "
            SELECT id, task_id, title, planned_at, completed_at, created_at, updated_at, started_at
            FROM task_milestones
            WHERE task_id = ?1
            ORDER BY sort_order IS NULL ASC, sort_order ASC,
              CASE WHEN planned_at IS NULL THEN 1 ELSE 0 END, planned_at ASC, id ASC
            ",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map(params![task_id], map_milestone)
        .map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn add_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    title: String,
    planned_at: Option<String>,
) -> Result<Milestone, String> {
    let owner = normalize_owner(&owner)?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err("节点名称不能为空".to_string());
    }
    if trimmed_title.chars().count() > 40 {
        return Err("节点名称不能超过 40 个字符".to_string());
    }

    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能添加节点".to_string());
    }

    let now = now_string();
    conn.execute(
        "
        INSERT INTO task_milestones (task_id, title, planned_at, completed_at, created_at, updated_at)
        VALUES (?1, ?2, ?3, NULL, ?4, ?4)
        ",
        params![task_id, trimmed_title, planned_at, now],
    )
    .map_err(|err| err.to_string())?;
    let milestone_id = conn.last_insert_rowid();
    insert_event(&conn, &task_id, "milestone_created", None, Some(trimmed_title))?;
    if let Some(planned) = planned_at.as_deref() {
        insert_event(&conn, &task_id, "milestone_planned_changed", None, Some(planned))?;
    }
    query_milestone(&conn, &task_id, milestone_id)
}

#[tauri::command]
fn update_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
    title: String,
    planned_at: Option<String>,
) -> Result<Milestone, String> {
    let owner = normalize_owner(&owner)?;
    let trimmed_title = title.trim();
    if trimmed_title.is_empty() {
        return Err("节点名称不能为空".to_string());
    }
    if trimmed_title.chars().count() > 40 {
        return Err("节点名称不能超过 40 个字符".to_string());
    }

    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能修改节点".to_string());
    }
    let milestone = query_milestone(&conn, &task_id, milestone_id)?;
    if milestone.completed_at.is_some() {
        return Err("已完成的节点不能修改".to_string());
    }

    let now = now_string();
    if milestone.title != trimmed_title {
        insert_event(
            &conn,
            &task_id,
            "milestone_renamed",
            Some(&milestone.title),
            Some(trimmed_title),
        )?;
    }
    if milestone.planned_at != planned_at {
        insert_event(
            &conn,
            &task_id,
            "milestone_planned_changed",
            milestone.planned_at.as_deref(),
            planned_at.as_deref(),
        )?;
    }
    conn.execute(
        "
        UPDATE task_milestones
        SET title = ?1, planned_at = ?2, updated_at = ?3
        WHERE id = ?4 AND task_id = ?5
        ",
        params![trimmed_title, planned_at, now, milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    query_milestone(&conn, &task_id, milestone_id)
}

#[tauri::command]
fn complete_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
    completed_at: Option<String>,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    let milestone = query_milestone(&conn, &task_id, milestone_id)?;
    if milestone.completed_at.is_some() {
        return Ok(());
    }
    let now = now_string();
    // 支持自定义完成时间；未指定时使用当前时间。
    let completed = completed_at.unwrap_or_else(|| now.clone());
    conn.execute(
        "
        UPDATE task_milestones
        SET completed_at = ?1, updated_at = ?2
        WHERE id = ?3 AND task_id = ?4
        ",
        params![completed, now, milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    insert_event(
        &conn,
        &task_id,
        "milestone_completed",
        None,
        Some(&milestone.title),
    )?;
    Ok(())
}

#[tauri::command]
fn undo_complete_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    let milestone = query_milestone(&conn, &task_id, milestone_id)?;
    if milestone.completed_at.is_none() {
        return Ok(());
    }
    let now = now_string();
    conn.execute(
        "
        UPDATE task_milestones
        SET completed_at = NULL, updated_at = ?1
        WHERE id = ?2 AND task_id = ?3
        ",
        params![now, milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    insert_event(
        &conn,
        &task_id,
        "milestone_completed_undone",
        None,
        Some(&milestone.title),
    )?;
    Ok(())
}

/// 节点标记为进行中：记录开始时间；已完成的节点不允许开始。
#[tauri::command]
fn start_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
) -> Result<Milestone, String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_start_milestone(&conn, &owner, &task_id, milestone_id)
}

/// 撤销节点进行中：清空开始时间，回到未开始；已完成节点不允许撤销。
#[tauri::command]
fn undo_start_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    apply_undo_start_milestone(&conn, &owner, &task_id, milestone_id)
}

fn apply_start_milestone(
    conn: &Connection,
    owner: &str,
    task_id: &str,
    milestone_id: i64,
) -> Result<Milestone, String> {
    let task = query_task(conn, owner, task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能修改节点".to_string());
    }
    let milestone = query_milestone(conn, task_id, milestone_id)?;
    if milestone.completed_at.is_some() {
        return Err("已完成的节点不能标记为进行中".to_string());
    }
    // 已是进行中：幂等返回，不重复记录事件。
    if milestone.started_at.is_some() {
        return Ok(milestone);
    }
    let now = now_string();
    conn.execute(
        "
        UPDATE task_milestones
        SET started_at = ?1, completed_at = NULL, updated_at = ?1
        WHERE id = ?2 AND task_id = ?3
        ",
        params![now, milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    insert_event(conn, task_id, "milestone_started", None, Some(&milestone.title))?;
    query_milestone(conn, task_id, milestone_id)
}

fn apply_undo_start_milestone(
    conn: &Connection,
    owner: &str,
    task_id: &str,
    milestone_id: i64,
) -> Result<(), String> {
    let task = query_task(conn, owner, task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能修改节点".to_string());
    }
    let milestone = query_milestone(conn, task_id, milestone_id)?;
    if milestone.completed_at.is_some() {
        return Err("已完成的节点不能撤销进行中".to_string());
    }
    if milestone.started_at.is_none() {
        return Ok(());
    }
    let now = now_string();
    conn.execute(
        "
        UPDATE task_milestones
        SET started_at = NULL, updated_at = ?1
        WHERE id = ?2 AND task_id = ?3
        ",
        params![now, milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    insert_event(
        conn,
        task_id,
        "milestone_start_undone",
        None,
        Some(&milestone.title),
    )?;
    Ok(())
}

#[tauri::command]
fn delete_milestone(
    state: State<DbState>,
    owner: String,
    task_id: String,
    milestone_id: i64,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能删除节点".to_string());
    }
    let milestone = query_milestone(&conn, &task_id, milestone_id)?;
    conn.execute(
        "
        DELETE FROM task_milestones
        WHERE id = ?1 AND task_id = ?2
        ",
        params![milestone_id, task_id],
    )
    .map_err(|err| err.to_string())?;
    insert_event(
        &conn,
        &task_id,
        "milestone_deleted",
        Some(&milestone.title),
        None,
    )?;
    Ok(())
}

#[tauri::command]
fn reorder_milestones(
    state: State<DbState>,
    owner: String,
    task_id: String,
    ordered_ids: Vec<i64>,
) -> Result<(), String> {
    let owner = normalize_owner(&owner)?;
    let conn = state.conn.lock().map_err(|err| err.to_string())?;
    let task = query_task(&conn, &owner, &task_id)?;
    if task.is_recurring { return Err("周期任务不支持节点".to_string()); }
    if task.archived_at.is_some() {
        return Err("已归档任务不能调整节点顺序".to_string());
    }
    let now = now_string();
    for (index, milestone_id) in ordered_ids.iter().enumerate() {
        conn.execute(
            "
            UPDATE task_milestones
            SET sort_order = ?1, updated_at = ?2
            WHERE id = ?3 AND task_id = ?4
            ",
            params![index as i64, now, milestone_id, task_id],
        )
        .map_err(|err| err.to_string())?;
    }
    Ok(())
}

#[tauri::command]
fn set_note_size(app: AppHandle, size: String) -> Result<(), String> {
    let (width, height) = match size.as_str() {
        "small" => (300.0, 420.0),
        "large" => (440.0, 640.0),
        _ => (360.0, 520.0),
    };
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;
    window
        .set_size(tauri::LogicalSize::new(width, height))
        .map_err(|err| err.to_string())
}

#[tauri::command]
fn set_note_position(app: AppHandle, position: String) -> Result<(), String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;
    place_window(&window, &position)
}

/// 把便签“钉在桌面”：压在所有普通窗口之下，并从任务栏 / Alt+Tab 隐去。
///
/// 这是降级版实现——真正的桌面层（`SetParent` 到 Progman/WorkerW）会让
/// WebView2 的合成内容消失（整窗黑），因此改为“置底 + 不占任务栏”。
/// 代价是按住 Win+D 时它会跟着一并隐藏，且窗口落在桌面上时透明区会变黑，
/// 所以钉住期间改用不透明纸张底色（见 `apply_pin_background`）。
#[tauri::command]
fn set_pin_to_desktop(
    app: AppHandle,
    enabled: bool,
    background: Option<String>,
) -> Result<bool, String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "找不到主窗口".to_string())?;
    let color = background.as_deref().and_then(parse_hex_color);
    apply_pin_to_desktop(&window, enabled, color)?;
    Ok(enabled)
}

/// 解析 `#rrggbb`；解析失败时返回 None（沿用系统默认背景）。
fn parse_hex_color(value: &str) -> Option<tauri::window::Color> {
    let hex = value.trim().trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| u8::from_str_radix(&hex[range], 16).ok();
    Some(tauri::window::Color(
        channel(0..2)?,
        channel(2..4)?,
        channel(4..6)?,
        255,
    ))
}

fn apply_pin_to_desktop(
    window: &tauri::WebviewWindow,
    enabled: bool,
    color: Option<tauri::window::Color>,
) -> Result<(), String> {
    let hwnd = window
        .hwnd()
        .map_err(|err| err.to_string())?
        .0 as window_pin::Handle;
    window_pin::apply(hwnd, enabled)?;
    apply_pin_background(window, enabled, color)?;
    PINNED_TO_DESKTOP.store(enabled, std::sync::atomic::Ordering::Relaxed);
    // 钉住后锁定当前位置：置底状态下拖动既看不见也容易拖丢，直接锁死更稳。
    let locked_position = if enabled {
        window.outer_position().ok().map(|p| (p.x, p.y))
    } else {
        None
    };
    if let Ok(mut guard) = PIN_POSITION.lock() {
        *guard = locked_position;
    }
    if !enabled {
        // 取消钉住后把窗口叫到前台，避免它仍压在所有窗口之下。
        let _ = window.set_focus();
    }
    // 通知前端同步开关与外观（钉住时切换为不透明方角样式）。
    let _ = window.emit("pin-to-desktop-changed", enabled);
    write_startup_log(&format!("钉在桌面：enabled={enabled}"));
    Ok(())
}

/// 钉住期间把窗口与 WebView 底色设为当前纸张色，取消时恢复全透明。
///
/// 便签是透明窗口；落在桌面上时透明区没有可混合的背景，会被画成黑色，
/// 形成一圈黑框。钉住时改成不透明后，黑框消失，代价是没有圆角与阴影。
fn apply_pin_background(
    window: &tauri::WebviewWindow,
    enabled: bool,
    color: Option<tauri::window::Color>,
) -> Result<(), String> {
    let background = if enabled {
        color.unwrap_or(tauri::window::Color(255, 255, 255, 255))
    } else {
        // 显式全透明：只置 None 的话，留白会残留上一次的纸色。
        tauri::window::Color(0, 0, 0, 0)
    };
    *PIN_BACKGROUND
        .lock()
        .map_err(|err| err.to_string())? = if enabled {
        Some((background.0, background.1, background.2))
    } else {
        None
    };
    window
        .set_background_color(Some(background))
        .map_err(|err| format!("设置窗口底色失败：{err}"))
}

/// 当前是否处于钉住状态；前端挂载时用它对齐开关。
#[tauri::command]
fn is_pin_to_desktop() -> bool {
    PINNED_TO_DESKTOP.load(std::sync::atomic::Ordering::Relaxed)
}

// 无边框窗口：窗口装饰由前端自绘在便签内，窗口始终保留任务栏入口，
// 不再区分「普通 / 极简」两种形态，因此这里只保留尺寸与位置两个命令。
#[tauri::command]
fn is_auto_start_enabled() -> Result<bool, String> {    let status = Command::new("reg")
        .args(["query", AUTO_START_REG_PATH, "/v", AUTO_START_VALUE_NAME])
        .status()
        .map_err(|err| format!("读取自启动状态失败：{err}"))?;
    Ok(status.success())
}

#[tauri::command]
fn set_auto_start_enabled(app: AppHandle, enabled: bool) -> Result<bool, String> {
    let status = if enabled {
        let exe_path = std::env::current_exe()
            .map_err(|err| format!("获取程序路径失败：{err}"))?
            .canonicalize()
            .map_err(|err| format!("解析程序路径失败：{err}"))?;
        let executable = exe_path
            .to_str()
            .ok_or_else(|| "程序路径包含不支持的字符".to_string())?;
        let launch_value = format!("\"{executable}\"");
        Command::new("reg")
            .args([
                "add",
                AUTO_START_REG_PATH,
                "/v",
                AUTO_START_VALUE_NAME,
                "/t",
                "REG_SZ",
                "/d",
                &launch_value,
                "/f",
            ])
            .status()
    } else {
        Command::new("reg")
            .args([
                "delete",
                AUTO_START_REG_PATH,
                "/v",
                AUTO_START_VALUE_NAME,
                "/f",
            ])
            .status()
    }
    .map_err(|err| format!("设置自启动失败：{err}"))?;

    if enabled && !status.success() {
        return Err(format!("开启自启动失败（退出码：{:?}）", status.code()));
    }
    if !enabled && !status.success() {
        return Ok(false);
    }

    app.emit("auto-start-changed", enabled)
        .map_err(|err| err.to_string())?;
    Ok(enabled)
}

#[tauri::command]
fn exit_app(app: AppHandle) {
    // 退出前先把钉住状态还原（z 序、不透明底色），避免在“压在底层 + 不透明窗口”
    // 的状态下直接结束进程，导致窗口状态没被清理。
    if PINNED_TO_DESKTOP.load(std::sync::atomic::Ordering::Relaxed) {
        if let Some(window) = app.get_webview_window("main") {
            let _ = apply_pin_to_desktop(&window, false, None);
        }
    }
    app.exit(0);
}

#[tauri::command]
fn open_external_link(url: String) -> Result<(), String> {
    validate_external_url(&url)?;
    let status = Command::new("cmd")
        .args(["/c", "start", "", &url])
        .status()
        .map_err(|err| format!("打开链接失败：{err}"))?;
    if !status.success() {
        return Err("打开链接失败".to_string());
    }
    Ok(())
}

/// 系统隔天自动归档：将前一天及更早完成的任务移入历史（保留在当前列表仅限当天）。
fn auto_archive_completed_tasks(conn: &Connection, owner: &str) -> Result<(), String> {
    let today = Local::now().date_naive();
    let mut stmt = conn
        .prepare(
            "
            SELECT id, completed_at FROM tasks
            WHERE owner = ?1 AND archived_at IS NULL AND deleted_at IS NULL AND completed_at IS NOT NULL
            ",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map(params![owner], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|err| err.to_string())?;
    let due: Vec<String> = rows
        .filter_map(|row| row.ok())
        .filter(|(_, completed_at)| {
            DateTime::parse_from_rfc3339(completed_at)
                .map(|parsed| parsed.with_timezone(&Local).date_naive() < today)
                .unwrap_or(false)
        })
        .map(|(id, _)| id)
        .collect();
    if due.is_empty() {
        return Ok(());
    }
    let now = now_string();
    for task_id in due {
        conn.execute(
            "UPDATE tasks SET archived_at = ?1, updated_at = ?1 WHERE id = ?2 AND archived_at IS NULL",
            params![now, task_id],
        )
        .map_err(|err| err.to_string())?;
        insert_event(conn, &task_id, "archived", None, Some("auto"))?;
        restore_task_progress_order(conn, owner, &task_id)?;
    }
    Ok(())
}

/// 记录“任务开始执行”生命周期事件：未来任务到达开始执行时间后自动记录一次。
fn record_task_start_events(conn: &Connection, owner: &str) -> Result<(), String> {
    let mut stmt = conn
        .prepare(
            "
            SELECT t.id, t.start_at FROM tasks t
            WHERE t.owner = ?1 AND t.archived_at IS NULL AND t.deleted_at IS NULL
              AND t.completed_at IS NULL AND t.start_at IS NOT NULL
              AND NOT EXISTS (
                SELECT 1 FROM task_events e
                WHERE e.task_id = t.id AND e.event_type = 'started'
              )
            ",
        )
        .map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map(params![owner], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|err| err.to_string())?;
    let due: Vec<(String, String)> = rows
        .filter_map(|row| row.ok())
        .filter(|(_, start_at)| {
            parse_datetime_utc(start_at)
                .map(|parsed| parsed <= Utc::now())
                .unwrap_or(false)
        })
        .collect();
    for (task_id, start_at) in due {
        insert_event(conn, &task_id, "started", None, Some(&start_at))?;
        // 未来任务到点自动变为进行中时，同样记录原手工位置并临时置顶。
        sync_task_progress_order(conn, owner, &task_id)?;
    }
    Ok(())
}

fn refresh_recurring_tasks(conn: &Connection, owner: &str) -> Result<(), String> {
    // 时间基准：调度（今天、生成时间）一律用本地时间，事件时间戳用 UTC，
    // 二者分工固定——本地日期决定"哪天生成"，UTC 只用于记录与展示换算。
    //
    // 跨日判定用 substr(occurrence_date, 1, 10) 与 YYYY-MM-DD 做字符串比较：
    // 零填充 ISO 日期的字典序等于时间序，因此该比较正确且可走索引。
    // 这条不变式由 occurrence_date_prefix_ordering_matches_calendar 测试锁定，
    // 一旦日期格式变化会被测试发现。
    let today = Local::now().date_naive();
    let today_string = today.to_string();
    let now = now_string();
    let mut past_stmt = conn.prepare(
        "SELECT id FROM tasks
         WHERE owner=?1 AND recurring_setting_id IS NOT NULL AND archived_at IS NULL AND substr(occurrence_date, 1, 10) < ?2"
    ).map_err(|err| err.to_string())?;
    let past_ids: Vec<String> = past_stmt.query_map(params![owner, today_string], |row| row.get(0))
        .map_err(|err| err.to_string())?
        .collect::<rusqlite::Result<_>>().map_err(|err| err.to_string())?;
    if !past_ids.is_empty() {
        conn.execute(
            "UPDATE tasks SET archived_at=?1, updated_at=?1
             WHERE owner=?2 AND recurring_setting_id IS NOT NULL AND archived_at IS NULL AND substr(occurrence_date, 1, 10) < ?3",
            params![now, owner, today_string],
        ).map_err(|err| err.to_string())?;
        for task_id in &past_ids {
            insert_event(conn, task_id, "archived", None, Some("auto"))?;
            restore_task_progress_order(conn, owner, task_id)?;
        }
    }
    let mut stmt = conn.prepare(
        "SELECT id, owner, title, is_urgent, date_range_type, start_date, end_date, frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at, voided_at
        FROM recurring_task_settings WHERE owner=?1 AND voided_at IS NULL"
    ).map_err(|err| err.to_string())?;
    let settings = stmt.query_map(params![owner], map_recurring_setting).map_err(|err| err.to_string())?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(|err| err.to_string())?;
    let current_time = Local::now().time();
    for setting in settings {
        if !setting_applies_on(&setting, today) || current_time < parse_generate_time(&setting.generate_time)? { continue; }
        let occurrences = if setting.frequency_type == "daily" { 1 } else { setting.repeat_count.max(1) };
        for occurrence_index in 1..=occurrences {
            let occurrence_key = if occurrences > 1 { format!("{}#{}", today_string, occurrence_index) } else { today_string.clone() };
            let existing: Option<(Option<String>,)> = conn.query_row(
                "SELECT completed_at FROM tasks WHERE recurring_setting_id=?1 AND occurrence_date=?2",
                params![setting.id, occurrence_key],
                |row| Ok((row.get(0)?,)),
            ).optional().map_err(|err| err.to_string())?;
            if let Some((completed_at,)) = existing {
                // 同一周期内严格串行：上一条未完成时，不创建下一条。
                if completed_at.is_none() { break; }
                continue;
            }
            // 只创建当前第一个缺失实例；完成后下一次刷新才会创建下一条。
            let task_title = recurring_instance_title(&setting, today, occurrence_index, occurrences);
            let inserted = conn.execute(
                "INSERT INTO tasks (id, owner, title, deadline_at, is_urgent, created_at, updated_at, recurring_setting_id, occurrence_date)
                 SELECT ?1, ?2, ?3, NULL, 0, ?4, ?4, ?5, ?6
                 WHERE NOT EXISTS (SELECT 1 FROM tasks WHERE recurring_setting_id=?5 AND occurrence_date=?6)",
                params![uuid::Uuid::new_v4().to_string(), owner, task_title, now_string(), setting.id, occurrence_key],
            ).map_err(|err| err.to_string())?;
            if inserted > 0 {
                let task_id: String = conn.query_row("SELECT id FROM tasks WHERE recurring_setting_id=?1 AND occurrence_date=?2", params![setting.id, occurrence_key], |row| row.get(0)).map_err(|err| err.to_string())?;
                insert_event(conn, &task_id, "created", None, Some(&task_title))?;
            }
        }
    }
    Ok(())
}

fn setting_applies_on(setting: &RecurringTaskSetting, date: NaiveDate) -> bool {
    if setting.voided_at.is_some() { return false; }
    let Ok(start) = NaiveDate::parse_from_str(&setting.start_date, "%Y-%m-%d") else { return false; };
    if date < start { return false; }
    if setting.date_range_type == "range" {
        let Some(end_text) = setting.end_date.as_deref() else { return false; };
        let Ok(end) = NaiveDate::parse_from_str(end_text, "%Y-%m-%d") else { return false; };
        if date > end { return false; }
    }
    match setting.frequency_type.as_str() {
        "daily" => setting.weekdays.split(',').filter_map(|v| v.parse::<u32>().ok()).any(|day| day == date.weekday().num_days_from_monday()),
        "weekly" => date.weekday() == start.weekday(),
        "monthly" => date.day() == start.day().min(28),
        _ => false,
    }
}

fn parse_generate_time(value: &str) -> Result<NaiveTime, String> {
    NaiveTime::parse_from_str(value, "%H:%M").map_err(|_| "任务生成时间格式无效".to_string())
}

fn validate_recurring_setting(title: &str, date_range_type: &str, start_date: &str, end_date: Option<&str>, frequency_type: &str, weekdays: &[i64], generate_time: &str, repeat_count: i64) -> Result<(), String> {
    if title.trim().is_empty() { return Err("任务名称不能为空".to_string()); }
    if title.chars().count() > 80 { return Err("任务名称不能超过 80 个字符".to_string()); }
    let start = NaiveDate::parse_from_str(start_date, "%Y-%m-%d").map_err(|_| "开始日期无效".to_string())?;
    if date_range_type != "long" && date_range_type != "range" { return Err("时间范围无效".to_string()); }
    if date_range_type == "range" {
        let end = end_date.ok_or_else(|| "请设置结束日期".to_string())?;
        let end = NaiveDate::parse_from_str(end, "%Y-%m-%d").map_err(|_| "结束日期无效".to_string())?;
        if end < start { return Err("结束日期不能早于开始日期".to_string()); }
    }
    if !matches!(frequency_type, "daily" | "weekly" | "monthly") { return Err("重复频率无效".to_string()); }
    if frequency_type == "daily" && (weekdays.is_empty() || weekdays.iter().any(|day| !(0..=6).contains(day))) { return Err("请至少选择一个重复日".to_string()); }
    if matches!(frequency_type, "weekly" | "monthly") && !(1..=31).contains(&repeat_count) { return Err("重复次数必须为 1 到 31".to_string()); }
    parse_generate_time(generate_time)?;
    Ok(())
}

fn recurring_instance_title(setting: &RecurringTaskSetting, date: NaiveDate, occurrence_index: i64, occurrences: i64) -> String {
    let label = match setting.frequency_type.as_str() {
        "weekly" => format!("{}年{}月第{}周", date.year(), date.month(), ((date.day0() / 7) + 1)),
        "monthly" => format!("{}年{}月", date.year(), date.month()),
        _ => date.format("%Y-%m-%d").to_string(),
    };
    if occurrences > 1 { format!("{}（{} 第{}次）", setting.title, label, occurrence_index) } else { format!("{}（{}）", setting.title, label) }
}

fn weekdays_to_string(weekdays: &[i64]) -> String {
    let mut days = weekdays.to_vec(); days.sort(); days.dedup();
    days.iter().map(i64::to_string).collect::<Vec<_>>().join(",")
}

fn local_today_string() -> String { Local::now().date_naive().to_string() }

fn query_tasks(conn: &Connection, sql: &str, owner: &str) -> Result<Vec<Task>, String> {
    let mut stmt = conn.prepare(sql).map_err(|err| err.to_string())?;
    let rows = stmt
        .query_map(params![owner], map_task)
        .map_err(|err| err.to_string())?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|err| err.to_string())
}

fn query_task(conn: &Connection, owner: &str, task_id: &str) -> Result<Task, String> {
    conn.query_row(
        "
        SELECT id, owner, title, deadline_at, is_urgent, created_at, updated_at, completed_at, archived_at,
          NULL, NULL, recurring_setting_id, occurrence_date,
          CASE WHEN recurring_setting_id IS NULL THEN 0 ELSE 1 END,
          suspended_at, start_at, deleted_at, started_at, reactivated_at, description
        FROM tasks
        WHERE id = ?1 AND owner = ?2
        ",
        params![task_id, owner],
        map_task,
    )
    .optional()
    .map_err(|err| err.to_string())?
    .ok_or_else(|| "任务不存在".to_string())
}

fn map_task(row: &rusqlite::Row) -> rusqlite::Result<Task> {
    let completed_at: Option<String> = row.get(7)?;
    let archived_at: Option<String> = row.get(8)?;
    let suspended_at: Option<String> = row.get(14)?;
    let start_at: Option<String> = row.get(15)?;
    let deleted_at: Option<String> = row.get(16)?;
    let started_at: Option<String> = row.get(17)?;
    let reactivated_at: Option<String> = row.get(18)?;
    let status = if deleted_at.is_some() {
        "deleted".to_string()
    } else if archived_at.is_some() {
        if completed_at.is_some() { "completed".to_string() } else { "uncompleted".to_string() }
    } else if completed_at.is_some() {
        "completed".to_string()
    } else if suspended_at.is_some() {
        "suspended".to_string()
    } else if start_at.as_deref().map(is_future_utc).unwrap_or(false) {
        "not_started".to_string()
    } else if started_at.is_some() || (start_at.is_some() && reactivated_at.is_none()) {
        // 已手动开始执行，或未来任务已到达开始执行时间（且未被挂起激活回待完成）
        "in_progress".to_string()
    } else {
        "pending".to_string()
    };
    Ok(Task {
        id: row.get(0)?,
        owner: row.get(1)?,
        title: row.get(2)?,
        description: row.get(19)?,
        deadline_at: row.get(3)?,
        is_urgent: row.get::<_, i64>(4)? == 1,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        completed_at,
        archived_at,
        next_milestone_title: row.get(9)?,
        next_milestone_planned_at: row.get(10)?,
        recurring_setting_id: row.get(11)?,
        occurrence_date: row.get(12)?,
        is_recurring: row.get::<_, i64>(13)? == 1,
        suspended_at,
        start_at,
        started_at,
        reactivated_at,
        status,
    })
}

fn is_future_utc(value: &str) -> bool {
    parse_datetime_utc(value)
        .map(|parsed| parsed > Utc::now())
        .unwrap_or(false)
}

/// 解析完整时间（RFC3339）或仅日期（YYYY-MM-DD，按本地当天零点）为 UTC 时间。
fn parse_datetime_utc(value: &str) -> Option<DateTime<Utc>> {
    if let Ok(parsed) = DateTime::parse_from_rfc3339(value) {
        return Some(parsed.with_timezone(&Utc));
    }
    let date = NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
    let naive = date.and_hms_opt(0, 0, 0)?;
    Some(
        Local
            .from_local_datetime(&naive)
            .earliest()
            .unwrap_or_else(|| Local.from_utc_datetime(&naive))
            .with_timezone(&Utc),
    )
}

fn map_recurring_setting(row: &rusqlite::Row) -> rusqlite::Result<RecurringTaskSetting> {
    let start_date: String = row.get(5)?;
    let end_date: Option<String> = row.get(6)?;
    let voided_at: Option<String> = row.get(13)?;
    let status = if voided_at.is_some() { "已作废".to_string() } else { match (NaiveDate::parse_from_str(&start_date, "%Y-%m-%d").ok(), end_date.as_deref().and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())) {
        (Some(start), _) if Local::now().date_naive() < start => "未开始",
        (_, Some(end)) if Local::now().date_naive() > end => "已结束",
        _ => "生效中",
    }.to_string() };
    Ok(RecurringTaskSetting { id: row.get(0)?, owner: row.get(1)?, title: row.get(2)?, is_urgent: row.get::<_, i64>(3)? == 1, date_range_type: row.get(4)?, start_date, end_date, frequency_type: row.get(7)?, weekdays: row.get(8)?, generate_time: row.get(9)?, repeat_count: row.get(10)?, created_at: row.get(11)?, updated_at: row.get(12)?, status, voided_at })
}

fn query_recurring_setting(conn: &Connection, owner: &str, setting_id: &str) -> Result<RecurringTaskSetting, String> {
    conn.query_row("SELECT id, owner, title, is_urgent, date_range_type, start_date, end_date, frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at, voided_at FROM recurring_task_settings WHERE id=?1 AND owner=?2", params![setting_id, owner], map_recurring_setting)
        .optional().map_err(|err| err.to_string())?.ok_or_else(|| "周期任务设置不存在".to_string())
}

fn query_recurring_setting_by_id(conn: &Connection, setting_id: &str) -> Result<RecurringTaskSetting, String> {
    conn.query_row("SELECT id, owner, title, is_urgent, date_range_type, start_date, end_date, frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at, voided_at FROM recurring_task_settings WHERE id=?1", params![setting_id], map_recurring_setting)
        .optional().map_err(|err| err.to_string())?.ok_or_else(|| "周期任务设置不存在".to_string())
}

fn map_event(row: &rusqlite::Row) -> rusqlite::Result<TaskEvent> {
    Ok(TaskEvent {
        id: row.get(0)?,
        task_id: row.get(1)?,
        event_type: row.get(2)?,
        before_value: row.get(3)?,
        after_value: row.get(4)?,
        created_at: row.get(5)?,
    })
}

fn query_milestone(
    conn: &Connection,
    task_id: &str,
    milestone_id: i64,
) -> Result<Milestone, String> {
    conn.query_row(
        "
        SELECT id, task_id, title, planned_at, completed_at, created_at, updated_at, started_at
        FROM task_milestones
        WHERE id = ?1 AND task_id = ?2
        ",
        params![milestone_id, task_id],
        map_milestone,
    )
    .optional()
    .map_err(|err| err.to_string())?
    .ok_or_else(|| "节点不存在".to_string())
}

fn map_milestone(row: &rusqlite::Row) -> rusqlite::Result<Milestone> {
    Ok(Milestone {
        id: row.get(0)?,
        task_id: row.get(1)?,
        title: row.get(2)?,
        planned_at: row.get(3)?,
        completed_at: row.get(4)?,
        created_at: row.get(5)?,
        updated_at: row.get(6)?,
        started_at: row.get(7)?,
    })
}

fn insert_event(
    conn: &Connection,
    task_id: &str,
    event_type: &str,
    before_value: Option<&str>,
    after_value: Option<&str>,
) -> Result<(), String> {
    conn.execute(
        "
        INSERT INTO task_events (task_id, event_type, before_value, after_value, created_at)
        VALUES (?1, ?2, ?3, ?4, ?5)
        ",
        params![task_id, event_type, before_value, after_value, now_string()],
    )
    .map_err(|err| err.to_string())?;
    Ok(())
}

fn now_string() -> String {
    Utc::now().to_rfc3339()
}

fn bool_to_i64(value: bool) -> i64 {
    if value {
        1
    } else {
        0
    }
}

fn normalize_owner(owner: &str) -> Result<String, String> {
    let trimmed = owner.trim();
    if trimmed.is_empty() {
        return Err("登录用户不能为空".to_string());
    }
    Ok(trimmed.to_string())
}

fn is_duplicate_column_error(err: &rusqlite::Error) -> bool {
    err.to_string().contains("duplicate column name")
}

/// 任务描述上限：与标题一样是单行短文本，超出直接报错而不是静默截断。
const MAX_DESCRIPTION_CHARS: usize = 200;

/// 归一化任务描述：去首尾空白，空串视为「没有描述」。
fn normalize_description(description: Option<&str>) -> Result<Option<String>, String> {
    let trimmed = description.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(format!("任务描述不能超过 {MAX_DESCRIPTION_CHARS} 个字符"));
    }
    Ok(Some(trimmed.to_string()))
}

#[cfg(test)]
mod local_hardening_tests {
    use super::*;

    fn task_order_state(conn: &Connection, task_id: &str) -> (Option<i64>, Option<i64>) {
        conn.query_row(
            "SELECT sort_order, sort_order_before_progress FROM tasks WHERE id = ?1",
            params![task_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .expect("读取任务排序状态")
    }

    fn insert_sort_task(conn: &Connection, id: &str, sort_order: Option<i64>) {
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at, sort_order)
             VALUES (?1, '工作', ?2, 0, '2026-01-01T00:00:00+00:00',
                     '2026-01-01T00:00:00+00:00', ?3)",
            params![id, format!("任务{id}"), sort_order],
        )
        .expect("写入任务");
    }

    fn recurring_setting(
        start_date: &str,
        end_date: Option<&str>,
        date_range_type: &str,
        frequency_type: &str,
        weekdays: &str,
        repeat_count: i64,
    ) -> RecurringTaskSetting {
        RecurringTaskSetting {
            id: "setting".to_string(),
            owner: "user".to_string(),
            title: "任务".to_string(),
            is_urgent: false,
            date_range_type: date_range_type.to_string(),
            start_date: start_date.to_string(),
            end_date: end_date.map(str::to_string),
            frequency_type: frequency_type.to_string(),
            weekdays: weekdays.to_string(),
            generate_time: "06:00".to_string(),
            repeat_count,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
            status: "生效中".to_string(),
            voided_at: None,
        }
    }

    #[test]
    fn external_url_allows_only_http_and_https() {
        assert!(validate_external_url("https://github.com/miczhang007/DSN").is_ok());
        assert!(validate_external_url("http://127.0.0.1:1420").is_ok());
        // 协议大小写不敏感
        assert!(validate_external_url("HTTPS://example.com/path").is_ok());
    }

    #[test]
    fn external_url_rejects_script_and_file_schemes() {
        for url in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
            "ms-settings:",
            "vbscript:msgbox(1)",
        ] {
            assert!(validate_external_url(url).is_err(), "应拒绝 {url}");
        }
    }

    #[test]
    fn external_url_rejects_blank_and_argument_injection() {
        for url in [
            "",
            "   ",
            "https://example.com & calc",
            "https://example.com\n/x",
        ] {
            assert!(validate_external_url(url).is_err(), "应拒绝 {url:?}");
        }
        // 首尾空白是允许的（调用方可能带缩进），校验前统一 trim。
        assert!(validate_external_url("  https://example.com  ").is_ok());
    }

    #[test]
    fn connection_enables_foreign_keys_and_wal() {
        let dir =
            std::env::temp_dir().join(format!("sticky-note-db-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("test.sqlite3");

        let conn = open_database(&path).expect("打开数据库");
        let journal: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .expect("读取 journal_mode");
        assert_eq!(journal.to_lowercase(), "wal");

        let foreign_keys: i64 = conn
            .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
            .expect("读取 foreign_keys");
        assert_eq!(foreign_keys, 1);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 节点“进行中”状态：开始/撤销开始可双向切换并记录事件，重复开始幂等，
    /// 已完成的节点不允许再开始或撤销进行中（操作与节点状态的关系固定在这里）。
    #[test]
    fn milestone_start_transitions_are_consistent() {
        let dir = std::env::temp_dir().join(format!(
            "sticky-note-milestone-test-{}",
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let path = dir.join("test.sqlite3");
        let conn = open_database(&path).expect("打开数据库");
        migrate(&conn).expect("初始化表结构");
        let now = "2026-01-01T00:00:00Z";

        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('t1', '分类', '任务', 0, ?1, ?1)",
            params![now],
        )
        .expect("插入任务");
        conn.execute(
            "INSERT INTO task_milestones (task_id, title, planned_at, completed_at, created_at, updated_at)
             VALUES ('t1', '节点A', NULL, NULL, ?1, ?1)",
            params![now],
        )
        .expect("插入节点");
        let milestone_id = conn.last_insert_rowid();

        let started = apply_start_milestone(&conn, "分类", "t1", milestone_id).expect("开始节点");
        assert!(started.started_at.is_some(), "开始后应记录 started_at");

        // 幂等：重复开始不重复写入事件
        apply_start_milestone(&conn, "分类", "t1", milestone_id).expect("重复开始");
        let started_events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE task_id='t1' AND event_type='milestone_started'",
                [],
                |row| row.get(0),
            )
            .expect("统计事件");
        assert_eq!(started_events, 1, "重复开始只应产生一条事件");

        apply_undo_start_milestone(&conn, "分类", "t1", milestone_id).expect("撤销进行中");
        let milestone = query_milestone(&conn, "t1", milestone_id).expect("读取节点");
        assert!(milestone.started_at.is_none(), "撤销后 started_at 应为空");

        // 已完成节点：既不能再开始，也不能撤销进行中
        conn.execute(
            "UPDATE task_milestones SET completed_at = ?1 WHERE id = ?2",
            params![now, milestone_id],
        )
        .expect("标记完成");
        assert!(apply_start_milestone(&conn, "分类", "t1", milestone_id).is_err());
        assert!(apply_undo_start_milestone(&conn, "分类", "t1", milestone_id).is_err());

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生命周期日志删除：所有事件类型都可删除，只删日志行；跨任务/不存在的记录报错。
    #[test]
    fn task_event_deletion_covers_all_event_types() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('t1', '分类', '任务', 0, ?1, ?1), ('t2', '分类', '别的任务', 0, ?1, ?1)",
            params![now],
        )
        .expect("插入任务");
        for (task_id, event_type) in [
            ("t1", "created"),
            ("t1", "suspended"),
            ("t1", "progress_updated"),
            ("t2", "created"),
        ] {
            insert_event(&conn, task_id, event_type, None, Some("内容")).expect("插入事件");
        }

        // 创建/挂起/进度等任意类型都可以删除
        let created_id: i64 = conn
            .query_row(
                "SELECT id FROM task_events WHERE task_id='t1' AND event_type='created'",
                [],
                |row| row.get(0),
            )
            .expect("读取创建事件");
        apply_delete_task_event(&conn, "分类", "t1", created_id).expect("删除创建日志");
        let remaining: i64 = conn
            .query_row("SELECT COUNT(*) FROM task_events WHERE id=?1", params![created_id], |row| row.get(0))
            .expect("统计删除结果");
        assert_eq!(remaining, 0, "日志行应被删除");

        let suspended_id: i64 = conn
            .query_row(
                "SELECT id FROM task_events WHERE task_id='t1' AND event_type='suspended'",
                [],
                |row| row.get(0),
            )
            .expect("读取挂起事件");
        apply_delete_task_event(&conn, "分类", "t1", suspended_id).expect("删除挂起日志");

        // 不存在的记录、或不属于该任务的事件都要报错
        assert!(apply_delete_task_event(&conn, "分类", "t1", 999_999).is_err());
        let other_task_event: i64 = conn
            .query_row(
                "SELECT id FROM task_events WHERE task_id='t2'",
                [],
                |row| row.get(0),
            )
            .expect("读取其他任务事件");
        assert!(apply_delete_task_event(&conn, "分类", "t1", other_task_event).is_err());
    }

    /// 任务分类迁移：只改归属分类，任务的事件与节点数据随任务一起保留，并记录分类变更事件。
    #[test]
    fn task_category_move_keeps_history() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        let now = "2026-01-01T00:00:00Z";
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('t1', '工作', '任务', 0, ?1, ?1)",
            params![now],
        )
        .expect("插入任务");
        conn.execute(
            "INSERT INTO task_milestones (task_id, title, created_at, updated_at)
             VALUES ('t1', '节点', ?1, ?1)",
            params![now],
        )
        .expect("插入节点");
        insert_event(&conn, "t1", "created", None, None).expect("插入创建事件");

        change_task_owner(&conn, "工作", "t1", "学习").expect("迁移分类");
        let task = query_task(&conn, "学习", "t1").expect("读取迁移后的任务");
        assert_eq!(task.owner, "学习", "任务应归属新分类");
        assert!(query_task(&conn, "工作", "t1").is_err(), "旧分类下不应再查到该任务");

        // 事件与节点仍挂在同一个 task_id 上（历史随任务迁移）
        let events: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE task_id='t1'",
                [],
                |row| row.get(0),
            )
            .expect("统计事件");
        assert_eq!(events, 2, "创建事件 + 分类变更事件都应保留");
        let milestones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_milestones WHERE task_id='t1'",
                [],
                |row| row.get(0),
            )
            .expect("统计节点");
        assert_eq!(milestones, 1, "节点应随任务保留");
        let event_type: String = conn
            .query_row(
                "SELECT event_type FROM task_events WHERE task_id='t1' ORDER BY id DESC LIMIT 1",
                [],
                |row| row.get(0),
            )
            .expect("读取最新事件");
        assert_eq!(event_type, "owner_changed");

        // 迁移到相同分类是幂等的，不重复写日志
        change_task_owner(&conn, "学习", "t1", "学习").expect("同分类迁移");
        let events_after: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM task_events WHERE task_id='t1'",
                [],
                |row| row.get(0),
            )
            .expect("统计事件");
        assert_eq!(events_after, 2);
    }

    /// 跨日归档依赖「ISO 日期的字典序等于时间序」这一不变量。
    /// 该比较目前写在 SQL 里，这里用一个真实查询把行为固定住，
    /// 避免将来改动日期格式时静默失效。
    #[test]
    fn occurrence_date_prefix_ordering_matches_calendar() {
        let conn = Connection::open_in_memory().expect("内存库");
        let today = NaiveDate::from_ymd_opt(2026, 11, 2).expect("构造日期");
        let today_text = today.to_string();

        for (occurrence, expected_before_today) in [
            ("2026-11-01", true),
            ("2026-11-01#2", true),
            ("2026-10-31#1", true),
            ("2026-11-02", false),
            ("2026-11-02#1", false),
            ("2026-11-03", false),
        ] {
            let before: bool = conn
                .query_row(
                    "SELECT substr(?1, 1, 10) < ?2",
                    params![occurrence, today_text],
                    |row| row.get(0),
                )
                .expect("比较日期");
            assert_eq!(
                before, expected_before_today,
                "occurrence={occurrence} 的跨日判定不符合预期"
            );
        }
    }

    #[test]
    fn setting_applies_on_matches_frequency_and_range() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 2).expect("构造日期");
        let weekday_index = date.weekday().num_days_from_monday().to_string();
        let other_index = ((date.weekday().num_days_from_monday() + 1) % 7).to_string();

        let daily_hit = recurring_setting("2026-01-01", None, "long", "daily", &weekday_index, 1);
        assert!(setting_applies_on(&daily_hit, date));

        let daily_miss = recurring_setting("2026-01-01", None, "long", "daily", &other_index, 1);
        assert!(!setting_applies_on(&daily_miss, date));

        // 开始日期晚于当天
        let not_started = recurring_setting("2026-12-01", None, "long", "daily", &weekday_index, 1);
        assert!(!setting_applies_on(&not_started, date));

        // 指定日期范围已结束
        let ended = recurring_setting(
            "2026-01-01",
            Some("2026-10-31"),
            "range",
            "daily",
            &weekday_index,
            1,
        );
        assert!(!setting_applies_on(&ended, date));

        // 按周：与开始日期同一个星期几
        let weekly = recurring_setting("2026-10-26", None, "long", "weekly", "", 2);
        assert_eq!(date.weekday(), NaiveDate::from_ymd_opt(2026, 10, 26).unwrap().weekday());
        assert!(setting_applies_on(&weekly, date));
    }

    /// 列表命令会顺带做「周期任务补齐 / 隔天自动归档」这类定时维护，
    /// 因此这些维护必须幂等：重复调用不能生成重复任务。
    #[test]
    fn recurring_refresh_is_idempotent_across_repeated_calls() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化 schema");

        let owner = "测试用户";
        let today = Local::now().date_naive();
        let weekday_index = today.weekday().num_days_from_monday().to_string();
        conn.execute(
            "INSERT INTO recurring_task_settings
               (id, owner, title, is_urgent, date_range_type, start_date, end_date,
                frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at)
             VALUES (?1, ?2, ?3, 0, 'long', ?4, NULL, 'daily', ?5, '00:00', 1, ?6, ?6)",
            params![
                "setting-1",
                owner,
                "每日任务",
                today.to_string(),
                weekday_index,
                now_string()
            ],
        )
        .expect("写入周期规则");

        refresh_recurring_tasks(&conn, owner).expect("首次刷新");
        let first: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE owner = ?1",
                params![owner],
                |row| row.get(0),
            )
            .expect("统计任务");
        assert_eq!(first, 1, "首次刷新应生成当天任务");

        refresh_recurring_tasks(&conn, owner).expect("再次刷新");
        let second: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE owner = ?1",
                params![owner],
                |row| row.get(0),
            )
            .expect("统计任务");
        assert_eq!(second, 1, "重复刷新不得重复生成任务");

        // 生成的任务必须挂在规则上，便于后续串行判断。
        let linked: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tasks WHERE owner = ?1 AND recurring_setting_id = 'setting-1'",
                params![owner],
                |row| row.get(0),
            )
            .expect("统计关联任务");
        assert_eq!(linked, 1);
    }

    /// 任务描述：读写都要经过归一化，长度受上限约束。
    #[test]
    fn task_description_is_normalized_and_limited() {
        assert_eq!(normalize_description(None).expect("空描述"), None);
        assert_eq!(normalize_description(Some("   ")).expect("空白描述"), None);
        assert_eq!(
            normalize_description(Some("  会议纪要  ")).expect("描述").as_deref(),
            Some("会议纪要")
        );
        let too_long = "字".repeat(MAX_DESCRIPTION_CHARS + 1);
        assert!(normalize_description(Some(&too_long)).is_err());
    }

    /// 查询路径都要带出描述字段（SELECT 列与 map_task 下标必须一致）。
    #[test]
    fn task_queries_return_description() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        conn.execute(
            "INSERT INTO tasks
               (id, owner, title, description, is_urgent, created_at, updated_at, archived_at)
             VALUES ('t1', '工作', '有描述的任务', '补充说明', 0,
                     '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00',
                     '2026-01-02T00:00:00+00:00')",
            [],
        )
        .expect("写入带描述的任务");
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('t2', '工作', '没有描述的任务', 0,
                     '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .expect("写入无描述的任务");

        let task = query_task(&conn, "工作", "t1").expect("读取任务");
        assert_eq!(task.description.as_deref(), Some("补充说明"));
        assert_eq!(
            query_task(&conn, "工作", "t2").expect("读取任务").description,
            None,
            "没有描述时应为 None 而不是空串"
        );

        let archived = query_all_archived_tasks(&conn).expect("读取归档任务");
        assert_eq!(archived.len(), 1, "只有一条归档任务");
        assert_eq!(archived[0].description.as_deref(), Some("补充说明"));
    }

    /// 已归档任务只允许改标题与分类，状态字段必须保持原样。
    #[test]
    fn archived_task_edit_only_changes_title_and_category() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        conn.execute(
            "INSERT INTO tasks
               (id, owner, title, is_urgent, created_at, updated_at, completed_at, archived_at, start_at)
             VALUES ('t1', '工作', '原标题', 1,
                     '2026-01-01T00:00:00+00:00', '2026-01-02T00:00:00+00:00',
                     '2026-01-02T00:00:00+00:00', '2026-01-03T00:00:00+00:00',
                     '2026-01-05T00:00:00+00:00')",
            [],
        )
        .expect("写入归档任务");
        insert_event(&conn, "t1", "created", None, Some("原标题")).expect("创建日志");

        let updated = apply_update_archived_task(
            &conn,
            "工作",
            "t1",
            "改名后的任务",
            Some("补充说明"),
            Some("学习"),
        )
        .expect("编辑归档任务");
        assert_eq!(updated.title, "改名后的任务");
        assert_eq!(updated.description.as_deref(), Some("补充说明"));
        assert_eq!(updated.owner, "学习");
        assert_eq!(updated.status, "completed", "保存后不应改变归档状态");
        assert_eq!(
            updated.completed_at.as_deref(),
            Some("2026-01-02T00:00:00+00:00"),
            "完成时间不应被修改"
        );
        assert_eq!(
            updated.archived_at.as_deref(),
            Some("2026-01-03T00:00:00+00:00"),
            "归档时间不应被修改"
        );
        assert!(updated.is_urgent, "其他字段不应被修改");

        let event_types: Vec<String> = {
            let mut stmt = conn
                .prepare(
                    "SELECT event_type FROM task_events WHERE task_id = 't1' ORDER BY id ASC",
                )
                .expect("查询日志");
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .expect("读取日志");
            rows.collect::<rusqlite::Result<Vec<_>>>().expect("收集日志")
        };
        assert_eq!(
            event_types,
            vec!["created", "title_changed", "description_changed", "owner_changed"]
        );

        // 未归档任务不能走归档编辑入口。
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('t2', '工作', '未归档任务', 0,
                     '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00')",
            [],
        )
        .expect("写入未归档任务");
        assert!(apply_update_archived_task(&conn, "工作", "t2", "改名", None, None).is_err());
        // 空名称无效
        assert!(apply_update_archived_task(&conn, "学习", "t1", "   ", None, None).is_err());
    }

    /// 分类重命名时，该分类下的任务与周期规则必须一起改归属。
    #[test]
    fn category_rename_moves_tasks_and_recurring_rules() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        let now = "2026-01-01T00:00:00+00:00";
        conn.execute(
            "INSERT INTO recurring_task_settings
               (id, owner, title, is_urgent, date_range_type, start_date, end_date,
                frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at)
             VALUES ('setting-1', '旧分类', '每日任务', 0, 'long', '2026-01-01', NULL,
                     'daily', '0', '06:00', 1, ?1, ?1)",
            params![now],
        )
        .expect("写入周期规则");
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at, recurring_setting_id, occurrence_date)
             VALUES ('task-1', '旧分类', '每日任务（2026-01-01）', 0, ?1, ?1, 'setting-1', '2026-01-01')",
            params![now],
        )
        .expect("写入任务");

        apply_rename_category_data(&conn, "旧分类", "新分类").expect("重命名分类");

        let task_owner: String = conn
            .query_row("SELECT owner FROM tasks WHERE id = 'task-1'", [], |row| row.get(0))
            .expect("读取任务分类");
        assert_eq!(task_owner, "新分类");
        let setting = query_recurring_setting(&conn, "新分类", "setting-1").expect("读取规则");
        assert_eq!(setting.owner, "新分类");
    }

    /// 周期规则改分类：规则与已生成实例一起迁移，后续生成的任务继承新分类。
    #[test]
    fn recurring_setting_category_move_keeps_instances_and_generation_owner() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");

        let today = Local::now().date_naive();
        let weekday_index = today.weekday().num_days_from_monday().to_string();
        let now = now_string();
        for setting_id in ["setting-1", "setting-2"] {
            conn.execute(
                "INSERT INTO recurring_task_settings
                   (id, owner, title, is_urgent, date_range_type, start_date, end_date,
                    frequency_type, weekdays, generate_time, repeat_count, created_at, updated_at)
                 VALUES (?1, '工作', '每日任务', 0, 'long', ?2, NULL,
                         'daily', ?3, '00:00', 1, ?4, ?4)",
                params![setting_id, today.to_string(), weekday_index, now],
            )
            .expect("写入周期规则");
        }
        conn.execute(
            "INSERT INTO tasks
               (id, owner, title, is_urgent, created_at, updated_at, recurring_setting_id, occurrence_date)
             VALUES ('instance-1', '工作', '已有实例', 0, ?1, ?1, 'setting-1', ?2)",
            params![now, today.to_string()],
        )
        .expect("写入周期实例");

        move_recurring_setting_owner(&conn, "工作", "setting-1", "学习").expect("迁移规则");
        let setting = query_recurring_setting(&conn, "学习", "setting-1").expect("读取迁移后的规则");
        assert_eq!(setting.owner, "学习");
        let instance_owner: String = conn
            .query_row("SELECT owner FROM tasks WHERE id = 'instance-1'", [], |row| {
                row.get(0)
            })
            .expect("读取实例分类");
        assert_eq!(instance_owner, "学习", "已生成实例应随规则迁移");

        // 把 setting-2 也迁到学习，再刷新：新生成的任务必须使用规则所属分类。
        move_recurring_setting_owner(&conn, "工作", "setting-2", "学习").expect("迁移规则2");
        refresh_recurring_tasks(&conn, "学习").expect("刷新周期任务");
        let generated_owner: String = conn
            .query_row(
                "SELECT owner FROM tasks WHERE recurring_setting_id = 'setting-2'",
                [],
                |row| row.get(0),
            )
            .expect("读取自动生成任务");
        assert_eq!(generated_owner, "学习", "自动生成任务应继承规则所属分类");
    }

    /// 历史批量删除：跨分类只删归档任务，混入未归档任务时整体回滚。
    #[test]
    fn batch_delete_archived_tasks_is_atomic_and_cross_category() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        let now = "2026-01-01T00:00:00+00:00";
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at, archived_at)
             VALUES ('archived-a', '工作', '归档A', 0, ?1, ?1, ?1),
                    ('archived-b', '学习', '归档B', 0, ?1, ?1, ?1)",
            params![now],
        )
        .expect("写入归档任务");
        conn.execute(
            "INSERT INTO tasks (id, owner, title, is_urgent, created_at, updated_at)
             VALUES ('active-c', '工作', '未归档C', 0, ?1, ?1)",
            params![now],
        )
        .expect("写入未归档任务");

        assert_eq!(query_all_archived_tasks(&conn).expect("查询历史").len(), 2);

        // 混入未归档任务：整体失败，不删除任何数据。
        assert!(apply_delete_archived_tasks(
            &conn,
            &["archived-a".to_string(), "active-c".to_string()]
        )
        .is_err());
        let deleted_count: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM tasks WHERE deleted_at IS NOT NULL",
                [],
                |row| row.get(0),
            )
            .expect("统计删除");
        assert_eq!(deleted_count, 0);

        let count = apply_delete_archived_tasks(
            &conn,
            &["archived-a".to_string(), "archived-b".to_string(), "archived-a".to_string()],
        )
        .expect("批量删除");
        assert_eq!(count, 2);
        assert!(query_all_archived_tasks(&conn).expect("查询历史").is_empty());
        let deleted_events: i64 = conn
            .query_row(
                "SELECT COUNT(1) FROM task_events WHERE event_type = 'deleted'",
                [],
                |row| row.get(0),
            )
            .expect("统计删除日志");
        assert_eq!(deleted_events, 2);
    }

    /// 进行中临时置顶：记录原手工位置，撤出后精确恢复；手工拖拽会覆盖该临时状态。
    #[test]
    fn progress_entry_boosts_and_exit_restores_manual_order() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        insert_sort_task(&conn, "task-a", Some(0));
        insert_sort_task(&conn, "task-b", Some(1));
        insert_sort_task(&conn, "task-c", Some(2));
        insert_sort_task(&conn, "task-d", None);

        apply_start_task(&conn, "工作", "task-b").expect("标记进行中");
        assert_eq!(task_order_state(&conn, "task-b"), (Some(-1), Some(1)));
        assert_eq!(task_order_state(&conn, "task-a"), (Some(0), None));
        assert_eq!(task_order_state(&conn, "task-c"), (Some(2), None));

        // 多个进行中任务依次插到最前，各自保留进入前的位置。
        apply_start_task(&conn, "工作", "task-a").expect("第二个进行中");
        assert_eq!(task_order_state(&conn, "task-a"), (Some(-2), Some(0)));
        assert_eq!(task_order_state(&conn, "task-b"), (Some(-1), Some(1)));

        // 挂起 b：恢复进入前的手工位置。
        conn.execute(
            "UPDATE tasks SET suspended_at = '2026-01-02T00:00:00+00:00' WHERE id = 'task-b'",
            [],
        )
        .expect("挂起任务");
        sync_task_progress_order(&conn, "工作", "task-b").expect("撤出进行中");
        assert_eq!(task_order_state(&conn, "task-b"), (Some(1), None));
        assert_eq!(task_order_state(&conn, "task-a"), (Some(-2), Some(0)));

        // 完成 a：同样恢复原位。
        conn.execute(
            "UPDATE tasks SET completed_at = '2026-01-02T00:00:00+00:00' WHERE id = 'task-a'",
            [],
        )
        .expect("完成任务");
        sync_task_progress_order(&conn, "工作", "task-a").expect("完成撤出");
        assert_eq!(task_order_state(&conn, "task-a"), (Some(0), None));

        // 原本没有手工排序的任务，撤出后回到空排序（自动排序区）。
        apply_start_task(&conn, "工作", "task-d").expect("无手工排序任务进行中");
        assert_eq!(task_order_state(&conn, "task-d"), (Some(-1), None));
        conn.execute(
            "UPDATE tasks SET suspended_at = '2026-01-02T00:00:00+00:00' WHERE id = 'task-d'",
            [],
        )
        .expect("挂起任务");
        sync_task_progress_order(&conn, "工作", "task-d").expect("撤出进行中");
        assert_eq!(task_order_state(&conn, "task-d"), (None, None));
    }

    /// 未来任务到点自动进行中也要临时置顶。
    #[test]
    fn auto_started_future_task_gets_progress_boost() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        insert_sort_task(&conn, "task-a", Some(3));
        conn.execute(
            "INSERT INTO tasks
               (id, owner, title, is_urgent, created_at, updated_at, start_at)
             VALUES ('future', '工作', '未来任务', 0,
                     '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00',
                     '2020-01-01T00:00:00+00:00')",
            [],
        )
        .expect("写入未来任务");

        record_task_start_events(&conn, "工作").expect("到点记录开始事件");
        let (sort_order, saved) = task_order_state(&conn, "future");
        assert!(sort_order.is_some_and(|value| value < 0), "自动进行中应临时置顶");
        assert_eq!(saved, None);
    }

    /// 手工拖拽后手工顺序优先：临时置顶被覆盖，撤出不再恢复旧位置。
    #[test]
    fn manual_reorder_overrides_progress_boost() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        insert_sort_task(&conn, "task-a", Some(0));
        insert_sort_task(&conn, "task-b", Some(1));
        insert_sort_task(&conn, "task-c", Some(2));

        apply_start_task(&conn, "工作", "task-b").expect("标记进行中");
        assert_eq!(task_order_state(&conn, "task-b"), (Some(-1), Some(1)));

        // 用户手工把 b 拖到列表中间：写入新的手工顺序并清除临时置顶。
        apply_reorder_tasks(
            &conn,
            "工作",
            &[
                "task-a".to_string(),
                "task-b".to_string(),
                "task-c".to_string(),
            ],
        )
        .expect("手工排序");
        assert_eq!(task_order_state(&conn, "task-b"), (Some(1), None));

        // 之后 b 撤出进行中，保持手工位置而不是回到进入前的 1 以外的旧值。
        conn.execute(
            "UPDATE tasks SET completed_at = '2026-01-02T00:00:00+00:00' WHERE id = 'task-b'",
            [],
        )
        .expect("完成任务");
        sync_task_progress_order(&conn, "工作", "task-b").expect("撤出进行中");
        assert_eq!(task_order_state(&conn, "task-b"), (Some(1), None));
    }

    /// 升级初始化只执行一次：之后的启动不会把用户手工拖拽结果重新置顶。
    #[test]
    fn progress_boost_initialization_is_one_time() {
        let conn = Connection::open_in_memory().expect("内存库");
        configure_connection(&conn).expect("配置连接");
        migrate(&conn).expect("初始化表结构");
        insert_sort_task(&conn, "task-a", Some(5));
        conn.execute(
            "UPDATE tasks SET started_at = '2026-01-01T00:00:00+00:00' WHERE id = 'task-a'",
            [],
        )
        .expect("设为进行中");

        initialize_progress_boost(&conn).expect("首次初始化");
        let (boosted, saved) = task_order_state(&conn, "task-a");
        assert!(boosted.is_some_and(|value| value < 0));
        assert_eq!(saved, Some(5));

        // 用户手工拖拽覆盖置顶后再启动，不应重新置顶。
        apply_reorder_tasks(&conn, "工作", &["task-a".to_string()]).expect("手工排序");
        initialize_progress_boost(&conn).expect("再次初始化");
        assert_eq!(task_order_state(&conn, "task-a"), (Some(0), None));
    }

    #[cfg(windows)]
    #[test]
    fn single_instance_blocks_a_second_acquire() {
        let name = format!("Local\\DesktopStickyNote.Test.{}", std::process::id());
        let first = single_instance::acquire(&name);
        assert!(first.is_some(), "首次应取得锁");
        assert!(single_instance::acquire(&name).is_none(), "第二次应被拒绝");
        drop(first);
        assert!(single_instance::acquire(&name).is_some(), "释放后可再次取得");
    }
}
