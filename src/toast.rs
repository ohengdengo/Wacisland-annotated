//! Windows Toast 通知监听与提示音模块。
//!
//! 本模块负责三件事：
//! 1. 监听 Windows 通知中心数据库 `wpndatabase.db`，把新出现的 toast 通知解析成
//!    [`ToastNotification`]，交给 UI 线程展示在灵动岛上；
//! 2. 解析 toast XML、从 AUMID / IconUri / AppxManifest 中提取应用图标与发送者头像；
//! 3. 用户点击通知时，通过 AUMID 或协议 URI 激活源应用，并播放提示音。
//!
//! 设计要点：
//! - 所有监听工作都在后台线程 `wacisland-toast` 中完成，UI 线程只通过
//!   `WM_APP_TOAST_RECEIVED` 消息被动唤醒，避免跨线程直接操作窗口；
//! - 读取通知数据库时不链接任何 sqlite 静态库，而是动态加载系统自带的
//!   `System32\winsqlite3.dll`，零二进制体积开销；
//! - 提示音使用 `waveOutWrite` 直接推送 PCM，避免引入 MCI / DirectShow /
//!   Media Foundation 等重型依赖。

use std::f32::consts::PI;
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::Media::Audio::{
    waveOutClose, waveOutOpen, waveOutPrepareHeader, waveOutUnprepareHeader, waveOutWrite,
    CALLBACK_NULL, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_MAPPER,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED,
    COINIT_MULTITHREADED,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::System::Registry::{
    RegGetValueW, HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, ThreadMemoryPriority, MEMORY_PRIORITY_BELOW_NORMAL,
    MEMORY_PRIORITY_INFORMATION,
};
use windows::Win32::UI::Shell::{
    ApplicationActivationManager, IApplicationActivationManager, ShellExecuteW, AO_NONE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, PostMessageW, PrivateExtractIconsW, HICON, SW_SHOWNORMAL, WM_APP,
};

use crate::config::ToastSound;
use crate::gfx::album_art::AlbumArt;
use crate::logger;

/// 自定义窗口消息：后台 toast 监听线程发现新通知后，用 `PostMessage` 通知 UI 线程。
///
/// `wParam` / `lParam` 固定为 0，真正的数据由 [`ToastController::take_latest`] 从共享槽位取出，
/// 这样可以避免跨线程传递指针，也不需要额外的消息参数编码。
pub const WM_APP_TOAST_RECEIVED: u32 = WM_APP + 21;

/// 一条已经解析完成、可直接交给 UI 渲染的 toast 通知。
///
/// 由后台监听线程构造，通过 `Arc<Mutex<...>>` 槽位传递给 UI 线程，因此所有字段都必须
/// 是 `Send + Sync` 的（图片统一用 `Arc<AlbumArt>` 共享，避免大块像素数据被反复拷贝）。
#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct ToastNotification {
    /// 通知在 `wpndatabase.db` 中的自增 Id，用来做增量去重。
    pub id: u64,
    /// 来源应用的 AUMID（Win32 应用可能是 exe 路径或 PrimaryId）。
    pub aumid: String,
    /// 点击时传给源应用的启动参数（来自 XML 的 `launch` 或 HandlerAssets 的 `LaunchArgs`）。
    pub launch: String,
    /// 激活类型，例如 `protocol` / `foreground`，决定用哪种方式拉起应用。
    pub activation_type: String,
    /// 展示用的应用名（已做过友好化处理，如 `wechat` -> `微信`）。
    pub app_name: String,
    /// 通知标题（XML 中第一个 `<text>`）。
    pub title: String,
    /// 通知正文（XML 中其余 `<text>` 用空格拼接）。
    pub body: String,
    /// 收到通知的本地时间，格式 `HH:MM`。
    pub time_label: String,
    /// 发送者头像（可选，通常是本地缓存的 png）。
    pub avatar: Option<Arc<AlbumArt>>,
    /// 头像是否按圆形裁剪（由 XML 的 `hint-crop` 决定）。
    pub avatar_circle: bool,
    /// 应用图标（可选，从 exe / UWP 包 / 注册表中提取）。
    pub app_icon: Option<Arc<AlbumArt>>,
    /// 入队时刻，用于 UI 判断通知是否已过期。
    pub received_at: Instant,
}

/// toast 监听器的控制句柄，由主程序持有。
///
/// 内部所有字段都是 `Arc`，因为 worker 线程需要与主线程共享同一份状态；
/// 句柄本身被 `Drop` 时只是置位 `stop` 标志，线程会自行退出（不做 join，避免卡住 UI）。
pub struct ToastController {
    /// 最新一条待消费的通知；worker 写、UI 线程 `take` 走。
    latest: Arc<Mutex<Option<ToastNotification>>>,
    /// 是否启用监听。关掉后 worker 只是空转休眠，不退出线程。
    enabled: Arc<AtomicBool>,
    /// 退出标志，`Drop` 时置位。
    stop: Arc<AtomicBool>,
    /// UI 窗口句柄（以 `isize` 存放以便跨线程共享，0 表示尚未注册）。
    notify_hwnd: Arc<Mutex<isize>>,
}

impl ToastController {
    /// 创建控制器并立即启动后台监听线程。
    ///
    /// - `enabled`：初始是否开启监听（对应配置里的 toast 开关）；
    /// - 线程栈固定 384 KB，够用且比默认 2 MB 更省内存（该线程没有深递归）。
    ///
    /// 注意：线程创建失败会被静默忽略（`let _ =`），此时控制器仍可用，只是收不到通知。
    pub fn start(enabled: bool) -> Self {
        let latest = Arc::new(Mutex::new(None));
        let enabled_flag = Arc::new(AtomicBool::new(enabled));
        let stop = Arc::new(AtomicBool::new(false));
        let notify_hwnd = Arc::new(Mutex::new(0isize));

        // 逐个 clone 出 Arc 交给 worker，主线程保留自己的那份句柄。
        let l_clone = Arc::clone(&latest);
        let e_clone = Arc::clone(&enabled_flag);
        let s_clone = Arc::clone(&stop);
        let h_clone = Arc::clone(&notify_hwnd);

        let _ = thread::Builder::new()
            .name("wacisland-toast".into())
            .stack_size(384 * 1024)
            .spawn(move || {
                toast_worker_loop(l_clone, e_clone, s_clone, h_clone);
            });

        Self {
            latest,
            enabled: enabled_flag,
            stop,
            notify_hwnd,
        }
    }

    /// 注册 UI 窗口句柄；worker 之后才能通过 `PostMessageW` 唤醒界面。
    ///
    /// 必须在窗口创建完成后调用，否则 worker 发现句柄为 0 会跳过通知（但数据仍会入槽）。
    pub fn set_notify_hwnd(&self, hwnd: HWND) {
        if let Ok(mut guard) = self.notify_hwnd.lock() {
            *guard = hwnd.0 as isize;
        }
    }

    /// 运行时开关监听，不需要重建线程。
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// 取走最新通知（取走后槽位变为 `None`），UI 每次收到 `WM_APP_TOAST_RECEIVED` 调一次。
    pub fn take_latest(&self) -> Option<ToastNotification> {
        self.latest.lock().ok().and_then(|mut g| g.take())
    }
}

impl Drop for ToastController {
    /// 仅置位退出标志；worker 会在下一轮轮询（≤300 ms）内自行结束。
    ///
    /// 这里刻意不 `join`：`Drop` 可能发生在 UI 线程上，阻塞等待会让关闭动作卡顿。
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// 取当前本地时间的 `HH:MM` 字符串，用作通知右上角的时间标签。
fn current_hhmm() -> String {
    unsafe {
        let st = GetLocalTime();
        format!("{:02}:{:02}", st.wHour, st.wMinute)
    }
}

/// 向 UI 窗口投递一条「有新 toast」的自定义消息。
///
/// 这里只发消息不碰 UI：worker 线程没有窗口消息泵，直接改界面会踩到跨线程访问窗口的限制，
/// 而 `PostMessageW` 是线程安全的异步投递，UI 线程在自己的消息循环里处理即可。
fn post_toast_notify(notify_hwnd: &Arc<Mutex<isize>>) {
    if let Ok(raw) = notify_hwnd.lock() {
        let ptr = *raw;
        if ptr != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(ptr as *mut _),
                    WM_APP_TOAST_RECEIVED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

// Dynamic loader for Windows' built-in System32\winsqlite3.dll (0 KB binary overhead)
//
// 以下是一组 sqlite3 C API 的函数指针类型别名。
// 之所以不直接依赖 `libsqlite3-sys`：那样会把 sqlite 静态编译进产物（几百 KB），
// 而 Windows 10/11 自带 `winsqlite3.dll`，动态取址即可，二进制零额外体积。
// 所有函数签名都按 sqlite3.h 手写，`unsafe extern "C"` 表示调用方必须保证句柄/语句有效。
type Sqlite3OpenV2 = unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type Sqlite3Close = unsafe extern "C" fn(*mut c_void) -> c_int;
type Sqlite3PrepareV2 = unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut *mut c_void, *mut *const c_char) -> c_int;
type Sqlite3Step = unsafe extern "C" fn(*mut c_void) -> c_int;
type Sqlite3Finalize = unsafe extern "C" fn(*mut c_void) -> c_int;
type Sqlite3ColumnInt64 = unsafe extern "C" fn(*mut c_void, c_int) -> i64;
type Sqlite3ColumnText = unsafe extern "C" fn(*mut c_void, c_int) -> *const u8;
type Sqlite3ColumnBytes = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type Sqlite3BusyTimeout = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;

/// sqlite3 返回码：成功。
const SQLITE_OK: c_int = 0;
/// sqlite3 返回码：`step` 取到一行数据。
const SQLITE_ROW: c_int = 100;
/// 以只读方式打开数据库，避免误写系统通知库。
const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;

/// 动态加载后的 `winsqlite3.dll` 函数表。
///
/// 生命周期：整个 worker 线程期间只 `load` 一次并复用，进程退出时随 DLL 卸载。
/// 注意：这里没有 `FreeLibrary`，因为句柄被函数指针隐式引用，提前释放会导致悬垂指针。
struct WinSqlite {
    open_v2: Sqlite3OpenV2,
    close: Sqlite3Close,
    prepare_v2: Sqlite3PrepareV2,
    step: Sqlite3Step,
    finalize: Sqlite3Finalize,
    column_int64: Sqlite3ColumnInt64,
    column_text: Sqlite3ColumnText,
    column_bytes: Sqlite3ColumnBytes,
    busy_timeout: Sqlite3BusyTimeout,
}

/// 从 `wpndatabase.db` 中查出的原始行，字段都还是未加工的字符串。
///
/// 之所以单独拆一层：SQL 只能拿到 HandlerAssets 里的原始值，XML 解析、名称友好化、
/// 图标解码都要在 Rust 侧完成，先用结构体接住再逐条处理更清晰。
struct RawToastRow {
    id: i64,
    primary_id: String,
    asset_display_name: String,
    asset_icon_uri: String,
    asset_launch_args: String,
    payload: String,
}

impl WinSqlite {
    /// 加载 `winsqlite3.dll` 并解析全部所需符号。
    ///
    /// 返回 `None` 表示系统缺少该 DLL 或符号不全（极老的 Windows 版本），调用方会关闭监听。
    /// unsafe 边界：`GetProcAddress` 返回的是 `FARPROC`，用 `transmute` 转成具体函数指针，
    /// 正确性依赖于「符号名与签名和 sqlite3.h 完全一致」这一约定。
    fn load() -> Option<Self> {
        unsafe {
            let hmod = LoadLibraryW(windows::core::w!("winsqlite3.dll")).ok()?;
            let open_v2: Sqlite3OpenV2 = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_open_v2"))?);
            let close: Sqlite3Close = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_close"))?);
            let prepare_v2: Sqlite3PrepareV2 = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_prepare_v2"))?);
            let step: Sqlite3Step = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_step"))?);
            let finalize: Sqlite3Finalize = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_finalize"))?);
            let column_int64: Sqlite3ColumnInt64 = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_column_int64"))?);
            let column_text: Sqlite3ColumnText = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_column_text"))?);
            let column_bytes: Sqlite3ColumnBytes = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_column_bytes"))?);
            let busy_timeout: Sqlite3BusyTimeout = std::mem::transmute(GetProcAddress(hmod, windows::core::s!("sqlite3_busy_timeout"))?);
            Some(Self {
                open_v2,
                close,
                prepare_v2,
                step,
                finalize,
                column_int64,
                column_text,
                column_bytes,
                busy_timeout,
            })
        }
    }

    /// 查询当前库中 toast 类通知的最大 Id，作为增量监听的基线。
    ///
    /// 启动时先取 MAX(Id)，之后只处理 Id 更大的行，避免把历史通知全部重放一遍。
    /// 返回 `None` 表示打开/查询失败（例如数据库正被系统独占）。
    fn query_max_id(&self, db_path: &Path) -> Option<i64> {
        let path_c = CString::new(db_path.to_string_lossy().as_bytes()).ok()?;
        let sql_c = CString::new("SELECT COALESCE(MAX(Id), 0) FROM Notification WHERE Type = 'toast'").ok()?;
        unsafe {
            let mut db: *mut c_void = std::ptr::null_mut();
            if (self.open_v2)(path_c.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) != SQLITE_OK || db.is_null() {
                // 打开失败时句柄仍可能非空，必须先 close 再返回，否则泄漏句柄。
                if !db.is_null() { (self.close)(db); }
                return None;
            }
            // 150ms 忙等：系统可能正在写库，短暂重试好过直接失败。
            (self.busy_timeout)(db, 150);
            let mut stmt: *mut c_void = std::ptr::null_mut();
            let mut max_id = None;
            if (self.prepare_v2)(db, sql_c.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) == SQLITE_OK && !stmt.is_null() {
                if (self.step)(stmt) == SQLITE_ROW {
                    max_id = Some((self.column_int64)(stmt, 0));
                }
                (self.finalize)(stmt);
            }
            (self.close)(db);
            max_id
        }
    }

    /// 拉取 Id 大于 `after_id` 的 toast 通知，最多 8 条。
    ///
    /// - 用 LEFT JOIN 关联 `NotificationHandler` 拿 PrimaryId（即 AUMID）；
    /// - 用相关子查询从 `HandlerAssets` 里取 DisplayName / IconUri / LaunchArgs；
    /// - `Payload` 是 BLOB，转成 TEXT 后交给 [`parse_toast_xml`] 解析；
    /// - `LIMIT 8` 是防御性上限：长时间挂起后突然涌入大量通知时，避免一次性阻塞太久。
    ///
    /// 每次查询都重新 open/close 数据库，是为了不长期占用文件句柄（系统会锁库做维护）。
    fn query_new_toasts(&self, db_path: &Path, after_id: i64) -> Vec<RawToastRow> {
        let mut results = Vec::new();
        let Ok(path_c) = CString::new(db_path.to_string_lossy().as_bytes()) else {
            return results;
        };
        let sql = format!(
            "SELECT n.Id, COALESCE(h.PrimaryId, ''), \
                    COALESCE((SELECT a.AssetValue FROM HandlerAssets a WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'DisplayName' LIMIT 1), ''), \
                    COALESCE((SELECT a.AssetValue FROM HandlerAssets a WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'IconUri' LIMIT 1), ''), \
                    COALESCE((SELECT a.AssetValue FROM HandlerAssets a WHERE a.HandlerId = n.HandlerId AND a.AssetKey = 'LaunchArgs' LIMIT 1), ''), \
                    COALESCE(CAST(n.Payload AS TEXT), '') \
             FROM Notification n \
             LEFT JOIN NotificationHandler h ON n.HandlerId = h.RecordId \
             WHERE n.Type = 'toast' AND n.Id > {} \
             ORDER BY n.Id ASC LIMIT 8",
            after_id
        );
        let Ok(sql_c) = CString::new(sql) else {
            return results;
        };
        unsafe {
            let mut db: *mut c_void = std::ptr::null_mut();
            if (self.open_v2)(path_c.as_ptr(), &mut db, SQLITE_OPEN_READONLY, std::ptr::null()) != SQLITE_OK || db.is_null() {
                if !db.is_null() { (self.close)(db); }
                return results;
            }
            (self.busy_timeout)(db, 150);
            let mut stmt: *mut c_void = std::ptr::null_mut();
            if (self.prepare_v2)(db, sql_c.as_ptr(), -1, &mut stmt, std::ptr::null_mut()) == SQLITE_OK && !stmt.is_null() {
                // 逐行 step 直到不再是 SQLITE_ROW；DONE / 错误都会退出循环。
                while (self.step)(stmt) == SQLITE_ROW {
                    results.push(RawToastRow {
                        id: (self.column_int64)(stmt, 0),
                        // 下面 5 列都是 TEXT，统一走 col_string 做安全拷贝。
                        primary_id: self.col_string(stmt, 1),
                        asset_display_name: self.col_string(stmt, 2),
                        asset_icon_uri: self.col_string(stmt, 3),
                        asset_launch_args: self.col_string(stmt, 4),
                        payload: self.col_string(stmt, 5),
                    });
                }
                (self.finalize)(stmt);
            }
            (self.close)(db);
        }
        results
    }

    /// 读取某一列的文本值（不拷贝 sqlite 内部缓冲区的所有权）。
    ///
    /// unsafe 边界：`column_text` 返回的指针有效期只到下一次 `step` / `finalize`，
    /// 因此必须在本函数内立刻拷成 `String`；`column_bytes` 给出的是 UTF-8 字节数（不含结尾 0）。
    /// 优先按「长度 + from_utf8_lossy」处理，可以容忍非 0 结尾的 BLOB 文本。
    unsafe fn col_string(&self, stmt: *mut c_void, col: c_int) -> String {
        let ptr = (self.column_text)(stmt, col);
        if ptr.is_null() {
            return String::new();
        }
        let len = (self.column_bytes)(stmt, col);
        if len > 0 {
            let slice = std::slice::from_raw_parts(ptr, len as usize);
            String::from_utf8_lossy(slice).into_owned()
        } else {
            CStr::from_ptr(ptr as *const c_char).to_string_lossy().into_owned()
        }
    }
}

/// 拼出当前用户的通知中心数据库路径，不存在则返回 `None`。
///
/// 路径固定为 `%LOCALAPPDATA%\Microsoft\Windows\Notifications\wpndatabase.db`，
/// 这是 Windows 10/11 存放所有 toast 的官方位置。
fn wpndatabase_path() -> Option<PathBuf> {
    let local_app_data = std::env::var_os("LOCALAPPDATA")?;
    let p = PathBuf::from(local_app_data)
        .join("Microsoft")
        .join("Windows")
        .join("Notifications")
        .join("wpndatabase.db");
    p.exists().then_some(p)
}

/// 取文件的「体积 + 修改时间」作为变更指纹。
///
/// 监听线程用它判断数据库是否被写入：比直接轮询 `SELECT MAX(Id)` 便宜得多，
/// 只有指纹变化时才真正开库查询。文件不存在时返回 `(0, None)`。
fn file_stamp(path: &Path) -> (u64, Option<SystemTime>) {
    std::fs::metadata(path)
        .map(|m| (m.len(), m.modified().ok()))
        .unwrap_or((0, None))
}

/// 还原 XML 里最常见的 5 个实体（`&amp;` / `&lt;` / `&gt;` / `&quot;` / `&apos;`）。
///
/// 只做这一层轻量替换，不引入完整 XML 解析器：toast 模板结构非常固定，
/// 手工扫描 `<toast>` / `<text>` / `<image>` 足够，且能省掉一个依赖。
fn unescape_xml(s: &str) -> String {
    s.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

/// 从注册表读一个 REG_SZ 字符串值。
///
/// 采用「先问长度、再分配缓冲」的两段式调用（第一次传 `None` 取所需字节数），
/// 这是 Win32 注册表 API 的标准用法，避免缓冲区不够导致截断。
/// 返回前会按第一个 NUL 截断并 trim，空串一律当作 `None`。
fn read_registry_string(root: HKEY, subkey: &str, value: &str) -> Option<String> {
    let subkey_w = windows::core::HSTRING::from(subkey);
    let value_w = windows::core::HSTRING::from(value);
    let mut size: u32 = 0;
    unsafe {
        if RegGetValueW(root, &subkey_w, &value_w, RRF_RT_REG_SZ, None, None, Some(&mut size)).is_err() || size < 2 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        if RegGetValueW(
            root,
            &subkey_w,
            &value_w,
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast()),
            Some(&mut size),
        )
        .is_err()
        {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        let s = String::from_utf16_lossy(&buf[..len]).trim().to_string();
        (!s.is_empty()).then_some(s)
    }
}

/// 按 AUMID 到注册表里查应用的显示名与图标路径。
///
/// 先查 HKCU 再查 HKLM：用户级注册通常覆盖系统级（安装型应用会写 HKCU）。
/// 返回 `(DisplayName, IconUri)`，任一项都可能为 `None`。
fn lookup_aumid_registry(primary_id: &str) -> (Option<String>, Option<String>) {
    if primary_id.trim().is_empty() {
        return (None, None);
    }
    let key = format!("Software\\Classes\\AppUserModelId\\{}", primary_id.trim());
    let name = read_registry_string(HKEY_CURRENT_USER, &key, "DisplayName")
        .or_else(|| read_registry_string(HKEY_LOCAL_MACHINE, &key, "DisplayName"));
    let icon = read_registry_string(HKEY_CURRENT_USER, &key, "IconUri")
        .or_else(|| read_registry_string(HKEY_LOCAL_MACHINE, &key, "IconUri"));
    (name, icon)
}

/// 从一段 XML 起始标签里取出某个属性的值，同时支持双引号和单引号。
///
/// 例如 `tag` 为 ` launch="abc" `、`attr` 为 `launch` 时返回 `abc`（已做实体还原）。
fn extract_xml_attr(tag: &str, attr: &str) -> Option<String> {
    let needle = format!("{}=\"", attr);
    if let Some(pos) = tag.find(&needle) {
        let rest = &tag[pos + needle.len()..];
        if let Some(end) = rest.find('"') {
            return Some(unescape_xml(&rest[..end]));
        }
    }
    let needle_sq = format!("{}='", attr);
    if let Some(pos) = tag.find(&needle_sq) {
        let rest = &tag[pos + needle_sq.len()..];
        if let Some(end) = rest.find('\'') {
            return Some(unescape_xml(&rest[..end]));
        }
    }
    None
}

/// Extracts `<toast launch="..." activationType="...">`, `<text>`, and sender avatar from Toast XML.
///
/// 返回值依次为：`(标题, 正文, 头像地址, 头像是否圆形, launch 参数, 激活类型)`。
///
/// 解析策略是「手写游标扫描」而非 DOM：
/// - 第一个 `<text>` 当标题，其余拼接成正文；
/// - `<image>` 中 `placement="appLogoOverride"` 视为发送者头像，
///   `hint-crop="none"` 表示方形（否则圆形）；其余非 hero 图作为兜底头像；
/// - `<toast>` 上的 `launch` / `activationType` 用于后续激活应用。
///
/// 注意：`texts` 里的空串已被过滤，避免标题位置被空行占掉。
fn parse_toast_xml(xml: &str) -> (String, String, Option<String>, bool, String, String) {
    let mut launch = String::new();
    let mut activation_type = String::new();
    if let Some(pos) = xml.find("<toast") {
        let rest = &xml[pos + 6..];
        if let Some(end) = rest.find('>') {
            let tag = &rest[..end];
            launch = extract_xml_attr(tag, "launch").unwrap_or_default();
            activation_type = extract_xml_attr(tag, "activationType").unwrap_or_default();
        }
    }

    let mut texts: Vec<String> = Vec::new();
    let mut rest = xml;
    while let Some(start_tag) = rest.find("<text") {
        rest = &rest[start_tag + 5..];
        let Some(tag_end) = rest.find('>') else { break };
        if tag_end > 0 && rest.as_bytes()[tag_end - 1] == b'/' {
            rest = &rest[tag_end + 1..];
            continue;
        }
        rest = &rest[tag_end + 1..];
        let Some(close_tag) = rest.find("</text>") else { break };
        let inner = unescape_xml(rest[..close_tag].trim());
        if !inner.is_empty() {
            texts.push(inner);
        }
        rest = &rest[close_tag + 7..];
    }

    let mut avatar_src: Option<String> = None;
    let mut avatar_circle = true;
    let mut fallback_img: Option<String> = None;
    let mut img_rest = xml;
    while let Some(start_tag) = img_rest.find("<image") {
        img_rest = &img_rest[start_tag + 6..];
        let Some(tag_end) = img_rest.find('>') else { break };
        let tag = &img_rest[..tag_end];
        if let Some(src) = extract_xml_attr(tag, "src") {
            let placement = extract_xml_attr(tag, "placement").unwrap_or_default();
            let crop = extract_xml_attr(tag, "hint-crop").unwrap_or_default();
            if placement.eq_ignore_ascii_case("appLogoOverride") {
                avatar_src = Some(src);
                avatar_circle = !crop.eq_ignore_ascii_case("none");
                break;
            } else if fallback_img.is_none() && !placement.eq_ignore_ascii_case("hero") {
                fallback_img = Some(src);
            }
        }
        img_rest = &img_rest[tag_end + 1..];
    }

    let mut it = texts.into_iter();
    let title = it.next().unwrap_or_default();
    let body = it.collect::<Vec<_>>().join(" ");
    (title, body, avatar_src.or(fallback_img), avatar_circle, launch, activation_type)
}

/// 把 XML 里的图片 URI 规范成本地文件路径。
///
/// - 网络地址（http/https）直接放弃：不想让 UI 线程去联网下载头像；
/// - 去掉 `file:///` 前缀，把 `%20` 还原成空格、`/` 统一成 `\`；
/// - 只有确实存在且是普通文件时才返回，防止路径穿越或指向目录。
fn normalize_local_image_path(uri: &str) -> Option<PathBuf> {
    let trimmed = uri.trim();
    if trimmed.is_empty() || trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("file:///")
        .or_else(|| trimmed.strip_prefix("file://"))
        .unwrap_or(trimmed);
    // Basic percent-decoding for spaces (%20) and forward slashes
    let decoded = stripped.replace("%20", " ").replace('/', "\\");
    let path = PathBuf::from(decoded);
    path.is_file().then_some(path)
}

/// 读本地图片文件并解码成 `AlbumArt`。
///
/// 8 MB 上限是防御性的：toast 头像通常只有几十 KB，超大文件多半是异常数据，
/// 直接拒绝可以避免解码时分配巨量内存。
fn decode_local_image(uri: &str) -> Option<Arc<AlbumArt>> {
    let path = normalize_local_image_path(uri)?;
    let bytes = std::fs::read(&path).ok()?;
    if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    AlbumArt::decode(&bytes).ok().map(Arc::new)
}

/// 用 `PrivateExtractIconsW` 直接从 exe/dll/ico 里抠出 64x64 图标。
///
/// 相比 `SHGetFileInfo`，这个 API 不会连带加载 Shell 的 XAML/缩略图组件，
/// 内存和启动开销都小很多。`PrivateExtractIconsW` 要求路径为定长 260 的宽字符缓冲，
/// 因此这里手工构造 `[u16; 260]`；拿到的 HICON 转成位图后必须 `DestroyIcon` 释放。
fn extract_exe_icon(path: &str) -> Option<Arc<AlbumArt>> {
    let utf16: Vec<u16> = path.encode_utf16().collect();
    if utf16.is_empty() || utf16.len() >= 260 {
        return None;
    }
    let mut path_buf = [0u16; 260];
    path_buf[..utf16.len()].copy_from_slice(&utf16);
    unsafe {
        let mut hicons = [HICON::default()];
        let mut icon_id = 0u32;
        let count = PrivateExtractIconsW(
            &path_buf,
            0,
            64,
            64,
            Some(&mut hicons),
            Some(&mut icon_id),
            0,
        );
        if count == 0 || count == u32::MAX || hicons[0].is_invalid() {
            return None;
        }
        let art = AlbumArt::from_hicon(hicons[0]).map(Arc::new);
        let _ = DestroyIcon(hicons[0]);
        art
    }
}

/// Resolves a UWP/MSIX PackageFamilyName to its install directory using kernel32's
/// `GetPackagesByPackageFamily` + `GetPackagePathByFullName` (0 extra DLLs loaded).
///
/// 两步走：先按 FamilyName 拿到「完整包名」（PackageFullName），再按完整包名取安装目录。
/// 两个 API 都是「先传空缓冲探长度、返回 122 后再分配」的经典模式。
/// 任何一步失败都回落到 `%SystemRoot%\SystemApps\<FamilyName>`，兼容部分系统应用。
fn resolve_package_install_dir(package_family_name: &str) -> Option<PathBuf> {
    type GetPackagesByFamilyFn = unsafe extern "system" fn(
        *const u16,
        *mut u32,
        *mut *mut u16,
        *mut u32,
        *mut u16,
    ) -> i32;
    type GetPackagePathFn = unsafe extern "system" fn(*const u16, *mut u32, *mut u16) -> i32;

    const ERROR_INSUFFICIENT_BUFFER: i32 = 122;
    const ERROR_SUCCESS: i32 = 0;

    let fallback = || -> Option<PathBuf> {
        let windir = std::env::var_os("SystemRoot").or_else(|| std::env::var_os("WINDIR"))?;
        let dir = PathBuf::from(windir)
            .join("SystemApps")
            .join(package_family_name);
        dir.is_dir().then_some(dir)
    };

    // 第一次调用只为拿长度：返回 ERROR_INSUFFICIENT_BUFFER 才是正常结果。
    unsafe {
        let Some(k32) = GetModuleHandleW(windows::core::w!("kernel32.dll")).ok() else {
            return fallback();
        };
        let Some(get_pkgs_sym) = GetProcAddress(k32, windows::core::s!("GetPackagesByPackageFamily")) else {
            return fallback();
        };
        let Some(get_path_sym) = GetProcAddress(k32, windows::core::s!("GetPackagePathByFullName")) else {
            return fallback();
        };
        let get_pkgs: GetPackagesByFamilyFn = std::mem::transmute(get_pkgs_sym);
        let get_path: GetPackagePathFn = std::mem::transmute(get_path_sym);

        let family_w: Vec<u16> = package_family_name.encode_utf16().chain(Some(0)).collect();
        let mut count = 0u32;
        let mut buf_len = 0u32;
        let rc = get_pkgs(
            family_w.as_ptr(),
            &mut count,
            std::ptr::null_mut(),
            &mut buf_len,
            std::ptr::null_mut(),
        );
        if rc != ERROR_INSUFFICIENT_BUFFER || count == 0 || buf_len == 0 {
            return fallback();
        }
        let mut ptrs = vec![std::ptr::null_mut::<u16>(); count as usize];
        let mut buf = vec![0u16; buf_len as usize];
        if get_pkgs(
            family_w.as_ptr(),
            &mut count,
            ptrs.as_mut_ptr(),
            &mut buf_len,
            buf.as_mut_ptr(),
        ) != ERROR_SUCCESS
            || count == 0
            || ptrs[0].is_null()
        {
            return fallback();
        }

        let full_name = ptrs[0];
        let mut path_len = 0u32;
        let rc2 = get_path(full_name, &mut path_len, std::ptr::null_mut());
        if rc2 != ERROR_INSUFFICIENT_BUFFER || path_len == 0 {
            return fallback();
        }
        let mut path_buf = vec![0u16; path_len as usize];
        if get_path(full_name, &mut path_len, path_buf.as_mut_ptr()) != ERROR_SUCCESS {
            return fallback();
        }
        let nul = path_buf.iter().position(|&c| c == 0).unwrap_or(path_buf.len());
        let dir = PathBuf::from(String::from_utf16_lossy(&path_buf[..nul]));
        dir.is_dir().then_some(dir).or_else(fallback)
    }
}

/// Finds the best matching scaled PNG/ICO asset for an AppxManifest relative logo path.
///
/// UWP 清单里写的往往是不带尺寸后缀的基名（如 `Assets\Logo.png`），实际磁盘上却是
/// `Logo.targetsize-48.png`、`Logo.scale-200.png` 之类的变体。这里按「指定后缀优先级
/// -> 前缀+扩展名模糊匹配」的顺序找一个可用的，尺寸偏好 48/64 像素，正好适合灵动岛显示。
fn resolve_scaled_asset(install_dir: &Path, rel_logo: &str) -> Option<PathBuf> {
    let rel_clean = rel_logo.trim().replace('/', "\\");
    let rel_path = Path::new(&rel_clean);
    let direct = install_dir.join(rel_path);
    if direct.is_file() {
        return Some(direct);
    }
    let parent = direct.parent()?;
    let stem = direct.file_stem()?.to_str()?;
    let ext = direct.extension().and_then(|e| e.to_str()).unwrap_or("png");
    const SUFFIXES: &[&str] = &[
        "targetsize-48",
        "targetsize-64",
        "targetsize-48_altform-unplated",
        "targetsize-32",
        "scale-200",
        "scale-150",
        "scale-125",
        "scale-100",
        "scale-400",
    ];
    for suffix in SUFFIXES {
        let candidate = parent.join(format!("{}.{}.{}", stem, suffix, ext));
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    let prefix = format!("{}.", stem.to_ascii_lowercase());
    let ext_lower = ext.to_ascii_lowercase();
    let entries = std::fs::read_dir(parent).ok()?;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.starts_with(&prefix) && lower.ends_with(&ext_lower) {
            return Some(p);
        }
    }
    None
}

/// 解析 UWP/MSIX 应用的图标：AUMID 形如 `PackageFamilyName!AppId`。
///
/// 流程：拆出 FamilyName -> 定位安装目录 -> 读 `AppxManifest.xml` ->
/// 在匹配 `Id="AppId"` 的 `<Application>` 块里找 `Square44x44Logo` 等属性 ->
/// 用 [`resolve_scaled_asset`] 找到真实文件并解码。
fn extract_uwp_package_icon(aumid: &str) -> Option<Arc<AlbumArt>> {
    let (family, app_id) = aumid.split_once('!')?;
    let install_dir = resolve_package_install_dir(family)?;
    let manifest_path = install_dir.join("AppxManifest.xml");
    let manifest = std::fs::read_to_string(&manifest_path).ok()?;

    // Prefer VisualElements Square44x44Logo inside matching <Application Id="...">
    // 多个 <Application> 时只在目标 AppId 所属的块内查找，避免拿到同包内其他应用的图标。
    let mut logo_rel: Option<String> = None;
    let id_needle = format!("Id=\"{}\"", app_id);
    if let Some(pos) = manifest.find(&id_needle) {
        let section = &manifest[pos..];
        let end = section.find("</Application>").unwrap_or(section.len());
        let app_block = &section[..end];
        for attr in ["Square44x44Logo", "Square150x150Logo", "Logo"] {
            if let Some(val) = extract_xml_attr(app_block, attr) {
                logo_rel = Some(val);
                break;
            }
        }
    }
    if logo_rel.is_none() {
        if let Some(s) = manifest.find("<Logo>") {
            let rest = &manifest[s + 6..];
            if let Some(e) = rest.find("</Logo>") {
                let v = rest[..e].trim();
                if !v.is_empty() {
                    logo_rel = Some(v.to_string());
                }
            }
        }
    }
    let rel = logo_rel?;
    let asset_path = resolve_scaled_asset(&install_dir, &rel)?;
    let bytes = std::fs::read(&asset_path).ok()?;
    if bytes.is_empty() || bytes.len() > 8 * 1024 * 1024 {
        return None;
    }
    AlbumArt::decode(&bytes).ok().map(Arc::new)
}

/// Resolves an application's real icon by AUMID / IconUri WITHOUT loading Windows Shell
/// `shell:AppsFolder` (`Windows.UI.Xaml.dll` / `StartTileData.dll` / `StateRepository`):
/// 1. Direct local image file in `IconUri` (decoded via WIC)
/// 2. Direct `.exe` / `.ico` path (via lightweight `user32!PrivateExtractIconsW`)
/// 3. UWP/MSIX `PackageFamilyName!AppId` (via `kernel32!GetPackagesByPackageFamily` + `AppxManifest.xml`)
/// 4. Win32 `App Paths\<name>.exe` registry fallback (via `PrivateExtractIconsW`)
///
/// 说明：四条路径按「代价从低到高」排列，前一条成功就提前返回。
/// 之所以绕开 `shell:AppsFolder`，是因为它会拉起 `Windows.UI.Xaml.dll` 等重型组件，
/// 对常驻的灵动岛来说内存代价不可接受（单元测试里专门断言这些 DLL 未被加载）。
pub fn extract_app_icon_by_aumid(aumid: &str, icon_uri: Option<&str>) -> Option<Arc<AlbumArt>> {
    if let Some(uri) = icon_uri {
        if let Some(art) = decode_local_image(uri) {
            return Some(art);
        }
        if let Some(p) = normalize_local_image_path(uri) {
            if let Some(s) = p.to_str() {
                if let Some(art) = extract_exe_icon(s) {
                    return Some(art);
                }
            }
        }
    }
    let clean = aumid.trim();
    if clean.is_empty() {
        return None;
    }
    if Path::new(clean).is_file() {
        if let Some(art) = extract_exe_icon(clean) {
            return Some(art);
        }
    }
    if clean.contains('!') {
        if let Some(art) = extract_uwp_package_icon(clean) {
            return Some(art);
        }
    }
    let exe_name = if clean.to_ascii_lowercase().ends_with(".exe") {
        clean.to_string()
    } else {
        format!("{}.exe", clean)
    };
    let app_path_key = format!(
        "Software\\Microsoft\\Windows\\CurrentVersion\\App Paths\\{}",
        exe_name
    );
    if let Some(exe_path) = read_registry_string(HKEY_CURRENT_USER, &app_path_key, "")
        .or_else(|| read_registry_string(HKEY_LOCAL_MACHINE, &app_path_key, ""))
    {
        let trimmed = exe_path.trim().trim_matches('"');
        if Path::new(trimmed).is_file() {
            if let Some(art) = extract_exe_icon(trimmed) {
                return Some(art);
            }
        }
    }
    None
}

/// 推断一个适合展示的应用名。
///
/// 优先级：HandlerAssets 的 DisplayName（排除未解析的 `ms-resource:`） ->
/// 注册表 DisplayName（排除 `@dll,-id` 形式） -> 按关键字硬编码常见应用 ->
/// 从 AUMID/exe 路径里截取最后一段并美化。
/// 兜底统一返回「系统通知」，保证 UI 不会出现空白标题。
fn friendly_app_name(primary_id: &str, asset_name: &str, reg_name: Option<&str>) -> String {
    if !asset_name.trim().is_empty() && !asset_name.starts_with("ms-resource:") {
        return asset_name.trim().to_string();
    }
    if let Some(rn) = reg_name {
        if !rn.trim().is_empty() && !rn.starts_with('@') {
            return rn.trim().to_string();
        }
    }
    let raw = primary_id.trim();
    if raw.is_empty() {
        return "系统通知".to_string();
    }
    let lower = raw.to_ascii_lowercase();
    if lower.contains("wechat") || lower.contains("weixin") {
        return "微信".to_string();
    }
    if lower.contains("tencent.qq") || lower.ends_with("\\qq.exe") || lower == "qq" {
        return "QQ".to_string();
    }
    if lower.contains("telegram") {
        return "Telegram".to_string();
    }
    if lower.contains("sechealthui") {
        return "Windows 安全中心".to_string();
    }
    if lower.contains("microsoft.windows.shell") || lower.contains("explorer") {
        return "Windows".to_string();
    }
    if lower.contains("msedge") {
        return "Edge".to_string();
    }
    if lower.contains("chrome") {
        return "Chrome".to_string();
    }
    if lower.contains("discord") {
        return "Discord".to_string();
    }
    if lower.contains("cloudmusic") {
        return "网易云音乐".to_string();
    }
    let tail = raw.rsplit(['\\', '/', '!']).next().unwrap_or(raw);
    let cleaned = tail
        .strip_suffix(".exe")
        .or_else(|| tail.strip_suffix(".EXE"))
        .unwrap_or(tail);
    let seg = cleaned.split('_').next().unwrap_or(cleaned);
    let short = seg.rsplit('.').next().unwrap_or(seg).trim();
    if short.is_empty() || short.starts_with('{') {
        "系统通知".to_string()
    } else {
        short.to_string()
    }
}

/// toast 监听线程的主循环。
///
/// 参数都是与主线程共享的状态：
/// - `latest`：新通知的暂存槽（覆盖式，UI 来不及取时以最新一条为准）；
/// - `enabled`：开关，关闭时只休眠不查询；
/// - `stop`：退出标志；
/// - `notify_hwnd`：UI 窗口句柄，用于 `PostMessage` 唤醒。
///
/// 主循环不直接操作界面，只做「读库 -> 解析 -> 写槽 -> 投消息」，
/// 这样 UI 线程永远只在处理自己的消息时被唤醒，不会出现跨线程窗口访问的问题。
fn toast_worker_loop(
    latest: Arc<Mutex<Option<ToastNotification>>>,
    enabled: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    notify_hwnd: Arc<Mutex<isize>>,
) {
    unsafe {
        // 该线程要调用 Shell / 注册表等 COM 相关接口，先初始化为多线程套间。
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // 常驻监听线程，降低内存优先级，尽量不和其他进程争抢物理页。
        let priority = MEMORY_PRIORITY_INFORMATION {
            MemoryPriority: MEMORY_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadMemoryPriority,
            (&priority as *const MEMORY_PRIORITY_INFORMATION).cast(),
            std::mem::size_of_val(&priority) as u32,
        );
    }

    // 缺少 sqlite 或数据库文件时直接放弃，属于环境不支持而非错误，记一条 warn 即可。
    let Some(sqlite) = WinSqlite::load() else {
        logger::warn("TOAST", "winsqlite3.dll unavailable; Toast listener disabled");
        unsafe { CoUninitialize(); }
        return;
    };
    let Some(db_path) = wpndatabase_path() else {
        logger::warn("TOAST", "wpndatabase.db not found; Toast listener disabled");
        unsafe { CoUninitialize(); }
        return;
    };
    // SQLite 的 WAL 日志也参与写入，只盯主库文件会漏掉还没落盘的新通知。
    let wal_path = PathBuf::from(format!("{}-wal", db_path.display()));

    // 以当前最大 Id 作为基线，之后只处理更大的 Id，避免重放历史通知。
    let mut last_id = sqlite.query_max_id(&db_path).unwrap_or(0);
    let mut last_db_stamp = file_stamp(&db_path);
    let mut last_wal_stamp = file_stamp(&wal_path);
    logger::info("TOAST", &format!("wpndatabase.db listener active (baseline Id={})", last_id));

    while !stop.load(Ordering::Relaxed) {
        // 功能关闭时保持线程存活但空转，这样重新开启无需重建线程。
        if !enabled.load(Ordering::Relaxed) {
            thread::sleep(Duration::from_millis(800));
            continue;
        }

        // 只有文件指纹变化（系统写入过通知）才去开库，避免 300ms 一次的无效查询。
        let cur_db = file_stamp(&db_path);
        let cur_wal = file_stamp(&wal_path);
        if cur_db != last_db_stamp || cur_wal != last_wal_stamp {
            last_db_stamp = cur_db;
            last_wal_stamp = cur_wal;

            let rows = sqlite.query_new_toasts(&db_path, last_id);
            for row in rows {
                // 先推进 last_id 再处理，即使后续解析失败也不会反复重读同一行。
                if row.id > last_id {
                    last_id = row.id;
                }
                let (mut title, body, avatar_src, avatar_circle, xml_launch, activation_type) =
                    parse_toast_xml(&row.payload);
                // 标题和正文都空，说明不是可展示的通知（如纯进度条），跳过。
                if title.is_empty() && body.is_empty() {
                    continue;
                }
                // XML 里的 launch 优先；没有就退回 HandlerAssets 里登记的启动参数。
                let launch = if !xml_launch.is_empty() {
                    xml_launch
                } else {
                    row.asset_launch_args.clone()
                };
                let (reg_name, reg_icon) = lookup_aumid_registry(&row.primary_id);
                let app_name = friendly_app_name(&row.primary_id, &row.asset_display_name, reg_name.as_deref());
                if title.is_empty() {
                    title = app_name.clone();
                }

                let avatar = avatar_src.as_deref().and_then(decode_local_image);
                // 图标 URI 同样遵循「数据库优先、注册表兜底」。
                let icon_uri = if !row.asset_icon_uri.is_empty() {
                    Some(row.asset_icon_uri.as_str())
                } else {
                    reg_icon.as_deref()
                };
                let app_icon = extract_app_icon_by_aumid(&row.primary_id, icon_uri);

                let time_label = current_hhmm();
                logger::info(
                    "TOAST",
                    &format!(
                        "Id={} app='{}' aumid='{}' title='{}' body='{}' time='{}' act='{}' launch='{}' avatar='{}'(ok={}) app_icon='{}'(ok={})",
                        row.id,
                        app_name,
                        row.primary_id,
                        title,
                        body,
                        time_label,
                        activation_type,
                        launch,
                        avatar_src.as_deref().unwrap_or("-"),
                        avatar.is_some(),
                        icon_uri.unwrap_or("-"),
                        app_icon.is_some(),
                    ),
                );

                let notif = ToastNotification {
                    id: row.id as u64,
                    aumid: row.primary_id,
                    launch,
                    activation_type,
                    app_name,
                    title,
                    body,
                    time_label,
                    avatar,
                    avatar_circle,
                    app_icon,
                    received_at: Instant::now(),
                };
                // 覆盖式写入：UI 若还没取走上一条，这里会直接替换成更新的通知。
                if let Ok(mut guard) = latest.lock() {
                    *guard = Some(notif);
                }
                // 数据已就绪，再异步唤醒 UI；句柄未注册时此调用会被安全跳过。
                post_toast_notify(&notify_hwnd);
            }
        }

        // 300ms 一轮：足够灵敏，又不会明显占用 CPU。
        thread::sleep(Duration::from_millis(300));
    }

    // 线程退出前必须配对反初始化 COM。
    unsafe {
        CoUninitialize();
    }
}

/// 判断一个 launch 字符串是不是协议 URI（而非可执行文件或 AUMID 参数）。
///
/// 覆盖 `xxx://` 以及几个常见的无斜杠协议（`ms-settings:` / `mailto:` / `tel:`）。
fn looks_like_protocol_uri(s: &str) -> bool {
    let t = s.trim();
    if t.contains("://") {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    lower.starts_with("ms-settings:")
        || lower.starts_with("ms-windows-store:")
        || lower.starts_with("mailto:")
        || lower.starts_with("tel:")
}

/// Activates the source app / target page when the user clicks a Toast notification on the island.
/// Priority:
/// 1. Protocol URI (`activationType="protocol"` or URI scheme in `launch`, e.g. `ntqq-notification://...`)
/// 2. Official Windows `IApplicationActivationManager::ActivateApplication(aumid, launch_args)`
/// 3. Shell `shell:AppsFolder\<aumid>` or direct executable fallback
///
/// 点击灵动岛上的通知时调用，参数直接取自 [`ToastNotification`]。
/// 真正的激活动作放在独立线程里做，因为 `ActivateApplication` 可能阻塞数百毫秒，
/// 留在 UI 线程上会让点击反馈明显卡顿。
pub fn activate_toast(notif: &ToastNotification) {
    activate_aumid(
        &notif.aumid,
        &notif.launch,
        &notif.activation_type,
        &notif.app_name,
    );
}

/// 按 AUMID + 启动参数激活应用，失败时逐级降级。
///
/// 三级策略：
/// 1. 协议 URI（`activationType="protocol"` 或看起来像 URI）走 `ShellExecuteW("open")`，
///    这是微信/QQ 等应用深链跳转到具体会话的唯一可靠方式；
/// 2. 官方 `IApplicationActivationManager::ActivateApplication`，UWP 标准激活入口；
/// 3. `shell:AppsFolder\<aumid>` 或直接把 aumid 当 exe 路径执行。
///
/// `aumid` 与 `launch` 同时为空时直接返回，避免无意义地起线程。
pub fn activate_aumid(aumid: &str, launch: &str, activation_type: &str, app_name: &str) {
    let aumid = aumid.trim().to_string();
    let launch = launch.trim().to_string();
    let act_type = activation_type.trim().to_string();
    let app_name = app_name.to_string();

    if aumid.is_empty() && launch.is_empty() {
        return;
    }

    let _ = thread::Builder::new()
        .name("wacisland-activate".into())
        .stack_size(128 * 1024)
        .spawn(move || unsafe {
            // ShellExecute / COM 激活都要求当前线程初始化过 COM，这里用单线程套间。
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);

            // 1. Direct protocol URI launch (e.g. QQ chat deep-link, browser URL, ms-settings)
            // 协议深链优先级最高：能直接落到具体聊天窗口，比只拉起主界面体验更好。
            if !launch.is_empty()
                && (act_type.eq_ignore_ascii_case("protocol") || looks_like_protocol_uri(&launch))
            {
                let wide = windows::core::HSTRING::from(launch.as_str());
                let res = ShellExecuteW(None, windows::core::w!("open"), &wide, None, None, SW_SHOWNORMAL);
                if res.0 as isize > 32 {
                    logger::info("TOAST", &format!("Activated protocol for '{}' -> {}", app_name, launch));
                    CoUninitialize();
                    return;
                }
            }

            // 2. Official Windows Shell AUMID activation with launch arguments
            // 这是 UWP 应用的标准激活通道，同时把 launch 参数原样透传给应用。
            if !aumid.is_empty() {
                if let Ok(mgr) = CoCreateInstance::<_, IApplicationActivationManager>(
                    &ApplicationActivationManager,
                    None,
                    CLSCTX_LOCAL_SERVER,
                ) {
                    let aumid_w = windows::core::HSTRING::from(aumid.as_str());
                    let args_w = windows::core::HSTRING::from(launch.as_str());
                    match mgr.ActivateApplication(&aumid_w, &args_w, AO_NONE) {
                        Ok(pid) => {
                            logger::info(
                                "TOAST",
                                &format!("Activated AUMID '{}' for '{}' (pid={})", aumid, app_name, pid),
                            );
                            CoUninitialize();
                            return;
                        }
                        Err(err) => {
                            logger::warn(
                                "TOAST",
                                &format!("ActivateApplication failed for '{}': {:?}", aumid, err),
                            );
                        }
                    }
                }

                // 3. Fallback: shell:AppsFolder\<aumid> or direct path
                // 走到这里说明官方接口失败（常见于未注册的 Win32 应用），
                // 用 Shell 的 AppsFolder 命名空间兜底；若 aumid 本身就是 exe 路径则直接执行。
                let target = if Path::new(&aumid).is_file() {
                    aumid.clone()
                } else {
                    format!("shell:AppsFolder\\{}", aumid)
                };
                let target_w = windows::core::HSTRING::from(target.as_str());
                let args_w = windows::core::HSTRING::from(launch.as_str());
                let params = if launch.is_empty() {
                    windows::core::PCWSTR::null()
                } else {
                    windows::core::PCWSTR(args_w.as_ptr())
                };
                let res = ShellExecuteW(None, windows::core::w!("open"), &target_w, params, None, SW_SHOWNORMAL);
                logger::info(
                    "TOAST",
                    &format!("ShellExecute fallback for '{}' -> {} (rc={})", app_name, target, res.0 as isize),
                );
            }

            CoUninitialize();
        });
}

/// 内置的 Telegram 提示音，编译期直接嵌入二进制（IMA-ADPCM 编码，体积很小）。
///
/// 选择预编码 IMA 而不是内嵌 WAV：同样音质下数据量约为 PCM 的四分之一，
/// 解码逻辑只有几十行，比引入解码库更划算。
const TELEGRAM_IMA: &[u8] = include_bytes!("../assets/telegram_msg_incoming.ima");

/// Plays the selected notification sound (pre-encoded Telegram IMA-ADPCM or built-in PCM)
/// directly via `waveOutWrite`, avoiding `mciSendStringW` / DirectShow / Media Foundation DLL bloat.
///
/// 参数 `volume_percent` 为 0..=100，内部会 clamp。
/// 播放放在独立线程（`wacisland-chime`）：`waveOutWrite` 之后需要按音频时长 sleep，
/// 若在 UI 线程上执行会直接卡住界面，因此必须异步。
pub fn play_toast_sound(sound: ToastSound, volume_percent: u32) {
    if sound == ToastSound::Mute || volume_percent == 0 {
        return;
    }
    let vol = volume_percent.clamp(0, 100);
    let _ = thread::Builder::new()
        .name("wacisland-chime".into())
        .stack_size(128 * 1024)
        .spawn(move || {
            // Telegram 音走 IMA 解码；解码失败（数据损坏）则退回合成的提示音。
            if sound == ToastSound::Telegram {
                if let Some((sample_rate, pcm)) = decode_ima_adpcm(TELEGRAM_IMA, vol as f32 / 100.0) {
                    play_pcm_mono(&pcm, sample_rate);
                    return;
                }
            }
            // 合成音整体压低到 42%，避免提示音过响盖过正在播放的音乐。
            let gain = (vol as f32 / 100.0) * 0.42;
            let pcm = synthesize_chime_pcm(sound, gain);
            play_pcm_mono(&pcm, 44100);
        });
}

/// 解码 IMA-ADPCM（DVI4 变体）到 16 位单声道 PCM。
///
/// 自定义的 11 字节文件头：`[0..4]` 采样率(u32 LE)、`[4..8]` 总样本数(i32 LE)、
/// `[8..10]` 首个预测值(i16 LE)、`[10]` 步长索引。其后每个字节打包两个 4bit 码。
///
/// 解码公式（标准 IMA）：
/// `diff = step/8 + (code&4 ? step : 0) + (code&2 ? step/2 : 0) + (code&1 ? step/4 : 0)`，
/// 最高位是符号位；每解一个码就用 `INDEX_TABLE` 调整步长索引，实现自适应量化。
///
/// `gain` 在解码时直接乘上，省去再遍历一遍做音量缩放。
/// 返回 `(采样率, 样本)`；样本数上限 220500（约 5 秒 @44.1k）用于挡住异常数据。
fn decode_ima_adpcm(data: &[u8], gain: f32) -> Option<(u32, Vec<i16>)> {
    const INDEX_TABLE: [i32; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];
    const STEP_TABLE: [i32; 89] = [
        7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60,
        66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371,
        408, 449, 494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707,
        1878, 2066, 2272, 2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132,
        7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623,
        27086, 29794, 32767,
    ];
    if data.len() < 11 {
        return None;
    }
    let sample_rate = u32::from_le_bytes(data[0..4].try_into().ok()?);
    let total_samples = i32::from_le_bytes(data[4..8].try_into().ok()?) as usize;
    let mut predictor = i16::from_le_bytes(data[8..10].try_into().ok()?) as i32;
    let mut index = (data[10] as i32).clamp(0, 88);
    if sample_rate == 0 || total_samples == 0 || total_samples > 220_500 {
        return None;
    }
    let gain = gain.clamp(0.0, 1.0);
    let mut out = Vec::with_capacity(total_samples);
    out.push((predictor as f32 * gain).clamp(-32768.0, 32767.0) as i16);

    for &byte in &data[11..] {
        for shift in [0u8, 4u8] {
            if out.len() >= total_samples {
                break;
            }
            let code = ((byte >> shift) & 0x0F) as usize;
            let step = STEP_TABLE[index as usize];
            let mut diff = step >> 3;
            if (code & 4) != 0 {
                diff += step;
            }
            if (code & 2) != 0 {
                diff += step >> 1;
            }
            if (code & 1) != 0 {
                diff += step >> 2;
            }
            if (code & 8) != 0 {
                predictor -= diff;
            } else {
                predictor += diff;
            }
            predictor = predictor.clamp(-32768, 32767);
            index = (index + INDEX_TABLE[code]).clamp(0, 88);
            out.push((predictor as f32 * gain).clamp(-32768.0, 32767.0) as i16);
        }
    }
    Some((sample_rate, out))
}

/// 合成内置提示音（Crisp / Gentle）为 16 位单声道 PCM。
///
/// - `Crisp`：180ms，987.77Hz + 1975.53Hz 双音叠加，起音 5ms、指数衰减 24，
///   听感是短促清脆的「叮」；
/// - `Gentle`：260ms，前 100ms 587.33Hz、之后 739.99Hz，起音 15ms、衰减 14，
///   听感更柔和；
/// - `Telegram` / `Mute` 不合成，返回空 vec（前者走解码路径，后者本就不该播）。
///
/// 采样率固定 44100，`gain` 已由调用方按音量折算过。
fn synthesize_chime_pcm(sound: ToastSound, gain: f32) -> Vec<i16> {
    const SAMPLE_RATE: usize = 44100;
    let duration_ms: usize = match sound {
        ToastSound::Crisp => 180,
        ToastSound::Gentle => 260,
        ToastSound::Telegram | ToastSound::Mute => return Vec::new(),
    };
    let total_samples = SAMPLE_RATE * duration_ms / 1000;
    let mut out = Vec::with_capacity(total_samples);

    for i in 0..total_samples {
        let t = i as f32 / SAMPLE_RATE as f32;
        let sample = match sound {
            ToastSound::Crisp => {
                let env = (t / 0.005).min(1.0) * (-t * 24.0).exp();
                ((2.0 * PI * 987.77 * t).sin() * 0.75 + (2.0 * PI * 1975.53 * t).sin() * 0.25) * env
            }
            ToastSound::Gentle => {
                let env = (t / 0.015).min(1.0) * (-t * 14.0).exp();
                let f = if t < 0.10 { 587.33 } else { 739.99 };
                (2.0 * PI * f * t).sin() * env
            }
            ToastSound::Telegram | ToastSound::Mute => 0.0,
        };
        let v = (sample * gain).clamp(-1.0, 1.0);
        out.push((v * i16::MAX as f32) as i16);
    }
    out
}

/// 用 Win32 旧版 `waveOut` 接口播放一段 16 位单声道 PCM。
///
/// 为什么不用 `PlaySound`：后者只能播文件或内存里的完整 WAV（需自己拼 RIFF 头），
/// 而 `waveOut` 可以直接吃裸 PCM 缓冲，更贴合「解码后立刻播放」的流程。
///
/// unsafe 边界：
/// - `WAVEHDR.lpData` 指向 `samples`，必须保证 header 在播放期间有效——
///   函数内同步 sleep 到播完再 `UnprepareHeader`，所以借用生命周期是安全的；
/// - `waveOutOpen/Prepare/Write/Unprepare/Close` 必须严格配对，否则会泄漏音频句柄。
fn play_pcm_mono(samples: &[i16], sample_rate: u32) {
    if samples.is_empty() || sample_rate == 0 {
        return;
    }
    unsafe {
        // WAVE_FORMAT_PCM(1)，单声道 16bit，字节率 = 采样率 * 2。
        let fmt = WAVEFORMATEX {
            wFormatTag: 1,
            nChannels: 1,
            nSamplesPerSec: sample_rate,
            nAvgBytesPerSec: sample_rate * 2,
            nBlockAlign: 2,
            wBitsPerSample: 16,
            cbSize: 0,
        };
        let mut hwo = HWAVEOUT::default();
        if waveOutOpen(Some(&mut hwo), WAVE_MAPPER, &fmt, 0, 0, CALLBACK_NULL) != 0 {
            return;
        }
        let mut hdr = WAVEHDR {
            lpData: windows::core::PSTR(samples.as_ptr() as *mut u8),
            dwBufferLength: (samples.len() * 2) as u32,
            ..Default::default()
        };
        if waveOutPrepareHeader(hwo, &mut hdr, std::mem::size_of::<WAVEHDR>() as u32) == 0 {
            if waveOutWrite(hwo, &mut hdr, std::mem::size_of::<WAVEHDR>() as u32) == 0 {
                // 缓冲区是异步播放的，这里按「样本数 / 采样率」估算时长再多等 40ms 余量，
                // 确保 sleep 结束时数据已被消费，之后才能安全地 Unprepare。
                let ms = (samples.len() as u64 * 1000 / sample_rate as u64) + 40;
                thread::sleep(Duration::from_millis(ms));
            }
            let _ = waveOutUnprepareHeader(hwo, &mut hdr, std::mem::size_of::<WAVEHDR>() as u32);
        }
        let _ = waveOutClose(hwo);
    }
}


/// toast 图标/音频子系统的集成测试。
///
/// 核心目的不是「功能正确」，而是守住一条架构红线：整个 toast 模块不得拉入
/// `Windows.UI.Xaml.dll` / `StartTileData.dll` / `StateRepository` / `QUARTZ` / `mfplat`
/// 等重型 DLL。一旦有人把实现改成走 Shell API 或 Media Foundation，这个测试就会红。
#[cfg(test)]
mod toast_icon_tests {
    use super::*;

    #[test]
    fn extracts_real_app_icon_without_loading_shell_xaml_or_mci_dlls() {
        // 部分图标/激活路径依赖 COM，测试进程里先初始化单线程套间。
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        // Verify Win32 executable icon extraction works via lightweight PrivateExtractIconsW
        let explorer = extract_app_icon_by_aumid(r"C:\Windows\explorer.exe", None);
        assert!(explorer.is_some(), "should extract real icon from explorer.exe");

        // Verify UWP/MSIX package icon extraction works via kernel32 + AppxManifest.xml
        let uwp_candidates = [
            "Microsoft.WindowsNotepad_8wekyb3d8bbwe!App",
            "Microsoft.WindowsTerminal_8wekyb3d8bbwe!App",
            "Microsoft.Windows.SecHealthUI_cw5n1h2txyewy!SecHealthUI",
        ];
        let mut extracted_uwp = None;
        for aumid in uwp_candidates {
            if extract_app_icon_by_aumid(aumid, None).is_some() {
                extracted_uwp = Some(aumid);
                break;
            }
        }
        eprintln!("[TEST] UWP app_icon extracted = {:?}", extracted_uwp);
        assert!(
            extracted_uwp.is_some(),
            "should extract at least one UWP/MSIX package icon via kernel32 + AppxManifest.xml"
        );

        // Verify Telegram IMA-ADPCM chime decodes cleanly without MCI/DirectShow
        // 同时校验内置音频头里的采样率与解码出的样本量，防止资源文件被替换成坏数据。
        let decoded = decode_ima_adpcm(TELEGRAM_IMA, 0.5).expect("should decode TELEGRAM_IMA");
        assert_eq!(decoded.0, 22050);
        assert!(decoded.1.len() > 20_000);

        // Ensure NONE of the heavy Windows Shell / XAML / DirectShow / MF DLLs were pulled in
        for forbidden in [
            windows::core::w!("Windows.UI.Xaml.dll"),
            windows::core::w!("StartTileData.dll"),
            windows::core::w!("Windows.StateRepository.dll"),
            windows::core::w!("QUARTZ.dll"),
            windows::core::w!("mfplat.DLL"),
        ] {
            let loaded = unsafe { GetModuleHandleW(forbidden).is_ok() };
            assert!(
                !loaded,
                "forbidden heavy DLL {:?} must NOT be loaded by Toast subsystem",
                forbidden
            );
        }

        unsafe {
            CoUninitialize();
        }
    }
}
