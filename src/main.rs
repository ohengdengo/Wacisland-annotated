//! Wacisland 程序入口。
//!
//! 本文件只做四件事：
//! 1. `main`：解析命令行、初始化日志、抢占单实例互斥体、安装 DPI 感知与 COM，
//!    然后把控制权交给 `run_app`；失败时弹出中文错误框兜底。
//! 2. `run_app`：按依赖顺序创建 GPU 设备、DWM 合成器、SMTC/歌词/Toast/音频采集，
//!    创建悬浮岛窗口，把全部资源打包成 `AppState` 存进线程局部变量 `APP`，
//!    随后进入手写 Win32 消息循环。
//! 3. 消息循环：交互态下用 `PeekMessageW` + `DwmFlush` 自驱到显示器刷新率；
//!    静止态用 `GetMessageW` 阻塞，完全由消息唤醒，做到零空转、零 CPU 占用。
//! 4. 三个窗口过程（`island_wndproc` / `tray_menu_wndproc` / `settings_wndproc`）
//!    都通过 `APP` 拿到同一份 `AppState`，各自处理自己窗口的消息。
//!
//! 需要特别小心的一点：`APP` 是线程局部的 `RefCell`，而 Win32 的
//! `SendMessageW` 会**同步重入**目标窗口的窗口过程。若在 `APP` 借用尚未释放时
//! 触发重入，`RefCell` 会 panic；release 构建是 `panic = "abort"`，这个 panic
//! 会直接终止进程、无法捕获。因此所有「可能引起窗口过程重入」的动作
//! （弹出托盘菜单、模态拖动窗口）都必须在借用结束后执行，
//! 见 `island_wndproc` 与 `settings_wndproc` 函数尾部的延迟动作段。
#![windows_subsystem = "windows"]

mod audio;
mod config;
mod desktop;
mod gfx;
mod island;
mod logger;
mod lyrics;
mod physics;
mod settings;
mod smtc;
mod toast;
mod tray;
mod update;
mod xiaoyu;

use std::cell::RefCell;
use std::time::{Duration, Instant};

use windows::core::w;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, HWND, LPARAM, LRESULT,
    RECT, WPARAM,
};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
use windows::Win32::System::Threading::{
    CreateMutexW, GetCurrentProcess, OpenProcess, TerminateProcess, WaitForSingleObject,
    PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Input::KeyboardAndMouse::ReleaseCapture;
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    ChangeWindowMessageFilterEx, DefWindowProcW, DispatchMessageW, FindWindowW, GetMessageW,
    GetWindowThreadProcessId, MsgWaitForMultipleObjectsEx, PeekMessageW, PostQuitMessage,
    RegisterWindowMessageW, SendMessageTimeoutW, SendMessageW, TranslateMessage, HTCAPTION,
    HWND_TOPMOST, MA_NOACTIVATE, MSG, MSGFLT_ALLOW, MWMO_INPUTAVAILABLE, PM_REMOVE, QS_ALLINPUT,
    SMTO_ABORTIFHUNG, SMTO_NORMAL, SWP_NOZORDER, SW_SHOW, WINDOWPOS, WM_ACTIVATE, WM_CLOSE,
    WM_COMMAND, WM_DISPLAYCHANGE, WM_DPICHANGED, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCLBUTTONDOWN, WM_QUIT, WM_RBUTTONUP, WM_SETCURSOR, WM_SETTINGCHANGE, WM_TIMER,
    WM_WINDOWPOSCHANGING,
};

use crate::audio::AudioSpectrum;
use crate::config::{AppConfig, GlassMaterial};
use crate::desktop::{TopmostEventGuard, WM_APP_ZORDER_SYNC};
use crate::gfx::backdrop::CompositionHost;
use crate::gfx::GpuContext;
use crate::island::{IslandEvent, IslandWindow, TIMER_CURSOR_POLL_ID, TIMER_PERF_FRAME_ID};
use crate::lyrics::{LyricController, LyricTrack, WM_APP_LYRICS_UPDATED};
use crate::settings::{SettingsAction, SettingsWindow, SETTINGS_TELEMETRY_TIMER_ID};
use crate::smtc::{SmtcController, WM_APP_SMTC_UPDATED};
use crate::toast::{ToastController, WM_APP_TOAST_RECEIVED};
use crate::tray::{
    TrayIcon, TrayMenuWindow, MENU_EXIT, MENU_MAT_ACRYLIC, MENU_MAT_LIQUID_GLASS, MENU_MAT_SOLID,
    MENU_OPEN_LOG, MENU_OPEN_SETTINGS, MENU_TOGGLE_EXPAND, MENU_TOGGLE_HIDE, MENU_TOGGLE_PERF,
    WM_APP_TRAY,
};

/// 整个 UI 线程的全局可变状态集合。
///
/// 生命周期：由 `run_app` 构造，存入线程局部 `APP`；消息循环退出时置回 `None`，
/// 从而按声明顺序逆序析构（先放掉窗口，再放 GPU），避免 DWM 合成器引用悬空。
///
/// 字段按职责分五组，见各分组注释。
struct AppState {
    // ---- 渲染基础设施：GPU 设备 + DWM 合成宿主，二者被所有窗口共享 ----
    gpu: GpuContext,
    comp_host: CompositionHost,
    // ---- 持久化配置：材质、隐藏、性能模式、Toast 开关等，改动后需 cfg.save() ----
    cfg: AppConfig,
    // ---- 媒体与歌词：SMTC 会话快照、歌词控制器、当前曲目的歌词轨（可能为空） ----
    smtc: SmtcController,
    lyrics: LyricController,
    active_lyric: Option<std::sync::Arc<LyricTrack>>,
    // ---- 通知与音频：Toast 队列、频谱采集（仅在需要时激活，避免常驻耗电） ----
    toast: ToastController,
    audio: AudioSpectrum,
    // ---- 主窗口：悬浮岛（唯一常驻窗口，负责所有自绘与命中测试） ----
    island: IslandWindow,
    // ---- 次级窗口：按需创建的设置窗口与托盘弹出菜单，关闭后置 None 释放资源 ----
    settings: Option<SettingsWindow>,
    tray_menu: Option<TrayMenuWindow>,
    // ---- RAII 守卫：托盘图标与置顶事件钩子，靠 Drop 自动清理，故用下划线前缀 ----
    _tray: TrayIcon,
    _zorder_guard: TopmostEventGuard,
    // ---- 运行时注册的自定义消息 ID（0 表示注册失败，使用前需判空） ----
    activate_msg: u32,
    taskbar_created_msg: u32,
    // ---- 内存回收调度：延迟回收截止时间 + 上次回收时间（节流用） ----
    release_cold_pages_at: Option<Instant>,
    last_memory_trim_at: Instant,
    // ---- 状态跳变检测：只在「展开→收起」「Toast 结束」这一帧触发延迟回收 ----
    was_expanded: bool,
    was_toast_active: bool,
}

impl AppState {
    /// 登记一次「延迟内存回收」，在 `delay_secs` 秒后允许执行一次 trim。
    ///
    /// 采用「取较晚者」的合并策略：若已有更晚的截止时间则保留，避免用户频繁操作
    /// 把回收不断提前，导致 GPU 表面刚释放又立刻重建，反而抖动。
    fn schedule_memory_trim(&mut self, delay_secs: u64) {
        let target = Instant::now() + Duration::from_secs(delay_secs);
        self.release_cold_pages_at = Some(match self.release_cold_pages_at {
            Some(existing) if existing > target => existing,
            _ => target,
        });
    }

    /// 由光标轮询定时器周期性调用，决定此刻是否真的回收内存。
    ///
    /// 三类触发条件：
    /// - 事件驱动：刚刚收起（变形模糊缓存过期）或 Toast 刚结束，延后几秒回收冷页；
    /// - 周期驱动：播放中 20s / 空闲 25s，且工作集超过 10MB 才动手；
    /// - 任何时刻都要求「没有活跃的次级窗口/展开态/连续渲染」，避免回收正在用的表面。
    ///
    /// `is_playing` 只影响周期长度，不影响事件驱动的延迟回收。
    fn maybe_trim_memory(&mut self, is_playing: bool) {
        let expanded = self.island.expanded;
        if self.was_expanded && !expanded {
            // Reclaim morph blur surface & expanded layout pages right after the 3s morph blur cache expires.
            self.schedule_memory_trim(4);
        }
        self.was_expanded = expanded;

        let toast_active = self.island.has_active_toast();
        if self.was_toast_active && !toast_active {
            // Reclaim Toast bitmap & audio pages shortly after the notification finishes.
            self.schedule_memory_trim(2);
        }
        self.was_toast_active = toast_active;

        let settings_busy = self
            .settings
            .as_ref()
            .is_some_and(|sw| !sw.is_idle_for_trim());
        if settings_busy
            || self.tray_menu.is_some()
            || expanded
            || self.island.needs_continuous_render()
        {
            return;
        }

        let now = Instant::now();
        let since_last = now.saturating_duration_since(self.last_memory_trim_at);
        if since_last < Duration::from_secs(8) {
            return;
        }

        let scheduled_due = self
            .release_cold_pages_at
            .is_some_and(|deadline| now >= deadline);
        let periodic_interval = if is_playing {
            Duration::from_secs(20)
        } else {
            Duration::from_secs(25)
        };
        let periodic_due = since_last >= periodic_interval && {
            let (ws_mb, _) = crate::gfx::get_process_memory_mb();
            ws_mb > 10.0
        };

        if scheduled_due || periodic_due {
            self.release_cold_pages_at = None;
            self.last_memory_trim_at = now;
            self.gpu.trim_gpu_memory();
            unsafe {
                let _ = EmptyWorkingSet(GetCurrentProcess());
            }
        }
    }
}

// 全局状态 `APP`：为什么是「线程局部 + RefCell」而不是「全局 Mutex」？
//
// 1. 线程局部（thread_local!）：`AppState` 里的 `GpuContext`、`CompositionHost`、
//    `IslandWindow` 等全部持有非 Send 的 COM / D3D / HWND 句柄，只能在创建它们的
//    UI 线程上使用。thread_local 从类型层面就杜绝了「别的线程顺手访问」的可能，
//    也不需要任何跨线程同步开销。
// 2. RefCell 而非 Mutex：全部访问都发生在同一个 UI 线程，不存在真实竞争，
//    Mutex 的加解锁纯属浪费；RefCell 只需一个借用计数即可，且能静态保证
//    「同一时刻至多一个 &mut」。
// 3. 代价是「运行时借用检查」：RefCell 的借用冲突会在运行时 panic，而 Win32 的
//    SendMessageW 是同步调用，会在借用期间重入窗口过程。因此所有窗口过程内部
//    一律使用 `try_borrow_mut()` 并容忍失败（重入时直接返回、交给外层处理），
//    并且把会引发重入的动作推迟到借用结束之后（见 `island_wndproc` /
//    `settings_wndproc` 尾部）。release 构建是 `panic = "abort"`，
//    一旦真的 panic 就是整个进程直接退出，没有 unwind 兜底，必须防患于未然。
// 4. `const { ... }` 初始化：编译期常量初始化，不产生运行时惰性初始化检查，
//    热路径（每帧消息循环里多次借用）上零额外开销。
thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}

/// 进程入口。负责「进门前的一切」：参数、日志、单实例、COM/DPI，以及出错兜底。
///
/// 流程：
/// 1. `update::Startup::from_args()` 先判断本次进程是否只是更新器拉起的短命进程，
///    若不是可运行形态则立刻返回，连日志都不初始化；
/// 2. 安装 Per-Monitor-V2 DPI 感知与 STA COM（SMTC、DWM 都要求 STA）；
/// 3. 抢占 `Local\Wacisland_SingleInstance_v1` 互斥体实现单实例；
/// 4. 调 `run_app` 进入真正的消息循环；
/// 5. 无论成功失败都要 `CoUninitialize` 配对释放 COM。
///
/// 注意：`_mutex` 必须在整个进程期间存活，否则句柄一释放互斥体就没了，
/// 因此它绑定在 `main` 的栈上直到函数结束。
fn main() {
    let Some(update_startup) = update::Startup::from_args() else {
        return;
    };
    logger::init();
    // 开机自启时（--autostart）行为要更克制：不弹窗、不抢焦点，重复实例直接退出。
    let started_at_sign_in = std::env::args_os().any(|arg| arg == "--autostart");

    // 必须在创建任何窗口之前设置 DPI 感知，否则窗口会被系统按 96DPI 位图拉伸。
    // COM 用 STA（APARTMENTTHREADED）：SMTC 与 DWM 的接口都要求单线程套间。
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
    }

    let activate_msg = unsafe { RegisterWindowMessageW(w!("Wacisland_Activate_Settings_v1")) };

    // 用全局注册消息（RegisterWindowMessageW）而不是 WM_APP+n：注册消息的数值在
    // 整个系统范围内唯一且稳定，即使主实例已提权、副实例普通权限，也能用同一个
    // 数值互相通信（再配合 ChangeWindowMessageFilterEx 放行 UIPI 过滤）。
    // Bulletproof single-instance guard (handles both ERROR_ALREADY_EXISTS & ERROR_ACCESS_DENIED across elevation)
    let _mutex = unsafe {
        let mut m = CreateMutexW(None, false, w!("Local\\Wacisland_SingleInstance_v1"));
        let last_err = GetLastError();
        // 三种情况都视为「已有实例」：
        // - m.is_err()：创建失败；
        // - ERROR_ALREADY_EXISTS：同名互斥体已存在（正常重复启动）；
        // - ERROR_ACCESS_DENIED：已有实例提权创建，当前低权限进程连打开都被拒。
        let already_running =
            m.is_err() || last_err == ERROR_ALREADY_EXISTS || last_err == ERROR_ACCESS_DENIED;
        if already_running {
            // 开机自启场景下静默退出即可，不要弹窗打扰用户登录。
            if started_at_sign_in {
                CoUninitialize();
                return;
            }
            logger::info(
                "BOOT",
                &format!(
                    "Secondary instance detected (err={:?}); activating existing Wacisland",
                    last_err
                ),
            );
            let mut took_over = false;
            if let Ok(existing_hwnd) = FindWindowW(w!("Wacisland_MainPill_Class"), None) {
                // 必须用 SendMessageTimeoutW 而不是 SendMessageW：对端若已卡死，
                // SendMessageW 会无限期阻塞，这里 2 秒超时后走「接管」分支。
                let mut _res: usize = 0;
                let ok = SendMessageTimeoutW(
                    existing_hwnd,
                    activate_msg,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_ABORTIFHUNG | SMTO_NORMAL,
                    2000,
                    Some(&mut _res),
                );
                if ok.0 != 0 {
                    logger::info("BOOT", "Existing instance responded and activated Settings");
                    CoUninitialize();
                    return;
                }
                // Only take over if we can genuinely terminate the hung zombie process
                // 中文：只有在确实能杀掉僵死进程时才接管，否则宁可自己退出，
                // 保证「系统里永远只有一个 Wacisland」这条不变量。
                let mut pid: u32 = 0;
                GetWindowThreadProcessId(existing_hwnd, Some(&mut pid));
                if pid != 0 {
                    if let Ok(proc_h) = OpenProcess(
                        PROCESS_TERMINATE | PROCESS_SYNCHRONIZE,
                        false,
                        pid,
                    ) {
                        if TerminateProcess(proc_h, 1).is_ok() {
                            let _ = WaitForSingleObject(proc_h, 1500);
                            took_over = true;
                            logger::warn(
                                "BOOT",
                                &format!("Terminated unresponsive zombie PID={}; taking over", pid),
                            );
                        }
                        let _ = CloseHandle(proc_h);
                    }
                }
            }
            if !took_over {
                logger::info("BOOT", "Exiting secondary instance to guarantee single process");
                CoUninitialize();
                return;
            }
            if let Ok(h) = m {
                let _ = CloseHandle(h);
            }
            m = CreateMutexW(None, false, w!("Local\\Wacisland_SingleInstance_v1"));
        }
        m.ok()
    };

    // 接管成功后旧互斥体随旧进程一起消失，这里重新抢占一次，拿到本次进程的所有权。
    // （否则 `_mutex` 里保存的仍是那个已失效的句柄，单实例保护形同虚设。）
    if let Err(err) = run_app(activate_msg, &update_startup) {
        logger::error("BOOT", &format!("Fatal initialization error: {:?}", err));
        if update_startup.validating() {
            unsafe { CoUninitialize(); }
            return;
        }
        let msg = format!("Wacisland 初始化失败：\n{:?}", err);
        let wmsg = windows::core::HSTRING::from(msg);
        unsafe {
            windows::Win32::UI::WindowsAndMessaging::MessageBoxW(
                None,
                &wmsg,
                w!("Wacisland"),
                windows::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
            );
        }
    }

    logger::info("BOOT", "========== Wacisland clean shutdown ==========");
    unsafe {
        CoUninitialize();
    }
}

/// 创建全部子系统、组装 `AppState` 并运行消息循环，直到窗口关闭。
///
/// # 参数
/// - `activate_msg`：全局注册的「唤醒并打开设置」消息 ID，存进 `AppState` 供
///   `island_wndproc` 比对，同时也用于放行 UIPI 过滤。
/// - `update_startup`：更新器启动上下文，决定是否在启动后自动检查更新。
///
/// # 返回
/// 初始化阶段的错误（GPU/合成器/窗口创建失败）直接向上抛给 `main` 弹框；
/// 消息循环本身不返回错误，`WM_QUIT` 即视为正常退出。
///
/// # 顺序约定
/// 必须先建 `GpuContext` 再建 `CompositionHost`，先建窗口再 `set_notify_hwnd`，
/// 否则后台线程的首个通知会打到空句柄上被丢弃。
fn run_app(activate_msg: u32, update_startup: &update::Startup) -> windows::core::Result<()> {
    let cfg = AppConfig::load();
    let gpu = GpuContext::new()?;
    logger::info(
        "GFX",
        &format!(
            "GPU initialized: '{}' (hardware={})",
            gpu.gpu_name, gpu.is_hardware
        ),
    );
    let comp_host = CompositionHost::new()?;
    let smtc = SmtcController::start(cfg.smtc_auto_select, cfg.smtc_manual_source_id.clone());
    let lyrics = LyricController::start();
    let toast = ToastController::start(cfg.toast_enabled);
    let audio = AudioSpectrum::start();
    let island = IslandWindow::create(&gpu, &comp_host, &cfg, island_wndproc)?;
    unsafe {
        // Allow non-elevated secondary instances to wake an elevated primary instance across UIPI
        // 中文：UIPI 默认会拦截低权限进程向高权限窗口发送消息，
        // 这里显式放行 activate_msg，让「普通权限再点一次图标」也能唤起已提权的实例。
        let _ = ChangeWindowMessageFilterEx(island.hwnd, activate_msg, MSGFLT_ALLOW, None);
    }
    // 后台线程（SMTC/歌词/Toast）统一把通知投递到岛窗口，由 UI 线程串行处理，
    // 避免任何跨线程直接触碰 AppState。
    smtc.set_notify_hwnd(island.hwnd);
    lyrics.set_notify_hwnd(island.hwnd);
    toast.set_notify_hwnd(island.hwnd);
    let tray = TrayIcon::new(island.hwnd);
    let zorder_guard = TopmostEventGuard::install(island.hwnd);
    let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

    let open_settings_on_start = std::env::args().any(|a| a == "--settings");

    // 组装全局状态。注意 `release_cold_pages_at` 初值是「5 秒后」，
    // 让启动阶段的临时表面（字体缓存、首帧纹理）有机会先被回收一次。
    // `last_memory_trim_at` 故意回拨 30 秒，避免启动瞬间就触发周期回收。
    let mut state = AppState {
        gpu,
        comp_host,
        cfg,
        smtc,
        lyrics,
        active_lyric: None,
        toast,
        audio,
        island,
        settings: None,
        tray_menu: None,
        _tray: tray,
        _zorder_guard: zorder_guard,
        activate_msg,
        taskbar_created_msg,
        release_cold_pages_at: Some(Instant::now() + Duration::from_secs(5)),
        last_memory_trim_at: Instant::now() - Duration::from_secs(30),
        was_expanded: false,
        was_toast_active: false,
    };

    let snap = state.smtc.snapshot();
    state.lyrics.sync_media(&snap, &state.cfg);
    state.active_lyric = state.lyrics.current_track();
    render_island(
        &mut state.island,
        &state.gpu,
        &state.cfg,
        &snap,
        &state.audio,
        state.active_lyric.as_deref(),
    );

    if open_settings_on_start {
        open_or_focus_settings(&mut state);
    }

    let theme = state.cfg.theme_mode;
    // 启动自动检查更新：用 then() 延迟求值，未开启时不会去读 settings 句柄。
    // 锚点取设置窗口 HWND（若已打开），这样更新对话框会以设置窗口为父窗口居中。
    let startup_check = (state.cfg.auto_check_updates && !update_startup.recovered()).then(|| {
        state.settings.as_ref().map_or(HWND::default(), |settings| settings.hwnd)
    });
    APP.with(|cell| {
        *cell.borrow_mut() = Some(state);
    });
    update_startup.started(theme);
    if let Some(anchor) = startup_check {
        update::check(false, anchor, theme);
    }

    // 手写 Win32 消息循环，两种驱动模式按需切换：
    //
    // - 连续渲染态（悬停/展开/Toast 动画中）：用 PeekMessageW 非阻塞地把消息抽干，
    //   再主动渲染一帧，然后用 DwmFlush 对齐显示器 VSync 节流。这样帧率自然跟随
    //   60/120/144/165/240Hz，且不需要自己算 sleep 时间。
    // - 静止态：用 GetMessageW 阻塞等待。没有消息就完全不占 CPU，
    //   所有更新（SMTC/歌词/Toast/定时器）都由消息唤醒，零空转。
    //
    // 两种模式都必须检查 `needs_gpu_recovery`：GPU 设备丢失后不能继续渲染，
    // 否则每帧都失败并刷日志，必须先把管线重建好。
    // Present at display refresh during interaction and wait for timer
    // messages when the remaining changes are only spectrum or playback time.
    unsafe {
        let mut msg = MSG::default();
        loop {
            // 每轮先「偷看」状态，判断本轮该用哪种驱动方式。
            // 用 try_borrow 而不是 borrow：万一正处于某个窗口过程的借用中，
            // 这里退化成 (false, false) 走阻塞分支，绝不会 panic。
            let (continuous_uncapped, needs_recovery) = APP.with(|cell| {
                if let Ok(opt) = cell.try_borrow() {
                    if let Some(app) = opt.as_ref() {
                        let rec = app.island.needs_gpu_recovery;
                        // 性能模式下强制关掉连续渲染，只走定时器帧。
                        let cont = !rec
                            && !app.cfg.performance_mode
                            && app.island.needs_continuous_render();
                        return (cont, rec);
                    }
                }
                (false, false)
            });

            // GPU 设备丢失（驱动更新/休眠唤醒/TDR）后的恢复路径：
            // 不阻塞等待消息，而是先重建管线，再 sleep 250ms 让驱动缓一缓，
            // 然后 continue 重新评估状态。失败则下一轮重试，形成自愈循环。
            if needs_recovery {
                APP.with(|cell| {
                    if let Ok(mut opt) = cell.try_borrow_mut() {
                        if let Some(app) = opt.as_mut() {
                            recover_gpu_pipeline(app);
                        }
                    }
                });
                std::thread::sleep(std::time::Duration::from_millis(250));
                continue;
            }

            if continuous_uncapped {
                let mut quit = false;
                // 非阻塞抽干队列：只处理消息、不等待，抽完立刻渲染。
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    if msg.message == WM_QUIT {
                        quit = true;
                        break;
                    }
                    // 更新器的模态对话框消息需要单独翻译（Tab/回车/快捷键），
                    // 不能走标准 TranslateMessage。
                    if !update::translate_dialog_message(&msg) {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
                if quit {
                    break;
                }

                // Render & pace cleanly on DWM hardware VSync (60/120/144/165/240/280 Hz!)
                // 中文：渲染一帧。注意借用范围被严格限制在 APP.with 内部，
                // 渲染过程中不会有任何 SendMessageW，因此不会重入。
                let frame_t0 = std::time::Instant::now();
                APP.with(|cell| {
                    if let Ok(mut opt) = cell.try_borrow_mut() {
                        if let Some(app) = opt.as_mut() {
                            let snap = app.smtc.snapshot();
                            render_island(
                                &mut app.island,
                                &app.gpu,
                                &app.cfg,
                                &snap,
                                &app.audio,
                                app.active_lyric.as_deref(),
                            );
                        }
                    }
                });

                // Sync to exact DWM monitor VSync; if DwmFlush fails or returns instantly
                // (lock screen / RDP / occluded), wait interruptibly so mouse/UI wakes in 0ms!
                // 中文：DwmFlush 会阻塞到下一次 DWM 合成提交，是最省 CPU 的 VSync 等待方式。
                // 但锁屏/远程桌面/窗口被完全遮挡时它可能立刻返回（elapsed < 1.2ms），
                // 这时必须自己补一个「可被输入打断」的等待（MsgWaitForMultipleObjectsEx），
                // 否则会变成满载空转，且鼠标移动要等到下一帧才响应。
                let flush_ok = DwmFlush().is_ok();
                if !flush_ok || frame_t0.elapsed().as_micros() < 1200 {
                    let _ = MsgWaitForMultipleObjectsEx(
                        None,
                        16,
                        QS_ALLINPUT,
                        MWMO_INPUTAVAILABLE,
                    );
                }
            } else {
                // 静止态：阻塞直到有消息。返回值语义：
                // - 0：收到 WM_QUIT；-1（0xFFFFFFFF）：出错；其余为消息句柄，均视为退出。
                let res = GetMessageW(&mut msg, None, 0, 0);
                if !res.as_bool() || res.0 == -1 {
                    break;
                }
                if !update::translate_dialog_message(&msg) {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        }
    }

    update::close();
    // 显式把 AppState 置空：让 D3D/DWM 资源在 COM 反初始化之前按逆序析构，
    // 否则合成器可能在已失效的 STA 上做释放，导致退出时卡顿甚至崩溃。
    APP.with(|cell| {
        *cell.borrow_mut() = None;
    });
    Ok(())
}

/// 渲染一帧悬浮岛，并顺带同步音频采集的激活状态。
///
/// 之所以单独抽成函数，是因为「先渲染、再根据渲染结果决定是否需要音频」
/// 这个顺序在十几处消息分支里都要重复，抽出来可保证顺序永不被写反。
fn render_island(
    island: &mut IslandWindow,
    gpu: &GpuContext,
    cfg: &AppConfig,
    snap: &crate::smtc::MediaSnapshot,
    audio: &AudioSpectrum,
    lyric_track: Option<&LyricTrack>,
) {
    island.tick_and_render(gpu, cfg, snap, audio.levels(), lyric_track);
    audio.set_active(island.wants_audio(cfg, snap));
}

/// GPU 设备失效后的自动恢复：重建设备 + 交换链 + 所有依赖 HWND 的组件。
///
/// 触发时机：`island.needs_gpu_recovery` 被置位（D3D 返回 DEVICE_REMOVED /
/// DEVICE_RESET，常见于驱动更新、休眠唤醒、TDR 超时）。
///
/// 恢复流程（顺序不可调换）：
/// 1. 先丢弃托盘菜单与设置窗口——它们持有旧设备的表面，必须先释放才能建新设备；
/// 2. `GpuContext::new()` 重新枚举适配器、创建设备；
/// 3. `IslandWindow::create()` 用新设备重建窗口与交换链（旧窗口随之销毁）；
/// 4. 把新 HWND 重新登记给 SMTC/歌词/Toast 三个后台通知源，否则通知会打空；
/// 5. 重建托盘图标与置顶钩子的目标窗口；
/// 6. 整体替换 `gpu`/`island`，立即渲染一帧让界面恢复可见。
///
/// 任何一步失败只记录日志并返回：外层消息循环会继续检测
/// `needs_gpu_recovery` 并重试，不会让进程卡死或崩溃。
fn recover_gpu_pipeline(app: &mut AppState) {
    logger::warn("GFX", "Attempting automatic GPU / SwapChain recovery after device loss...");
    // 次级窗口依赖旧设备，先关闭；它们的表面不随新设备自动迁移。
    app.tray_menu = None;
    app.settings = None;
    match GpuContext::new() {
        Ok(new_gpu) => {
            match IslandWindow::create(&new_gpu, &app.comp_host, &app.cfg, island_wndproc) {
                Ok(new_island) => {
                    // 新窗口是全新 HWND，所有后台通知源必须重新绑定，
                    // 否则后续的媒体/歌词/Toast 更新会 PostMessage 到已销毁的窗口。
                    app.smtc.set_notify_hwnd(new_island.hwnd);
                    app.lyrics.set_notify_hwnd(new_island.hwnd);
                    app.toast.set_notify_hwnd(new_island.hwnd);
                    app._tray = TrayIcon::new(new_island.hwnd);
                    app._zorder_guard.update_target(new_island.hwnd);
                    app.gpu = new_gpu;
                    app.island = new_island;
                    // 立即渲染一帧：恢复期间窗口是空白的，早一帧出画面就少一帧闪烁。
                    let snap = app.smtc.snapshot();
                    render_island(
                        &mut app.island,
                        &app.gpu,
                        &app.cfg,
                        &snap,
                        &app.audio,
                        app.active_lyric.as_deref(),
                    );
                    logger::info("GFX", "GPU / SwapChain recovery succeeded");
                }
                Err(err) => {
                    logger::error("GFX", &format!("GPU recovery IslandWindow::create failed: {:?}", err));
                }
            }
        }
        Err(err) => {
            logger::error("GFX", &format!("GPU recovery GpuContext::new failed: {:?}", err));
        }
    }
}

/// 打开设置窗口；若已存在则只做聚焦，并顺带安排一次延迟内存回收。
///
/// 已存在时不再重建窗口，避免用户重复点击导致窗口闪烁或丢失滚动位置。
fn open_or_focus_settings(app: &mut AppState) {
    if let Some(ref mut sw) = app.settings {
        sw.focus();
        app.schedule_memory_trim(4);
        return;
    }
    match SettingsWindow::create(&app.gpu, &app.comp_host, &app.cfg, settings_wndproc) {
        Ok(mut sw) => {
            logger::info("SETTINGS", "Settings window opened");
            let snap = app.smtc.snapshot();
            sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
            app.settings = Some(sw);
            app.schedule_memory_trim(4);
        }
        Err(err) => {
            logger::error("SETTINGS", &format!("Failed to open Settings: {:?}", err));
        }
    }
}

/// 关闭设置窗口并立刻做一次内存回收。
///
/// 设置窗口是最大的内存消费者（多张位图 + 独立交换链），关闭时若不主动 trim，
/// 工作集要等到下一次周期回收才会降下来，任务管理器里会显得「关窗不还内存」。
fn close_settings(app: &mut AppState) {
    if app.settings.take().is_some() {
        app.island.release_hidden_surfaces_if_hidden();
        app.gpu.trim_gpu_memory();
        unsafe {
            let _ = EmptyWorkingSet(GetCurrentProcess());
        }
        app.last_memory_trim_at = Instant::now();
        app.schedule_memory_trim(3);
        let (ws, priv_mb) = crate::gfx::get_process_memory_mb();
        logger::info(
            "SETTINGS",
            &format!(
                "Settings window destroyed & trimmed (WS={:.2} MB, PrivateCommit={:.2} MB)",
                ws, priv_mb
            ),
        );
    }
}

/// 用系统默认程序打开日志文件（便于用户反馈问题时直接附上日志）。
fn open_log_file() {
    let path = logger::log_path();
    let wide = windows::core::HSTRING::from(path.as_os_str());
    unsafe {
        ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOW);
    }
}

/// 把「悬浮岛上的用户交互结果」翻译成对 `AppState` 的操作。
///
/// `pending_menu` 是延迟动作的载体：右键菜单不能在借用内创建（创建窗口会触发
/// 消息重入），所以这里只记录锚点坐标，由调用方在借用结束后再真正弹菜单。
/// 它的双层 `Option` 含义：外层 None = 无动作；`Some(None)` = 托盘右键（用默认
/// 锚点）；`Some(Some((x, y)))` = 岛内右键（用指定坐标）。
fn handle_island_event(
    app: &mut AppState,
    ev: IslandEvent,
    pending_menu: &mut Option<Option<(i32, i32)>>,
) {
    match ev {
        IslandEvent::None => {}
        IslandEvent::OpenSettings => open_or_focus_settings(app),
        IslandEvent::ShowContextMenu(x, y) => {
            *pending_menu = Some(Some((x, y)));
        }
        IslandEvent::MediaCmd(cmd) => {
            app.smtc.send(cmd);
        }
        IslandEvent::CycleSession(dir) => {
            app.smtc.cycle_session(dir);
        }
    }
}

/// 取 `LPARAM` 的低 16 位并按有符号解释，得到鼠标 X 坐标。
///
/// 必须转 `i16`：多显示器下左/上方向的负坐标就编码在高位为 1 的低字里，
/// 直接当 `u16` 用会得到 65000 多这样的错误坐标。
fn loword_i32(lp: LPARAM) -> i32 {
    (lp.0 & 0xFFFF) as i16 as i32
}

/// 取 `LPARAM` 的高 16 位并按有符号解释，得到鼠标 Y 坐标。理由同 [`loword_i32`]。
fn hiword_i32(lp: LPARAM) -> i32 {
    ((lp.0 >> 16) & 0xFFFF) as i16 as i32
}

/// 悬浮岛主窗口的窗口过程（三个 WndProc 中最核心的一个）。
///
/// 分工：
/// - `island_wndproc`（本函数）：主窗口消息、所有自定义通知、托盘回调、菜单命令；
///   它是唯一接收后台线程通知的窗口。
/// - `tray_menu_wndproc`：托盘弹出菜单自己的窗口，只处理悬停/点击/失焦/ESC。
/// - `settings_wndproc`：设置窗口，处理控件命中测试、滚轮、DPI 变化、标题栏拖动。
/// 三个过程都通过 `APP` 访问同一份状态，靠 `hwnd` 比对确认消息确实属于自己，
/// 因为 `AppState` 里同时存在多个窗口。
///
/// 自定义消息（`WM_APP_*` 系列，值域 0x8000..0xBFFF 由应用自由使用）的作用：
/// - `WM_APP_SMTC_UPDATED`：SMTC 后台线程发现媒体会话变化，请求 UI 刷新；
/// - `WM_APP_LYRICS_UPDATED`：歌词线程拿到新的一句，请求重绘歌词；
/// - `WM_APP_TOAST_RECEIVED`：Toast 服务收到系统通知，请求弹出气泡；
/// - `WM_APP_TRAY`：托盘图标回调（`lparam` 低字是鼠标事件类型）；
/// - `WM_APP_ZORDER_SYNC`：桌面置顶钩子发现别的窗口抢了置顶，请求重新压回顶层。
/// 用 PostMessage 投递而不是跨线程直接调用，是为了把所有状态修改都串行化到 UI 线程。
///
/// # 重入安全
/// 整个函数体的状态访问都包在 `try_borrow_mut()` 里，失败就静默跳过。
/// 真正会引发重入的动作（弹菜单）被推迟到借用结束之后，见函数尾部。
unsafe extern "system" fn island_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // 必须在进入 APP 借用之前返回：激活类消息是「不抢焦点」的，
    // 返回 MA_NOACTIVATE 可避免点击岛时把前台窗口切走。
    if msg == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }

    let mut handled = false;
    // 延迟动作载体：借用期间只记录，借用结束后再执行（详见函数尾部）。
    let mut pending_menu: Option<Option<(i32, i32)>> = None;

    APP.with(|cell| {
        // try_borrow_mut 而非 borrow_mut：若此刻状态正被外层借用（重入场景），
        // 直接放弃处理并让 DefWindowProc 兜底，绝不 panic。
        let Ok(mut opt) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = opt.as_mut() else {
            return;
        };

        // 全局注册消息不能用 match 常量分支，只能在 match 之前用 if 比较。
        if msg == app.activate_msg && app.activate_msg != 0 {
            logger::info("BOOT", "Activated by secondary instance -> raising island & opening Settings");
            if app.cfg.hidden {
                app.cfg.hidden = false;
                app.cfg.save();
            }
            app.island.raise_topmost();
            app.island.mark_dirty();
            let snap = app.smtc.snapshot();
            render_island(
                &mut app.island,
                &app.gpu,
                &app.cfg,
                &snap,
                &app.audio,
                app.active_lyric.as_deref(),
            );
            open_or_focus_settings(app);
            handled = true;
            return;
        }

        // Explorer 重启后托盘图标会被清空，收到 TaskbarCreated 必须重新注册图标，
        // 并顺手把岛重新压回顶层（任务栏重建常伴随 Z 序洗牌）。
        if msg == app.taskbar_created_msg && app.taskbar_created_msg != 0 {
            logger::info("SHELL", "Explorer TaskbarCreated received -> restoring tray icon & island topmost");
            app._tray = TrayIcon::new(app.island.hwnd);
            let own_overlay = app.tray_menu.as_ref().map(|m| m.hwnd);
            app.island.ensure_topmost_if_needed(own_overlay);
            handled = true;
            return;
        }

        match msg {
            WM_APP_ZORDER_SYNC => {
                let own_overlay = app.tray_menu.as_ref().map(|m| m.hwnd);
                app.island.ensure_topmost_if_needed(own_overlay);
                handled = true;
            }
            WM_WINDOWPOSCHANGING => {
                // 在窗口位置真正生效前「劫持」Z 序参数：只要不是我们自己让出置顶
                // （SWP_NOZORDER 未设）、当前不是置顶、岛可见且没有弹出菜单、
                // 且该显示器上没有全屏应用，就强制改回 HWND_TOPMOST。
                // 这是防止被其他置顶窗口（如输入法、游戏启动器）压下去的关键一招。
                if lparam.0 != 0 {
                    let wp = &mut *(lparam.0 as *mut WINDOWPOS);
                    if (wp.flags & SWP_NOZORDER).0 == 0
                        && wp.hwndInsertAfter != HWND_TOPMOST
                        && app.island.is_visible
                        && app.tray_menu.is_none()
                        && !crate::desktop::fullscreen_on_island_monitor(hwnd)
                    {
                        wp.hwndInsertAfter = HWND_TOPMOST;
                    }
                }
            }
            WM_TIMER => {
                // 光标轮询定时器：低频心跳，负责全屏检测、光标跟随、液体玻璃采样
                // 和内存回收；只有确实需要时才顺带渲染一帧。
                if wparam.0 == TIMER_CURSOR_POLL_ID {
                    app.island.refresh_fullscreen(&app.cfg);
                    app.island.poll_cursor(&app.cfg);
                    app.island.poll_liquid_glass(&app.gpu, &app.cfg);
                    let snap = app.smtc.snapshot();
                    app.maybe_trim_memory(snap.has_session && snap.is_playing);
                    if app.island.should_render_on_cursor_timer(&app.cfg) {
                        render_island(
                            &mut app.island,
                            &app.gpu,
                            &app.cfg,
                            &snap,
                            &app.audio,
                            app.active_lyric.as_deref(),
                        );
                    }
                    handled = true;
                } else if wparam.0 == TIMER_PERF_FRAME_ID {
                    // 性能模式下的固定帧率节拍：不做自适应，按定时器节奏渲染。
                    let snap = app.smtc.snapshot();
                    render_island(
                        &mut app.island,
                        &app.gpu,
                        &app.cfg,
                        &snap,
                        &app.audio,
                        app.active_lyric.as_deref(),
                    );
                    handled = true;
                }
            }
            WM_APP_TOAST_RECEIVED => {
                if app.cfg.toast_enabled {
                    if let Some(notif) = app.toast.take_latest() {
                        crate::toast::play_toast_sound(
                            app.cfg.toast_sound,
                            app.cfg.toast_volume_percent,
                        );
                        app.island.show_toast(notif);
                        let snap = app.smtc.snapshot();
                        render_island(
                            &mut app.island,
                            &app.gpu,
                            &app.cfg,
                            &snap,
                            &app.audio,
                            app.active_lyric.as_deref(),
                        );
                        app.schedule_memory_trim(8);
                    }
                }
                handled = true;
            }
            WM_APP_SMTC_UPDATED => {
                // 媒体会话变化（换歌/播放暂停/切设备）：先同步歌词轨，再重绘，
                // 最后按需刷新设置窗口的媒体卡片。
                let snap = app.smtc.snapshot();
                app.lyrics.sync_media(&snap, &app.cfg);
                app.active_lyric = app.lyrics.current_track();
                app.island.mark_dirty();
                render_island(
                    &mut app.island,
                    &app.gpu,
                    &app.cfg,
                    &snap,
                    &app.audio,
                    app.active_lyric.as_deref(),
                );
                if let Some(ref mut sw) = app.settings {
                    if sw.needs_media_refresh() {
                        sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    }
                }
                app.schedule_memory_trim(6);
                handled = true;
            }
            WM_APP_LYRICS_UPDATED => {
                app.active_lyric = app.lyrics.current_track();
                let snap = app.smtc.snapshot();
                app.island.mark_dirty();
                render_island(
                    &mut app.island,
                    &app.gpu,
                    &app.cfg,
                    &snap,
                    &app.audio,
                    app.active_lyric.as_deref(),
                );
                handled = true;
            }
            WM_MOUSEMOVE => {
                app.island.on_mouse_move(loword_i32(lparam), hiword_i32(lparam));
                app.island.apply_cursor(&app.cfg);
                handled = true;
            }
            WM_SETCURSOR => {
                app.island.apply_cursor(&app.cfg);
                handled = true;
            }
            WM_SETTINGCHANGE => {
                crate::gfx::refresh_system_theme();
                app.island.refresh_system_animation();
                let snap = app.smtc.snapshot();
                render_island(
                    &mut app.island,
                    &app.gpu,
                    &app.cfg,
                    &snap,
                    &app.audio,
                    app.active_lyric.as_deref(),
                );
                if let Some(ref mut sw) = app.settings {
                    sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                }
                handled = true;
            }
            WM_LBUTTONDOWN => {
                app.island.on_lbutton_down(loword_i32(lparam), hiword_i32(lparam));
                handled = true;
            }
            WM_LBUTTONUP => {
                let snap = app.smtc.snapshot();
                let ev = app.island.on_lbutton_up(
                    loword_i32(lparam),
                    hiword_i32(lparam),
                    &app.cfg,
                    &snap,
                );
                handle_island_event(app, ev, &mut pending_menu);
                handled = true;
            }
            WM_RBUTTONUP => {
                let ev = app.island.on_rbutton_up();
                handle_island_event(app, ev, &mut pending_menu);
                handled = true;
            }
            WM_DISPLAYCHANGE => {
                // 分辨率/显示器拓扑变化：窗口可能落在已消失的屏幕上，
                // 直接回到主显示器居中并标脏重绘。
                app.island.recenter_on_primary();
                app.island.mark_dirty();
                handled = true;
            }
            WM_DPICHANGED => {
                app.island.apply_system_dpi(&app.gpu, &app.cfg, (wparam.0 & 0xFFFF) as u32);
                app.island.mark_dirty();
                handled = true;
            }
            WM_APP_TRAY => {
                // 托盘回调：lparam 低字是鼠标事件；左键/双击打开设置，右键弹菜单。
                // 右键同样只记录锚点，真正弹菜单留到借用结束之后。
                let ev = (lparam.0 & 0xFFFF) as u32;
                if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                    app.tray_menu = None;
                    open_or_focus_settings(app);
                } else if ev == WM_RBUTTONUP {
                    pending_menu = Some(None);
                }
                handled = true;
            }
            WM_COMMAND => {
                // 菜单项点击。配置类命令只改内存中的 cfg，最后统一 save + 重渲染，
                // 避免每个分支都写一遍持久化逻辑。
                let cmd_id = wparam.0 & 0xFFFF;
                let mut cfg_dirty = false;
                match cmd_id {
                    MENU_OPEN_SETTINGS => open_or_focus_settings(app),
                    MENU_TOGGLE_EXPAND => {
                        let next = !app.island.expanded;
                        app.island.set_expanded(next);
                    }
                    MENU_MAT_SOLID => {
                        app.cfg.material = GlassMaterial::Solid;
                        logger::info("CONFIG", "Material switched to Solid via menu");
                        cfg_dirty = true;
                    }
                    MENU_MAT_ACRYLIC => {
                        app.cfg.material = GlassMaterial::Acrylic;
                        logger::info("CONFIG", "Material switched to Acrylic via menu");
                        cfg_dirty = true;
                    }
                    MENU_MAT_LIQUID_GLASS => {
                        app.cfg.material = GlassMaterial::LiquidGlass;
                        logger::info("CONFIG", "Material switched to LiquidGlass via menu");
                        cfg_dirty = true;
                    }
                    MENU_TOGGLE_PERF => {
                        app.cfg.performance_mode = !app.cfg.performance_mode;
                        logger::info(
                            "CONFIG",
                            &format!("Performance mode -> {}", app.cfg.performance_mode),
                        );
                        cfg_dirty = true;
                    }
                    MENU_TOGGLE_HIDE => {
                        app.cfg.hidden = !app.cfg.hidden;
                        logger::info("CONFIG", &format!("Hidden -> {}", app.cfg.hidden));
                        cfg_dirty = true;
                    }
                    MENU_OPEN_LOG => open_log_file(),
                    MENU_EXIT => {
                        logger::info("APP", "Exit requested from menu");
                        PostQuitMessage(0);
                    }
                    _ => {}
                }
                if cfg_dirty {
                    app.cfg.save();
                    let snap = app.smtc.snapshot();
                    app.lyrics.sync_media(&snap, &app.cfg);
                    app.active_lyric = app.lyrics.current_track();
                    app.island.mark_dirty();
                    render_island(
                        &mut app.island,
                        &app.gpu,
                        &app.cfg,
                        &snap,
                        &app.audio,
                        app.active_lyric.as_deref(),
                    );
                    if let Some(ref mut sw) = app.settings {
                        sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    }
                }
                handled = true;
            }
            WM_CLOSE => {
                PostQuitMessage(0);
                handled = true;
            }
            _ => {}
        }
    });

    // ========== 延迟动作 #1：在 APP 借用之外创建托盘弹出菜单 ==========
    //
    // 为什么不能在上面的 match 里直接创建？因为 `TrayMenuWindow::create` 内部会：
    //   - CreateWindowExW → 同步派发 WM_CREATE/WM_ACTIVATE/WM_SETFOCUS 给
    //     `tray_menu_wndproc`；
    //   - ShowWindow/SetForegroundWindow → 可能再派发 WM_ACTIVATE/WM_KILLFOCUS
    //     给**主窗口**，也就是重新进入本函数；
    //   - 还可能在必要时调用 SendMessageW 主动同步某些状态。
    // 这些调用都是同步的（SendMessage 语义），会在 `cell.borrow_mut()` 尚未释放时
    // 重入 WndProc；重入方再 `try_borrow_mut()` 拿到 Err 虽然不会 panic，但会
    // 直接 return，导致 `menu.hwnd != hwnd` 等判断全部落空、菜单状态错乱；
    // 若某处误用了 `borrow_mut()`，则当场 panic —— 而 release 构建是
    // `panic = "abort"`，panic 不会被捕获，整个进程瞬间消失，用户看到的就是
    // 「右键一点就闪退」。所以这里改成两段式：
    //   第一段（借用内）只把锚点记进 `pending_menu`；
    //   第二段（借用外，即此处）重新短暂借用一次，仅做窗口创建，
    //   且创建过程中即使重入，外层也没有持有借用，不会冲突。
    //
    // Open custom GPU-drawn themed tray popup menu OUTSIDE the first APP borrow
    if let Some(anchor) = pending_menu {
        APP.with(|cell| {
            if let Ok(mut opt) = cell.try_borrow_mut() {
                if let Some(app) = opt.as_mut() {
                    // 先清空旧菜单，保证同一时刻最多一个弹出菜单存在。
                    app.tray_menu = None;
                    match TrayMenuWindow::create(
                        &app.gpu,
                        &app.comp_host,
                        app.island.hwnd,
                        &app.cfg,
                        app.island.expanded,
                        anchor,
                        tray_menu_wndproc,
                    ) {
                        Ok(menu) => {
                            app.tray_menu = Some(menu);
                        }
                        Err(err) => {
                            logger::error("TRAY", &format!("Failed to open custom tray menu: {:?}", err));
                        }
                    }
                }
            }
        });
    }

    if handled {
        LRESULT(0)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// 托盘弹出菜单的窗口过程。
///
/// 职责很窄：只处理自己窗口的悬停高亮、点击选择、失焦/ESC 关闭。
/// 通过 `menu.hwnd != hwnd` 提前返回，是因为 `AppState` 里同时可能有主窗口和
/// 设置窗口，同一份状态会被三个 WndProc 共享，必须靠 HWND 区分归属。
///
/// 与 `island_wndproc` 一样采用「借用内只记录、借用外再销毁」的两段式：
/// `should_close` 只置标志，真正把 `tray_menu` 置 None（会 Drop 掉窗口、触发
/// WM_DESTROY 等同步消息）留到借用释放之后，避免 RefCell 重入。
unsafe extern "system" fn tray_menu_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let mut handled = false;
    let mut should_close = false;

    APP.with(|cell| {
        let Ok(mut opt) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = opt.as_mut() else {
            return;
        };
        let Some(ref mut menu) = app.tray_menu else {
            return;
        };
        if menu.hwnd != hwnd {
            return;
        }

        match msg {
            WM_MOUSEMOVE => {
                menu.on_mouse_move(loword_i32(lparam), hiword_i32(lparam));
                menu.apply_cursor();
                handled = true;
            }
            WM_SETCURSOR => {
                menu.apply_cursor();
                handled = true;
            }
            WM_LBUTTONUP => {
                let _ = menu.on_lbutton_up(loword_i32(lparam), hiword_i32(lparam));
                should_close = true;
                handled = true;
            }
            WM_ACTIVATE => {
                if (wparam.0 & 0xFFFF) == 0 {
                    should_close = true;
                }
                handled = true;
            }
            WM_KILLFOCUS => {
                should_close = true;
                handled = true;
            }
            WM_KEYDOWN => {
                // 0x1B = VK_ESCAPE，ESC 关闭菜单。
                if wparam.0 == 0x1B {
                    should_close = true;
                    handled = true;
                }
            }
            WM_CLOSE => {
                should_close = true;
                handled = true;
            }
            _ => {}
        }
    });

    // 延迟动作：菜单销毁放在借用之外。Drop 会走 DestroyWindow，进而同步派发
    // WM_DESTROY/WM_NCDESTROY，若此时仍持有 RefCell 借用就会重入 panic。
    if should_close {
        APP.with(|cell| {
            if let Ok(mut opt) = cell.try_borrow_mut() {
                if let Some(app) = opt.as_mut() {
                    // 再次比对 hwnd：防止在两次借用之间菜单已被别处替换。
                    if app.tray_menu.as_ref().is_some_and(|m| m.hwnd == hwnd) {
                        app.tray_menu = None;
                        app.schedule_memory_trim(3);
                    }
                }
            }
        });
        return LRESULT(0);
    }

    if handled {
        LRESULT(0)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

/// 设置窗口的窗口过程。
///
/// 处理内容：控件命中测试与重绘、滚轮滚动、DPI 变化重建表面、标题栏拖动、
/// 以及「检查更新」这类需要把动作交给外部模块完成的请求。
///
/// 设计要点：所有「副作用」都先写入局部标志（`should_close` / `start_drag` /
/// `update_theme`），等 `APP` 借用释放后再统一执行，原因见函数尾部注释。
/// 借用内只做纯计算与渲染，绝不调用可能重入窗口过程的 API。
unsafe extern "system" fn settings_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let mut handled = false;
    let mut should_close = false;
    // 延迟动作标志：借用内只置位，借用结束后才真正执行（见函数尾部）。
    let mut start_drag = false;
    let mut update_theme = None;

    APP.with(|cell| {
        let Ok(mut opt) = cell.try_borrow_mut() else {
            return;
        };
        let Some(app) = opt.as_mut() else {
            return;
        };
        let Some(ref mut sw) = app.settings else {
            return;
        };
        if sw.hwnd != hwnd {
            return;
        }

        match msg {
            WM_MOUSEMOVE => {
                // 悬停态需要即时反馈（高亮、光标形状），因此这里直接重绘，
                // 不等定时器；`needs_redraw` 由控件自己判断是否真的变了，避免无谓渲染。
                let (act, needs_redraw) =
                    sw.on_mouse_move(loword_i32(lparam), hiword_i32(lparam), &mut app.cfg);
                sw.apply_cursor();
                if needs_redraw {
                    let snap = app.smtc.snapshot();
                    sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    if matches!(act, SettingsAction::ConfigChanged) {
                        app.lyrics.sync_media(&snap, &app.cfg);
                        app.active_lyric = app.lyrics.current_track();
                        app.island.mark_dirty();
                        render_island(
                            &mut app.island,
                            &app.gpu,
                            &app.cfg,
                            &snap,
                            &app.audio,
                            app.active_lyric.as_deref(),
                        );
                    }
                    app.schedule_memory_trim(4);
                }
                handled = true;
            }
            WM_SETCURSOR => {
                sw.apply_cursor();
                handled = true;
            }
            WM_LBUTTONDOWN => {
                let act = sw.on_lbutton_down(
                    loword_i32(lparam), hiword_i32(lparam), &mut app.cfg, app.island.hwnd,
                );
                match act {
                    SettingsAction::StartDragTitleBar => {
                        start_drag = true;
                    }
                    SettingsAction::CloseRequested => {
                        should_close = true;
                    }
                    SettingsAction::CheckUpdates => {
                        update_theme = Some(app.cfg.theme_mode);
                    }
                    SettingsAction::ConfigChanged => {
                        app.toast.set_enabled(app.cfg.toast_enabled);
                        app.smtc.set_selection(
                            app.cfg.smtc_auto_select,
                            app.cfg.smtc_manual_source_id.clone(),
                        );
                        let snap = app.smtc.snapshot();
                        app.lyrics.sync_media(&snap, &app.cfg);
                        app.active_lyric = app.lyrics.current_track();
                        app.island.mark_dirty();
                        render_island(
                            &mut app.island,
                            &app.gpu,
                            &app.cfg,
                            &snap,
                            &app.audio,
                            app.active_lyric.as_deref(),
                        );
                        sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    }
                    SettingsAction::None => {
                        let snap = app.smtc.snapshot();
                        sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    }
                }
                if !should_close {
                    app.schedule_memory_trim(4);
                }
                handled = true;
            }
            WM_MOUSEWHEEL => {
                // 滚轮增量在高字，按 i16 解释以保留向上滚动的负值。
                let delta = ((wparam.0 >> 16) & 0xFFFF) as i16;
                if sw.on_mouse_wheel(delta) {
                    let snap = app.smtc.snapshot();
                    sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    app.schedule_memory_trim(4);
                }
                handled = true;
            }
            WM_LBUTTONUP => {
                if sw.on_lbutton_up(&app.cfg) {
                    let snap = app.smtc.snapshot();
                    sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                    app.schedule_memory_trim(4);
                }
                handled = true;
            }
            WM_TIMER => {
                // 遥测（CPU/GPU/内存曲线）刷新节流：只有数据真的过期才重绘，
                // 避免 60Hz 定时器把设置窗口也按 60 帧刷。
                if wparam.0 == SETTINGS_TELEMETRY_TIMER_ID {
                    if sw.should_render_telemetry(app.island.current_fps) {
                        let snap = app.smtc.snapshot();
                        sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                        app.schedule_memory_trim(4);
                    }
                    handled = true;
                }
            }
            WM_DPICHANGED => {
                // lparam 是系统建议的新窗口矩形（已按新 DPI 换算好），
                // 用它 resize 可避免跨越不同 DPI 显示器时窗口大小跳变。
                let suggested = (lparam.0 as *const RECT).as_ref().copied();
                sw.resize_for_dpi(&app.gpu, (wparam.0 & 0xFFFF) as u32, suggested);
                let snap = app.smtc.snapshot();
                sw.render(&app.gpu, &app.cfg, &snap, app.island.current_fps);
                app.schedule_memory_trim(4);
                handled = true;
            }
            WM_CLOSE => {
                should_close = true;
                handled = true;
            }
            _ => {}
        }
    });

    // ========== 延迟动作 #2：借用之外启动「检查更新」 ==========
    // `update::check` 会创建模态对话框并自建消息泵（内部 DispatchMessage），
    // 期间用户仍能操作主窗口，等于在借用未释放时重入 WndProc。放到这里执行，
    // 保证外层已无 RefCell 借用。
    if let Some(theme) = update_theme {
        update::check(true, hwnd, theme);
    }

    // ========== 延迟动作 #3：借用之外进入系统模态拖动 ==========
    //
    // 这是本文件最容易踩坑的一处。`SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION)`
    // 会进入 Windows 内置的「非客户区拖动」模态循环：鼠标按下期间它**不会返回**，
    // 内部持续泵消息，直到用户松开鼠标。也就是说：
    //   - 如果这行写在 `APP.with(...)` 里面，拖动期间 `cell.borrow_mut()` 一直
    //     被持有，任何消息（鼠标移动、重绘、后台 SMTC 通知）进入 WndProc 后
    //     `try_borrow_mut()` 全部失败 → 界面冻结、拖动卡顿、松手后才补帧；
    //   - 更糟的是若某条路径用了 `borrow_mut()`，立刻 panic；
    //     release 构建 `panic = "abort"` 会直接杀掉进程，用户看到「拖一下就闪退」。
    // 因此这里只在借用内把 `start_drag` 置 true，等 `APP.with` 完全退出后
    // 才执行 ReleaseCapture + SendMessageW，拖动期间状态可被任意其他消息正常访问。
    //
    // ReleaseCapture 是必需的：鼠标捕获还挂在设置窗口上时，WM_NCLBUTTONDOWN
    // 会被系统忽略（系统认为已经在拖了），窗口就拖不动。
    //
    // Run modal window drag OUTSIDE APP RefCell borrow so Wacisland never freezes/drops messages!
    if start_drag {
        let _ = ReleaseCapture();
        SendMessageW(
            hwnd,
            WM_NCLBUTTONDOWN,
            WPARAM(HTCAPTION as usize),
            LPARAM(0),
        );
        // 拖动循环返回时鼠标已松开，本次消息的后续处理（DefWindowProc）不再需要。
        return LRESULT(0);
    }

    // 关闭窗口同样放在借用之外：`close_settings` 里会 trim GPU 内存、
    // Drop 掉设置窗口的表面，可能触发同步的销毁消息。
    if should_close {
        APP.with(|cell| {
            if let Ok(mut opt) = cell.try_borrow_mut() {
                if let Some(app) = opt.as_mut() {
                    close_settings(app);
                }
            }
        });
        return LRESULT(0);
    }

    if handled {
        LRESULT(0)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}
