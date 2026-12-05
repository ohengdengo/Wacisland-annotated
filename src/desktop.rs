//! 桌面集成模块：封装 Wacisland 需要用到的一切 Win32 能力。
//!
//! 架构位置：位于 UI/窗口层与操作系统之间，向上为 `window`、`app`、`tray` 等模块
//! 提供「开机自启、录屏排除、全屏让位、置顶维持、Z 序层级」这几类平台相关操作，
//! 向下直接调用 `windows` crate 的原始 Win32 API。上层代码不直接写 unsafe 调用，
//! 全部收敛在这里，便于集中审查 unsafe 边界。
//!
//! 关键设计 / 坑：
//! - 窗口置顶不是一个「设一次就完事」的状态。Windows 在 Win+D、桌面切换、
//!   其他程序抢前台时会悄悄把窗口压到普通窗口下面，因此本模块用
//!   `SetWinEventHook` 事件驱动（零轮询）来按需修复，避免定时器带来的 CPU 与合成开销。
//! -  判断「是否全屏」必须排除桌面宿主窗口（`Progman` / `WorkerW`），
//!   否则点击桌面就会被误判成全屏应用而让灵动岛消失。
//! - `CreateWindowInBand` / `GetWindowBand` 是 user32 的未文档化导出，
//!   只能运行时 `GetProcAddress` 动态取地址，失败时要能优雅回落到普通 `CreateWindowExW`。
//! - 本文件内所有 `HWND` 都可能已被系统销毁，使用前一律用 `IsWindow` 或 `is_invalid` 校验。

use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicIsize, Ordering};

use windows::core::{s, Result, PCWSTR};
use windows::Win32::Foundation::{
    BOOL, ERROR_FILENAME_EXCED_RANGE, ERROR_FILE_NOT_FOUND, E_NOTIMPL, HINSTANCE, HWND, LPARAM,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONULL,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::System::Registry::{
    RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegGetValueW, RegSetValueExW, HKEY,
    HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RRF_RT_REG_SZ,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Shell::{
    SHQueryUserNotificationState, QUNS_PRESENTATION_MODE, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
    GetWindow, GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    PostMessageW, SetWindowDisplayAffinity, SetWindowPos, EVENT_SYSTEM_DESKTOPSWITCH,
    EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, GWL_EXSTYLE, GW_HWNDPREV, HWND_NOTOPMOST,
    HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOREDRAW,
    SWP_NOSENDCHANGING, SWP_NOSIZE, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WINDOW_EX_STYLE,
    WINDOW_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_TOPMOST,
};

/// 自定义窗口消息：请求主窗口线程重新校验置顶状态。
///
/// 取值 `WM_APP + 206` 落在 `WM_APP`(0x8000) 之后的自定义区间，
/// 206 是本项目内部约定的编号，避免与同类自定义消息撞号。
/// `wParam` 携带触发的事件 ID，`lParam` 携带抢到前台的那个窗口句柄。
pub const WM_APP_ZORDER_SYNC: u32 = 0x8000 + 206;

/// Windows internal Z-order band IDs (`user32!CreateWindowInBand` / `GetWindowBand`).
/// Windows 内部 Z 序层级（band）编号，来自 user32 未公开的 `CreateWindowInBand` / `GetWindowBand`。
///
/// 层级越大越靠近用户；`ZBID_DESKTOP` 是普通窗口所在层，
/// `ZBID_UIACCESS` 位于其上方，只有持有 UIAccess 令牌的进程才能进入。
pub const ZBID_DESKTOP: u32 = 1;
/// UIAccess 层级，置于普通桌面层之上，用于让灵动岛盖住任务栏等外壳元素。
pub const ZBID_UIACCESS: u32 = 2;

/// 当前负责接收置顶同步消息的窗口句柄。
///
/// 以 `AtomicIsize` 保存（而非 `OnceCell<HWND>`）是因为 WinEvent 回调运行在系统线程上，
/// 需要跨线程无锁读取；写入用 `Release`、读取用 `Acquire` 保证句柄对回调线程可见。
/// 值为 0 表示当前没有目标窗口（钩子未安装或已销毁）。
static ZORDER_NOTIFY_HWND: AtomicIsize = AtomicIsize::new(0);

/// 开机自启所用的注册表键路径（HKCU 下的 `Run` 键）。
const RUN_KEY: PCWSTR = windows::core::w!("Software\\Microsoft\\Windows\\CurrentVersion\\Run");
/// 开机自启在 `Run` 键下写入的值名，固定为 "Wacisland"。
const RUN_NAME: PCWSTR = windows::core::w!("Wacisland");

/// 查询当前是否已配置开机自启。
///
/// 实现方式是探测 `HKCU\...\Run\Wacisland` 是否存在，不校验值内容，
/// 因此即使用户手动改过启动命令行也会返回 true。
/// 只读探测，不创建键，不会在系统里留下痕迹。
pub fn starts_at_sign_in() -> bool {
    let mut bytes = 0;
    unsafe {
        // 传 None 作为数据缓冲区，仅查询所需字节数，用于判断该项是否存在
        RegGetValueW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            RUN_NAME,
            RRF_RT_REG_SZ,
            None,
            None,
            Some(&mut bytes),
        )
        .is_ok()
    }
}

/// 开启或关闭开机自启。
///
/// 开启时把「带引号的 exe 绝对路径 + ` --autostart`」写入注册表 `Run` 键；
/// 关闭时删除该值，若值本就不存在则视为成功（幂等）。
///
/// 参数 `enabled`：true 写入，false 删除。
/// 返回：注册表操作失败时返回错误；路径过长时返回 `ERROR_FILENAME_EXCED_RANGE`。
///
/// 注意：exe 路径必须加引号，否则安装在含空格目录（如 `C:\Program Files\...`）时
/// Windows 会把路径按空格切分，导致启动的是错误的可执行文件。
pub fn set_start_at_sign_in(enabled: bool) -> Result<()> {
    let command = if enabled {
        let exe = std::env::current_exe()?;
        let mut command = Vec::new();
        // 手动拼 UTF-16 字符串：先放起始引号，再放路径，再放结束引号，最后追加启动参数
        command.push(u16::from(b'"'));
        command.extend(exe.as_os_str().encode_wide());
        command.push(u16::from(b'"'));
        command.extend(" --autostart".encode_utf16());
        // Windows 注册表字符串值的长度上限为 260 个宽字符，超长必须提前报错而不是静默截断
        if command.len() > 260 {
            return Err(windows::core::Error::from_hresult(
                ERROR_FILENAME_EXCED_RANGE.to_hresult(),
            ));
        }
        command.push(0);
        command
    } else {
        Vec::new()
    };
    unsafe {
        let mut key = HKEY::default();
        // REG_OPTION_NON_VOLATILE 保证重启后仍然存在；这里只需要写权限，不必申请读权限
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            RUN_KEY,
            0,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut key,
            None,
        )
        .ok()?;
        let result = if enabled {
            // 把 UTF-16 缓冲区当字节切片传给 RegSetValueExW，长度按 2 倍计算（含结尾的 0 终止符）
            let data = std::slice::from_raw_parts(command.as_ptr().cast::<u8>(), command.len() * 2);
            RegSetValueExW(key, RUN_NAME, 0, REG_SZ, Some(data)).ok()
        } else {
            let status = RegDeleteValueW(key, RUN_NAME);
            // 值本来就不存在等价于「已关闭」，不应向上层报错，否则托盘勾选状态会误判
            if status == ERROR_FILE_NOT_FOUND {
                Ok(())
            } else {
                status.ok()
            }
        };
        // 无论写入成败都要释放键句柄，否则每次切换开关都会泄漏一个注册表句柄
        let _ = RegCloseKey(key);
        result
    }
}

/// 设置窗口是否从屏幕录制 / 截图中排除。
///
/// 参数 `hwnd`：目标窗口；`enabled`：true 表示禁止被捕获，false 表示恢复可捕获。
/// 返回：系统不支持该特性或调用失败时返回错误。
///
/// 注意 `WDA_EXCLUDEFROMCAPTURE` 需要 Windows 10 2004 (build 19041) 及以上，
/// 更低版本会直接失败，因此前置检查 `supports_capture_exclusion()` 并返回 `E_NOTIMPL`，
/// 让上层能据此给出「系统版本不支持」的明确提示而不是笼统的失败。
pub fn exclude_from_capture(hwnd: HWND, enabled: bool) -> Result<()> {
    if enabled && !supports_capture_exclusion() {
        return Err(windows::core::Error::from_hresult(E_NOTIMPL));
    }
    unsafe {
        SetWindowDisplayAffinity(
            hwnd,
            if enabled {
                WDA_EXCLUDEFROMCAPTURE
            } else {
                WDA_NONE
            },
        )
    }
}

/// 判断当前系统是否支持「从录屏中排除窗口」。
///
/// 以 Windows 10 2004（build 19041）为分界，因为 `WDA_EXCLUDEFROMCAPTURE`
/// 是该版本才引入的显示亲和性取值，更早的系统只认 `WDA_MONITOR`（表现不同）。
pub fn supports_capture_exclusion() -> bool {
    crate::gfx::windows_version().build >= 19041
}

/// 判断灵动岛所在显示器上当前是否有应用处于全屏状态。
///
/// 参数 `island`：灵动岛窗口句柄，用于确定「哪块显示器」需要判断。
/// 返回：true 表示应暂时让位（隐藏或停止置顶），false 表示可以正常显示。
///
/// 判定顺序（先便宜后昂贵，一路快速失败）：
/// 1. 系统通知状态直接报告 D3D 独占全屏或演示模式；
/// 2. 前台窗口无效 / 是桌面 / 是最小化 / 属于自身进程，则不算全屏；
/// 3. 前台是桌面宿主类（`Progman` / `WorkerW`），不算全屏；
/// 4. 前台窗口被 DWM cloak（虚拟桌面切换中），不算全屏；
/// 5. 前台窗口必须与灵动岛在同一显示器；
/// 6. 最后用窗口外框与显示器矩形做覆盖比较。
pub fn fullscreen_on_island_monitor(island: HWND) -> bool {
    unsafe {
        // 捷径：系统自己知道是否在全屏（独占 D3D 或演示模式），省去后续全部窗口探测
        if SHQueryUserNotificationState().is_ok_and(|state| {
            state == QUNS_RUNNING_D3D_FULL_SCREEN || state == QUNS_PRESENTATION_MODE
        }) {
            return true;
        }
        let foreground = GetForegroundWindow();
        // 前台为空、是桌面窗口、是外壳窗口或已最小化时，都不可能是「全屏应用」
        if foreground.is_invalid()
            || foreground == GetDesktopWindow()
            || foreground == GetShellWindow()
            || IsIconic(foreground).as_bool()
        {
            return false;
        }
        let mut pid = 0;
        GetWindowThreadProcessId(foreground, Some(&mut pid));
        // 前台是自己（比如用户正在操作设置面板），当然不该让位
        if pid == std::process::id() {
            return false;
        }
        // Desktop host windows (`Progman` / `WorkerW`) cover the entire monitor when focused
        // (e.g. clicking the desktop or pressing Win+D) and must NEVER be treated as fullscreen apps.
        // 桌面宿主窗口在获得焦点时会覆盖整个显示器（点桌面、按 Win+D 都会发生），
        // 若不加这条排除，灵动岛会被误判成全屏而闪没。
        let fg_class = window_class_name(foreground);
        if is_desktop_host_class(&fg_class) {
            return false;
        }
        // 被 DWM cloak 的窗口不参与合成（例如别的虚拟桌面上的窗口），不能当作可见全屏
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            foreground,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            4,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        // 只有「同一显示器」上的全屏才需要让位；别的屏幕全屏不影响本屏的灵动岛
        let monitor = MonitorFromWindow(island, MONITOR_DEFAULTTONULL);
        if monitor.is_invalid() || monitor != MonitorFromWindow(foreground, MONITOR_DEFAULTTONULL) {
            return false;
        }
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return false;
        }
        let mut frame = RECT::default();
        // 优先用 DWM 的「扩展边框」：它不含 Win10 的隐形调整边框，比 GetWindowRect 更贴近真实可见区域；
        // 仅当 DWM 查询失败（如窗口刚创建、DWM 未就绪）时才回落到 GetWindowRect
        if DwmGetWindowAttribute(
            foreground,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            (&mut frame as *mut RECT).cast(),
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(foreground, &mut frame).is_err()
        {
            return false;
        }
        covers_monitor(frame, info.rcMonitor)
    }
}

/// Attempts to create the island window in Windows's `ZBID_UIACCESS` band when the process
/// holds a UIAccess token (signed install in a protected directory), and transparently falls
/// back to standard `CreateWindowExW` (`ZBID_DESKTOP`) for portable unsigned builds.
/// 尝试把灵动岛窗口创建在 `ZBID_UIACCESS` 层级（需持有 UIAccess 令牌，通常来自受保护目录下的签名安装），
/// 便携版 / 未签名场景则透明回落到标准 `CreateWindowExW`，即停留在 `ZBID_DESKTOP` 层。
///
/// 参数与 `CreateWindowExW` 一致（窗口样式、类名、标题、位置尺寸、实例句柄），
/// 返回 `(窗口句柄, 实际生效的 band 编号)`，调用方可据此写日志或决定后续层级策略。
///
/// 安全性：调用方必须保证 `class_name` 已通过 `RegisterClassW` 注册、
/// `hinstance` 与注册时一致，且指针参数在调用期间保持有效。
#[allow(clippy::too_many_arguments)]
pub unsafe fn create_island_window_with_band(
    ex_style: WINDOW_EX_STYLE,
    class_name: PCWSTR,
    window_name: PCWSTR,
    style: WINDOW_STYLE,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    hinstance: HINSTANCE,
) -> Result<(HWND, u32)> {
    // `CreateWindowInBand` 未在 windows crate 中导出，只能自己声明函数签名；
    // 末尾多出的 u32 参数就是 band 编号，这是它与 CreateWindowExW 的唯一区别
    type CreateWindowInBandFn = unsafe extern "system" fn(
        u32,
        PCWSTR,
        PCWSTR,
        u32,
        i32,
        i32,
        i32,
        i32,
        HWND,
        windows::Win32::UI::WindowsAndMessaging::HMENU,
        HINSTANCE,
        *const core::ffi::c_void,
        u32,
    ) -> HWND;

    if let Ok(user32) = GetModuleHandleA(s!("user32.dll")) {
        if let Some(proc_fn) = GetProcAddress(user32, s!("CreateWindowInBand")) {
            // 该 API 只在 Win8+ 存在，取不到地址时说明系统过旧，直接走下面的回落分支
            let create_in_band: CreateWindowInBandFn = std::mem::transmute(proc_fn);
            let hwnd = create_in_band(
                ex_style.0,
                class_name,
                window_name,
                style.0,
                x,
                y,
                width,
                height,
                HWND::default(),
                windows::Win32::UI::WindowsAndMessaging::HMENU::default(),
                hinstance,
                core::ptr::null(),
                ZBID_UIACCESS,
            );
            // 没有 UIAccess 令牌时该调用会失败并返回无效句柄，此时不做任何处理，继续回落
            if !hwnd.is_invalid() {
                let band = query_window_band(hwnd).unwrap_or(ZBID_UIACCESS);
                return Ok((hwnd, band));
            }
        }
    }

    let hwnd = CreateWindowExW(
        ex_style,
        class_name,
        window_name,
        style,
        x,
        y,
        width,
        height,
        None,
        None,
        hinstance,
        None,
    )?;
    let band = query_window_band(hwnd).unwrap_or(ZBID_DESKTOP);
    Ok((hwnd, band))
}

/// 查询窗口当前所在的 Z 序 band 编号。
///
/// 参数 `hwnd`：目标窗口。返回 `Some(band)` 表示查询成功，`None` 表示系统不支持该 API
/// （Win7 及更早）或调用失败；调用方应准备一个合理的默认值（如 `ZBID_DESKTOP`）。
///
/// 同样属于未导出 API，必须运行时动态解析地址，且函数指针签名需与系统实现严格一致。
pub fn query_window_band(hwnd: HWND) -> Option<u32> {
    type GetWindowBandFn = unsafe extern "system" fn(HWND, *mut u32) -> BOOL;
    unsafe {
        let user32 = GetModuleHandleA(s!("user32.dll")).ok()?;
        let proc_fn = GetProcAddress(user32, s!("GetWindowBand"))?;
        let get_band: GetWindowBandFn = std::mem::transmute(proc_fn);
        let mut band = 0u32;
        if get_band(hwnd, &mut band).as_bool() {
            Some(band)
        } else {
            None
        }
    }
}

/// 把 band 编号转换成可读名称，用于日志与调试输出。
///
/// 未知编号统一返回 `"ZBID_OTHER"`，因为 band 体系是未文档化的，
/// 新系统版本随时可能引入新值，不宜在未知值上 panic。
pub fn window_band_name(band: u32) -> &'static str {
    match band {
        ZBID_DESKTOP => "ZBID_DESKTOP",
        ZBID_UIACCESS => "ZBID_UIACCESS",
        _ => "ZBID_OTHER",
    }
}

/// `ensure_window_topmost_if_needed` 的执行结果，用于上层决定是否记录日志或触发重绘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopmostCheckResult {
    /// 已处于置顶且没有被前台窗口压住，未做任何系统调用。
    AlreadyTopmost,
    /// 本显示器有全屏应用，主动让位，未做任何系统调用。
    YieldedFullscreen,
    /// 前台是任务栏 / 开始菜单 / 多任务视图等外壳浮层，主动让位以免挡住系统 UI。
    YieldedShellFlyout,
    /// 执行了一次正常的置顶修复。
    Restored,
    /// 命中 Win10/11 的「置顶位卡死」怪癖，通过先降级再恢复的方式重建了 Z 序。
    ResetStuckBit,
}

/// Event-driven, non-intrusive topmost verifier.
///
/// - Never calls `SetWindowPos` when a fullscreen app, exclusive D3D game, NVIDIA overlay,
///   or fullscreen screenshot/capture tool is active on the island's monitor.
/// - Never calls `SetWindowPos` when the island already holds `WS_EX_TOPMOST` and sits
///   above the current foreground window (zero redundant DWM composition churn).
/// - Repairs Z-order cleanly with `SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOSENDCHANGING`
///   when Windows strips `WS_EX_TOPMOST` or demotes the island behind a normal window / desktop.
///
/// 事件驱动的、非侵入式的置顶校验器。
/// - 当灵动岛所在显示器上有全屏应用 / 独占 D3D 游戏 / NVIDIA 覆盖层 / 全屏截屏工具时，
///   绝不调用 `SetWindowPos`，避免打断用户正在看的全屏内容。
/// - 当岛已持有 `WS_EX_TOPMOST` 且压在当前前台窗口之上时，绝不调用 `SetWindowPos`，
///   避免无谓的 DWM 合成开销（这是本函数被高频调用却不掉帧的关键）。
/// - 当 Windows 抹掉了 `WS_EX_TOPMOST`、或把岛降级到普通窗口 / 桌面之后时，
///   用 `SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOSENDCHANGING` 干净地修复 Z 序，
///   即不抢焦点、不复制后台位图、不发送尺寸变更通知。
///
/// 参数 `island`：灵动岛窗口；`own_overlay`：属于本进程的其他浮层窗口（如设置面板），
/// 当它成为前台时不应把岛重新拉到它上面。
pub fn ensure_window_topmost_if_needed(
    island: HWND,
    own_overlay: Option<HWND>,
) -> TopmostCheckResult {
    unsafe {
        // 窗口可能已被销毁（退出流程中），此时任何 SetWindowPos 都无意义，直接当作已置顶跳过
        if island.is_invalid() || !IsWindow(island).as_bool() {
            return TopmostCheckResult::AlreadyTopmost;
        }
        if fullscreen_on_island_monitor(island) {
            return TopmostCheckResult::YieldedFullscreen;
        }

        let ex_style = GetWindowLongW(island, GWL_EXSTYLE) as u32;
        let has_topmost = (ex_style & WS_EX_TOPMOST.0) != 0;

        let fg = GetForegroundWindow();
        // 前台是自己或自己的浮层时不算「被覆盖」，否则会造成自己压自己的死循环
        let fg_valid = !fg.is_invalid() && fg != island && own_overlay != Some(fg);
        let fg_class = if fg_valid {
            window_class_name(fg)
        } else {
            String::new()
        };

        // 开始菜单、任务栏右键菜单等外壳浮层弹出时应当让位，否则会挡住系统 UI 且观感突兀
        if fg_valid && is_shell_flyout_class(&fg_class) && has_topmost {
            return TopmostCheckResult::YieldedShellFlyout;
        }

        let covered_by_fg = fg_valid && !is_shell_flyout_class(&fg_class) && is_window_above(fg, island);
        // 快速路径：既已置顶又没被压住，即最理想状态，直接返回以免产生任何合成开销
        if has_topmost && !covered_by_fg {
            return TopmostCheckResult::AlreadyTopmost;
        }

        // 这套标志组合的含义：不改位置尺寸、不激活、不发 WM_WINDOWPOSCHANGING、
        // 不重排 owner 窗口、不复制被遮挡区域的位图（后者可避免窗口移动时的黑块/闪烁）
        let gentle_flags = SWP_NOMOVE
            | SWP_NOSIZE
            | SWP_NOACTIVATE
            | SWP_NOSENDCHANGING
            | SWP_NOOWNERZORDER
            | SWP_NOCOPYBITS;
        let _ = SetWindowPos(island, HWND_TOPMOST, 0, 0, 0, 0, gentle_flags);

        // Rare Win10/11 quirk (especially after Win+D / Show Desktop): Windows keeps the
        // WS_EX_TOPMOST bit set internally and treats SetWindowPos(HWND_TOPMOST) as a no-op
        // even though a normal non-topmost window or WorkerW is still sitting above us.
        // Win10/11 的罕见怪癖（尤其 Win+D 显示桌面之后）：系统内部仍保留 WS_EX_TOPMOST 位，
        // 于是把 SetWindowPos(HWND_TOPMOST) 当成空操作，而实际上普通窗口或 WorkerW 仍压在我们上面。
        // 解法：先显式降为非置顶把这一位清掉，再重新置顶，相当于强制刷新一次 Z 序。
        if covered_by_fg {
            let fg_is_topmost = ((GetWindowLongW(fg, GWL_EXSTYLE) as u32) & WS_EX_TOPMOST.0) != 0;
            // 只在「前台本身不是置顶窗口，或前台是桌面宿主」且确实仍压着我们时才做重建，
            // 以免两个置顶窗口互相争抢导致无限闪烁
            if (!fg_is_topmost || is_desktop_host_class(&fg_class)) && is_window_above(fg, island) {
                let _ = SetWindowPos(
                    island,
                    HWND_NOTOPMOST,
                    0,
                    0,
                    0,
                    0,
                    gentle_flags | SWP_NOREDRAW,
                );
                let _ = SetWindowPos(island, HWND_TOPMOST, 0, 0, 0, 0, gentle_flags);
                return TopmostCheckResult::ResetStuckBit;
            }
        }

        TopmostCheckResult::Restored
    }
}

/// Zero-polling, out-of-context WinEvent observer for discrete OS Z-order transitions
/// (`EVENT_SYSTEM_FOREGROUND`, `EVENT_SYSTEM_MINIMIZEEND`, `EVENT_SYSTEM_DESKTOPSWITCH`).
/// 零轮询的进程外 WinEvent 观察者，只在系统发生离散的 Z 序变化时通知主窗口：
/// 前台窗口切换、最小化恢复、虚拟桌面切换。
///
/// 采用 `WINEVENT_OUTOFCONTEXT` 让系统把回调投递到本线程的消息队列，
/// 因此回调里不能做耗时操作，只能 `PostMessage` 转交给主窗口线程处理。
/// 结构体持有 3 个钩子句柄，`Drop` 时自动注销，避免进程退出时泄漏系统钩子。
pub struct TopmostEventGuard {
    /// 依次对应前台切换、最小化恢复、桌面切换三个事件的钩子句柄。
    hooks: [HWINEVENTHOOK; 3],
}

impl TopmostEventGuard {
    /// 为指定窗口安装三个 WinEvent 钩子，返回持有句柄的守卫对象。
    ///
    /// 参数 `island`：接收同步消息的目标窗口，会存入全局原子变量供回调线程读取。
    /// 返回值需由调用方长期持有；一旦被 drop，钩子立即注销、置顶维护随之停止。
    pub fn install(island: HWND) -> Self {
        // Release 语义保证回调线程用 Acquire 读取时一定能看到完整的句柄值
        ZORDER_NOTIFY_HWND.store(island.0 as isize, Ordering::Release);
        let events = [
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_MINIMIZEEND,
            EVENT_SYSTEM_DESKTOPSWITCH,
        ];
        let mut hooks = [HWINEVENTHOOK::default(); 3];
        unsafe {
            for (slot, ev) in hooks.iter_mut().zip(events) {
                // 事件最小 ID 与最大 ID 传同一个值，表示只订阅这一种事件；
                // WINEVENT_SKIPOWNPROCESS 避免自己窗口的变化又回调自己，形成回环
                *slot = SetWinEventHook(
                    ev,
                    ev,
                    None,
                    Some(topmost_win_event_proc),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
                );
            }
        }
        Self { hooks }
    }

    /// 更新接收同步消息的目标窗口（例如窗口被重建后句柄变化）。
    ///
    /// 仅改写全局原子变量，钩子本身无需重装，开销极小。
    pub fn update_target(&self, island: HWND) {
        ZORDER_NOTIFY_HWND.store(island.0 as isize, Ordering::Release);
    }
}

impl Drop for TopmostEventGuard {
    /// 注销全部钩子并清空目标句柄。
    ///
    /// 先把全局句柄置 0，确保即使仍有回调在途，也不会往即将销毁的窗口投递消息。
    fn drop(&mut self) {
        ZORDER_NOTIFY_HWND.store(0, Ordering::Release);
        unsafe {
            for hook in self.hooks {
                if !hook.is_invalid() {
                    let _ = UnhookWinEvent(hook);
                }
            }
        }
    }
}

/// WinEvent 回调：把系统事件转成一条自定义消息投递给主窗口线程。
///
/// 参数均为系统提供，`event` 是事件类型，`hwnd` 是触发事件的窗口。
/// 这里刻意只做「投递」不做「处理」，因为该回调运行在系统上下文限制下，
/// 调用任何窗口操作都可能引发重入或死锁。
///
/// 跳过 `target == hwnd` 的情况：自己窗口引起的事件无需再通知自己。
unsafe extern "system" fn topmost_win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    let target = HWND(ZORDER_NOTIFY_HWND.load(Ordering::Acquire) as *mut core::ffi::c_void);
    if !target.is_invalid() && target != hwnd {
        let _ = PostMessageW(
            target,
            WM_APP_ZORDER_SYNC,
            WPARAM(event as usize),
            LPARAM(hwnd.0 as isize),
        );
    }
}

/// 判断 `candidate` 是否在 Z 序上位于 `reference` 之上（即更靠近用户）。
///
/// 实现方式是从 `reference` 出发沿 `GW_HWNDPREV` 向上逐级遍历，
/// 若途中遇到 `candidate` 则说明它压在 reference 上面。
///
/// 循环上限 256 是防御性设计：Z 序链理论上无环，但异常情况下可能因竞态出现自引用，
/// 加上界可确保函数必定终止，不会卡死 UI 线程。
fn is_window_above(candidate: HWND, reference: HWND) -> bool {
    if candidate.is_invalid() || reference.is_invalid() || candidate == reference {
        return false;
    }
    unsafe {
        let mut cur = reference;
        for _ in 0..256 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            // prev == cur 说明已到链首或数据异常，继续遍历没有意义
            if prev.is_invalid() || prev == cur {
                break;
            }
            if prev == candidate {
                return true;
            }
            cur = prev;
        }
    }
    false
}

/// 读取窗口的类名。
///
/// 返回空字符串表示读取失败（窗口已销毁或无权限）。
/// 缓冲区固定 96 个宽字符：Win32 类名上限为 256，但实际系统与常见应用类名都远短于 96，
/// 用定长栈上数组避免每次调用都堆分配，而 `GetClassNameW` 本身会按缓冲区截断，不会越界。
fn window_class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 96];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) };
    if len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..len as usize])
}

/// 判断类名是否属于 Windows 桌面宿主窗口。
///
/// `Progman` 是资源管理器桌面主窗口，`WorkerW` 是承载壁纸/图标图层的辅助窗口；
/// 两者都会铺满整个屏幕，必须与「全屏应用」区分开。
/// 比较时忽略大小写，因为不同 Windows 版本导出的大小写并不完全统一。
fn is_desktop_host_class(class_name: &str) -> bool {
    class_name.eq_ignore_ascii_case("Progman") || class_name.eq_ignore_ascii_case("WorkerW")
}

/// 判断类名是否属于系统外壳浮层（任务栏、开始菜单、多任务视图等）。
///
/// 这类窗口出现时应让灵动岛退让：它们代表用户正在进行的系统级操作，
/// 而且普遍是置顶窗口，强行压在其上会造成 UI 遮挡与 Z 序反复争抢。
/// 列表覆盖 Win10 与 Win11 两代实现（`XamlExplorerHostIslandWindow` 等是 Win11 新增类名）。
fn is_shell_flyout_class(class_name: &str) -> bool {
    matches!(
        class_name,
        "Shell_TrayWnd"
            | "Shell_SecondaryTrayWnd"
            | "Windows.UI.Core.CoreWindow"
            | "XamlExplorerHostIslandWindow"
            | "MultitaskingViewFrame"
            | "TaskListThumbnailWnd"
            | "NotifyIconOverflowWindow"
            | "TopLevelWindowForOverflowXamlIsland"
    )
}

/// 判断窗口外框是否完整覆盖显示器矩形。
///
/// 用「包含」而非「相等」判断，因为全屏窗口常带有不可见的调整边框，
/// 其外框会略微超出显示器边界（甚至坐标为负，见多显示器场景），
/// 严格相等会把这类真正的全屏窗口漏判。
fn covers_monitor(frame: RECT, monitor: RECT) -> bool {
    frame.left <= monitor.left
        && frame.top <= monitor.top
        && frame.right >= monitor.right
        && frame.bottom >= monitor.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验全屏判定使用物理显示器边界，并正确处理坐标为负的副屏。
    /// 负原点场景常见于「副屏在主屏左侧」的布局，是最容易写错的地方。
    #[test]
    fn fullscreen_uses_physical_monitor_bounds_including_negative_origins() {
        let monitor = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        assert!(covers_monitor(monitor, monitor));
        assert!(!covers_monitor(
            RECT {
                bottom: 1032,
                ..monitor
            },
            monitor
        ));
        assert!(!covers_monitor(RECT { left: 0, ..monitor }, monitor));
    }

    /// 校验桌面宿主与外壳浮层的类名分类在 Win10 / Win11 上都符合预期，
    /// 并确认 band 名称映射与常量一一对应。
    #[test]
    fn desktop_host_and_shell_flyout_classification_matches_win10_win11() {
        assert!(is_desktop_host_class("Progman"));
        assert!(is_desktop_host_class("WorkerW"));
        assert!(!is_desktop_host_class("Chrome_WidgetWin_1"));

        assert!(is_shell_flyout_class("Shell_TrayWnd"));
        assert!(is_shell_flyout_class("Windows.UI.Core.CoreWindow"));
        assert!(is_shell_flyout_class("XamlExplorerHostIslandWindow"));
        assert!(!is_shell_flyout_class("Progman"));
        assert!(!is_shell_flyout_class("WorkerW"));
        assert!(!is_shell_flyout_class("CabinetWClass"));

        assert_eq!(window_band_name(ZBID_DESKTOP), "ZBID_DESKTOP");
        assert_eq!(window_band_name(ZBID_UIACCESS), "ZBID_UIACCESS");
    }
}
