//! 灵动岛（Dynamic Island）窗口的状态机与调度核心。
//!
//! 负责：窗口/HWND 与 SwapChain 生命周期、DPI 缩放与画布尺寸、弹簧动画状态、
//! 光标轮询与命中判定、会话切换分页动画（`SessionPager`）、歌词轨道与转场，
//! 以及每帧汇总 SMTC 快照 / 歌词 / 频谱 / 小鱼帧后交给渲染器。
//!
//! 注意：本模块大量使用 `unsafe` Win32 调用；所有屏幕坐标与 DIP 坐标的换算
//! 都按 `dpi / 96.0` 缩放，改动布局时务必保持该约定。

mod region;
pub mod renderer;
mod side;

use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::{w, Result};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::{ID2D1Bitmap1, ID2D1DeviceContext5, ID2D1Geometry};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Dxgi::{
    IDXGISwapChain1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT,
};
use windows::Win32::Graphics::Gdi::{
    DeleteObject, GetMonitorInfoW, MonitorFromPoint, SetWindowRgn, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, ReleaseCapture, SetCapture, VK_LBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DestroyWindow, GetCursorPos, GetWindowRect, LoadCursorW, RegisterClassExW, SetCursor,
    SetTimer, SetWindowPos, ShowWindow, SystemParametersInfoW, HCURSOR, HWND_TOPMOST, IDC_ARROW,
    IDC_HAND, SPI_GETCLIENTAREAANIMATION, SWP_NOACTIVATE, SWP_NOCOPYBITS, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, SW_HIDE, SW_SHOWNOACTIVATE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
    WNDCLASSEXW, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_POPUP,
};

use crate::audio::SPECTRUM_BANDS;
use crate::config::{
    AppConfig, CollapseTrigger, ExpandTrigger, GlassMaterial, IdleContent, IslandPosition,
    LyricTransition,
};
use crate::gfx::backdrop::{CompositionHost, IslandCompositionSurface};
use crate::gfx::liquid_glass::{BackdropUpdate, LiquidGlassEngine, LiquidGlassStyle};
use crate::gfx::GpuContext;
use crate::island::renderer::{
    current_xiaoyu_subline, side_content_reserve, side_media_width, wave_transition_duration_secs,
    HitTarget, IslandRenderer, LyricContent, LyricRenderState, Rect, CANVAS_H_DIP,
    LYRIC_COUNTDOWN_CONTENT_W, LYRIC_GAP_LEFT,
    LYRIC_GAP_RIGHT_PLAIN, LYRIC_GAP_RIGHT_VIZ, MAX_LYRIC_CANVAS_W_DIP, MIN_CANVAS_W_DIP,
};
use crate::logger;
use crate::lyrics::{track_key_matches, LyricDisplayCue, LyricTimeline, LyricTrack};
use crate::physics::{clamp01, Spring};
use crate::xiaoyu::{
    XiaoyuController, XIAOYU_COMPACT_H, XIAOYU_COMPACT_REST_W, XIAOYU_EXPANDED_H,
};
use crate::smtc::{MediaCommand, MediaSnapshot};
use crate::toast::ToastNotification;
use region::PillRegion;
use side::{
    Side, SideShape, MINI_BLANK_EXPANDED_W, MINI_RADIUS, MINI_SIZE, SEAM_FILLET, SIDE_CANVAS_H,
    SIDE_CANVAS_W,
};

/// 低频光标轮询定时器 ID（20ms），负责 hover / leave / 外部点击判定。
pub const TIMER_CURSOR_POLL_ID: usize = 2;
/// 动画帧定时器 ID；按性能模式与动画活跃度动态调整间隔（0 表示停止）。
pub const TIMER_PERF_FRAME_ID: usize = 3;
/// 有媒体时的紧凑胶囊高度（DIP），半径取一半形成全圆角。
pub(crate) const COMPACT_PILL_H: f32 = 28.0;
/// 歌词换行的最短过渡时长（秒），避免极短句切换时动画一闪而过。
const LYRIC_TRANSITION_MIN_SECS: f32 = 0.44;
/// 画布缩小前的冷却时间（秒）；防止长歌词进出导致 SwapChain 频繁 ResizeBuffers。
const CANVAS_SHRINK_COOLDOWN_SECS: u64 = 15;

/// 歌词槽位的持有型副本：用于把渲染器借用的 `LyricContent` 变成可克隆状态。
#[derive(Debug, Clone, PartialEq, Eq)]
enum LyricSlotOwned {
    Empty,
    Text(String),
    Countdown,
}

/// 歌词槽位与渲染内容的转换、比较与度量工具方法。
impl LyricSlotOwned {
    /// 判断当前槽位是否与新的歌词提示内容等价，等价则无需触发转场动画。
    fn matches_cue(&self, cue: &LyricDisplayCue<'_>) -> bool {
        match (self, cue) {
            (Self::Text(current), LyricDisplayCue::Line(next)) => current == next,
            (Self::Empty, LyricDisplayCue::None)
            | (Self::Countdown, LyricDisplayCue::Countdown { .. }) => true,
            _ => false,
        }
    }

    /// 转换为渲染器使用的零拷贝借用视图。
    fn as_content(&self) -> LyricContent<'_> {
        match self {
            Self::Empty => LyricContent::Empty,
            Self::Text(s) => LyricContent::Text(s.as_str()),
            Self::Countdown => LyricContent::Countdown,
        }
    }

    /// 是否为空槽位（无歌词且非倒计时）。
    fn is_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }

    /// 字符数，用于估算波浪转场宽度；倒计时固定按 3 个字符计算。
    fn char_count(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Text(s) => s.chars().count(),
            Self::Countdown => 3,
        }
    }
}

/// 窗口向宿主（main / wndproc）冒泡的交互结果事件。
#[derive(Debug, Clone, Copy)]
pub enum IslandEvent {
    None,
    OpenSettings,
    ShowContextMenu(i32, i32),
    MediaCmd(MediaCommand),
    CycleSession(i32),
}

/// 会话（SMTC 源）切换的分页动画阶段，由 `SessionPager::update` 按时间推进。
///
/// 迁移路径：`Idle -> WindUp -> Exit -> WaitSwap -> Enter -> Idle`；
/// 任意阶段都可被 `cancel()` 直接打回 `Idle`（例如收起、弹 Toast、无会话）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PagePhase {
    /// 静止态，不参与动画。
    Idle,
    /// 反向蓄力：旧会话朝切换反方向轻推约 48ms，制造"先蓄力再甩出"的手感。
    WindUp,
    /// 甩出：旧会话加速滑出并淡出，结束时透明度为 0。
    Exit,
    /// 隐身等待：透明度保持 0，等 SMTC 真正换源（或超时）后再换内容，避免提前闪新数据。
    WaitSwap,
    /// 进入：新会话从反方向弹入并淡入，弹簧与淡入都收敛后回到 `Idle`。
    Enter,
}

/// 会话分页动画控制器：用纯时间 + 弹簧驱动上述阶段迁移。
struct SessionPager {
    /// 当前阶段。
    phase: PagePhase,
    /// 切换方向：+1 表示下一首（向右），-1 表示上一首（向左）。
    dir: i32,
    /// 当前阶段已累计的时间（秒）。
    elapsed: f32,
    /// 被冻结的旧会话快照，保证换源期间画面不提前刷新。
    outgoing: Option<Arc<MediaSnapshot>>,
    /// 进入阶段使用的弹簧（位移，单位 DIP 像素）。
    slide_spring: Spring,
    /// 当前整体不透明度（0..=1）。
    opacity: f32,
    /// 模糊脉冲强度（0..=1），性能模式或关闭动画时恒为 0。
    blur_pulse: f32,
}

/// 分页动画各阶段时长与位移常量，以及状态推进逻辑。
impl SessionPager {
    // 各阶段的时间预算与位移幅度，均为经验值：WindUp 极短制造"顿挫"，
    // Exit 位移明显大于 WindUp 才会形成甩出感。
    const WINDUP_SECS: f32 = 0.048;
    const WINDUP_PX: f32 = 3.2;
    const EXIT_SECS: f32 = 0.100;
    const EXIT_PX: f32 = 42.0;
    const MAX_WAIT_SWAP_SECS: f32 = 0.085;
    const ENTER_FADE_SECS: f32 = 0.085;

    /// 创建分页器：位移弹簧阻尼按 bounce 的 0.7 倍衰减，避免进入时过冲。
    fn new(stiffness: f32, bounce: f32) -> Self {
        Self {
            phase: PagePhase::Idle,
            dir: 0,
            elapsed: 0.0,
            outgoing: None,
            slide_spring: Spring::new(0.0, stiffness, bounce * 0.7),
            opacity: 1.0,
            blur_pulse: 0.0,
        }
    }

    /// 配置变更时更新弹簧刚度/回弹，保持与全局动画参数一致。
    fn set_tuning(&mut self, stiffness: f32, bounce: f32) {
        self.slide_spring.set_tuning(stiffness, bounce * 0.7);
    }

    /// 是否处于动画过程中（非 Idle 即视为活跃，用于驱动持续渲染）。
    fn is_active(&self) -> bool {
        self.phase != PagePhase::Idle
    }

    /// 发起一次切换：冻结当前会话作为 outgoing，并进入 WindUp 阶段。
    fn start(&mut self, dir: i32, current: &MediaSnapshot) {
        let norm_dir = if dir >= 0 { 1 } else { -1 };
        // Freeze the currently displayed session so SMTC updates never flash prematurely.
        if self.outgoing.is_none() {
            self.outgoing = Some(Arc::new(current.clone()));
        }
        self.phase = PagePhase::WindUp;
        self.dir = norm_dir;
        self.elapsed = 0.0;
        self.slide_spring.value = 0.0;
        self.slide_spring.velocity = 0.0;
        self.slide_spring.set_target(0.0);
        self.opacity = 1.0;
        self.blur_pulse = 0.0;
    }

    /// 立即中止并复位到 Idle，丢弃冻结快照。
    fn cancel(&mut self) {
        self.phase = PagePhase::Idle;
        self.dir = 0;
        self.elapsed = 0.0;
        self.outgoing = None;
        self.slide_spring.value = 0.0;
        self.slide_spring.velocity = 0.0;
        self.slide_spring.set_target(0.0);
        self.opacity = 1.0;
        self.blur_pulse = 0.0;
    }

    /// 按 `dt` 推进状态机，返回 true 表示动画尚未结束（需要继续渲染）。
    ///
    /// - `dt`：距上一帧的秒数；
    /// - `live`：当前实时 SMTC 快照，用于判断是否已完成换源；
    /// - `allow_blur`：是否允许模糊脉冲（性能模式/关闭动画时为 false）。
    fn update(&mut self, dt: f32, live: &MediaSnapshot, allow_blur: bool) -> bool {
        if self.phase == PagePhase::Idle {
            return false;
        }
        // 位移方向符号化：后续所有位移都乘以它，正值表示"下一首"方向。
        let sign = self.dir as f32;
        match self.phase {
            // 兜底分支：Idle 不应进入此处，直接报告未活跃。
            PagePhase::Idle => return false,
            // 蓄力：用正弦缓出把旧内容推出 WINDUP_PX，时间到后转入 Exit。
            PagePhase::WindUp => {
                self.elapsed += dt;
                if self.elapsed < Self::WINDUP_SECS {
                    let u = (self.elapsed / Self::WINDUP_SECS).clamp(0.0, 1.0);
                    // Light reverse wind-up: Next (+1) pulls right (+3.2px), Prev (-1) pulls left (-3.2px)
                    self.slide_spring.value = sign * Self::WINDUP_PX * (u * std::f32::consts::FRAC_PI_2).sin();
                    self.opacity = 1.0;
                    self.blur_pulse = 0.0;
                } else {
                    self.phase = PagePhase::Exit;
                    self.elapsed = 0.0;
                    self.slide_spring.value = sign * Self::WINDUP_PX;
                }
            }
            // 甩出：ease-in 加速滑向 EXIT_PX 并淡出，透明度归零后进入 WaitSwap。
            PagePhase::Exit => {
                self.elapsed += dt;
                let u = (self.elapsed / Self::EXIT_SECS).clamp(0.0, 1.0);
                let ease_in = u * u;
                // Slide smoothly from +3.2*sign out to -42.0*sign while fading to 0.0
                self.slide_spring.value =
                    sign * (Self::WINDUP_PX + (-Self::EXIT_PX - Self::WINDUP_PX) * ease_in);
                self.opacity = (1.0 - u).clamp(0.0, 1.0);
                self.blur_pulse = if allow_blur { u } else { 0.0 };
                if self.elapsed >= Self::EXIT_SECS {
                    self.opacity = 0.0;
                    self.phase = PagePhase::WaitSwap;
                    self.elapsed = 0.0;
                }
            }
            // 隐身等待：保持全透明，直到 SMTC 真正换源或超时，才从反方向弹入。
            PagePhase::WaitSwap => {
                self.opacity = 0.0;
                self.blur_pulse = if allow_blur { 1.0 } else { 0.0 };
                // 换源判定只看 app_id：同一应用内切歌不需要等待。
                let swapped = self
                    .outgoing
                    .as_ref()
                    .is_none_or(|old| !live.app_id.eq_ignore_ascii_case(&old.app_id));
                self.elapsed += dt;
                if swapped || self.elapsed >= Self::MAX_WAIT_SWAP_SECS {
                    // Invisible handoff: drop frozen outgoing snapshot and spring-enter live session
                    self.outgoing = None;
                    self.phase = PagePhase::Enter;
                    self.elapsed = 0.0;
                    self.slide_spring.value = sign * Self::EXIT_PX;
                    self.slide_spring.velocity = -sign * 150.0;
                    self.slide_spring.set_target(0.0);
                }
            }
            // 进入：弹簧从 EXIT_PX 弹回 0，同时淡入并衰减模糊脉冲。
            PagePhase::Enter => {
                self.elapsed += dt;
                let spring_active = self.slide_spring.update(dt, 0.08);
                let fade_u = (self.elapsed / Self::ENTER_FADE_SECS).clamp(0.0, 1.0);
                self.opacity = fade_u * (2.0 - fade_u); // smooth ease-out fade in
                self.blur_pulse = if allow_blur {
                    (self.blur_pulse - dt * 4.5).max(0.0)
                } else {
                    0.0
                };
                if !spring_active && fade_u >= 1.0 && self.blur_pulse <= 0.001 {
                    self.cancel();
                    return false;
                }
            }
        }
        true
    }

    /// 需要渲染的旧会话快照：仅在冻结阶段（WindUp/Exit/WaitSwap）返回。
    fn outgoing_clone(&self) -> Option<Arc<MediaSnapshot>> {
        match self.phase {
            PagePhase::WindUp | PagePhase::Exit | PagePhase::WaitSwap => self.outgoing.clone(),
            PagePhase::Idle | PagePhase::Enter => None,
        }
    }

    /// 测试专用：返回当前该显示哪一份会话（冻结阶段取 outgoing，否则取实时）。
    #[cfg(test)]
    fn displayed_media<'a>(&'a self, live: &'a MediaSnapshot) -> &'a MediaSnapshot {
        match self.phase {
            PagePhase::WindUp | PagePhase::Exit | PagePhase::WaitSwap => {
                self.outgoing.as_deref().unwrap_or(live)
            }
            PagePhase::Idle | PagePhase::Enter => live,
        }
    }
}

/// 灵动岛主窗口：持有 Win32 窗口、D3D/D2D 渲染资源与全部运行时状态。
///
/// 字段按用途分组：窗口与 GPU 资源、弹簧动画、交互状态、帧计时/性能统计、
/// 歌词时间轴、小鱼助手。生命周期由 `Drop` 负责销毁 HWND。
pub struct IslandWindow {
    pub hwnd: HWND,
    // ---- 窗口与 GPU 资源（DPI、画布、SwapChain、D2D 目标、合成层） ----
    system_dpi: f32,
    dpi: f32,
    canvas_w_dip: f32,
    canvas_h_dip: f32,
    monitor_w_px: i32,
    max_bitmap_px: u32,
    cursor_arrow: HCURSOR,
    cursor_hand: HCURSOR,
    swap_chain: IDXGISwapChain1,
    dc: ID2D1DeviceContext5,
    target_bitmap: ID2D1Bitmap1,
    composition: IslandCompositionSurface,
    renderer: IslandRenderer,
    liquid_glass: LiquidGlassEngine,
    capture_excluded: bool,

    // ---- 弹簧动画与转场（尺寸/圆角/形态、分页、封面与模糊脉冲） ----
    // Spring physics state
    width_spring: Spring,
    width_approaching_from_above: bool,
    height_spring: Spring,
    radius_spring: Spring,
    morph_spring: Spring,
    pager: SessionPager,
    cover_transition: f32,
    track_blur_pulse: f32,
    last_track_revision: Option<u64>,
    motion_enabled: bool,

    // ---- 交互状态：可见性、全屏遮挡、hover/pressed 命中、展开回落与拖拽进度条 ----
    // Interaction state
    pub expanded: bool,
    pub is_visible: bool,
    fullscreen_blocked: bool,
    fullscreen_last_checked: Option<Instant>,
    hover_target: HitTarget,
    pressed_target: HitTarget,
    pointer_inside_pill: bool,
    hover_enter_at: Option<Instant>,
    hover_leave_at: Option<Instant>,
    /// Screen-space bounding rect of the compact pill at the instant of expansion.
    /// When compact width > expanded width (e.g. long synced lyrics), keeps `Leave`-collapse
    /// from firing while the cursor remains on the compact wing that triggered expansion.
    expand_hover_bridge: Option<RECT>,
    /// Screen-space cursor position recorded when collapsing, preventing a wider compact pill
    /// growing back over a stationary cursor from re-triggering hover-expand.
    collapse_cursor_anchor: Option<(i32, i32)>,
    last_cursor_screen: Option<(i32, i32)>,
    outside_mouse_down: bool,
    last_idle_minute: u16,
    dragging_seek: bool,
    seek_preview: Option<f32>,
    last_region: Option<PillRegion>,
    region_buffer: Vec<RECT>,
    side_outline: Option<(SideShape, ID2D1Geometry)>,

    // Frame timing & live FPS telemetry
    last_frame_at: Instant,
    trim_after: Option<Instant>,
    frame_timer_ms: u32,
    dirty: bool,
    created_at: Instant,
    fps_window_start: Instant,
    fps_frames: u32,
    fps_logged: bool,
    pub current_fps: f32,
    pub needs_gpu_recovery: bool,
    last_position: IslandPosition,
    active_toast: Option<ToastNotification>,
    toast_expires_at: Option<Instant>,

    // Real-time synced lyrics timeline & nonlinear spring transition state
    lyric_timeline: LyricTimeline,
    lyric_track_rev: u64,
    lyric_track_key: String,
    lyric_current: LyricSlotOwned,
    lyric_outgoing: LyricSlotOwned,
    side_lyric_scroll_since: Option<Instant>,
    lyric_slide_spring: Spring,
    lyric_elapsed: f32,
    lyric_transition_min_secs: f32,
    lyric_transitioning: bool,
    lyric_countdown_remaining: f32,
    canvas_shrink_eligible_at: Option<Instant>,
    xiaoyu: XiaoyuController,
}

/// 岛窗口的全部行为：创建/缩放、可见性与置顶、输入处理、每帧渲染调度。
impl IslandWindow {
    /// 创建窗口、交换链、D2D 目标与合成层，并初始化全部运行时状态。
    ///
    /// - `gpu`：共享 GPU 上下文；`comp_host`：DWM 合成宿主；
    /// - `cfg`：启动配置（决定画布尺寸、DPI、材质、动效等）；
    /// - `wndproc`：窗口过程回调（由 main 提供）。
    ///
    /// 注意：这里会注册窗口类并直接 `SetWindowPos` 定位到主屏对应边缘。
    pub fn create(
        gpu: &GpuContext,
        comp_host: &CompositionHost,
        cfg: &AppConfig,
        wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    ) -> Result<Self> {
        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let class_name = w!("Wacisland_MainPill_Class");
            let cursor_arrow = LoadCursorW(None, IDC_ARROW)?;
            let cursor_hand = LoadCursorW(None, IDC_HAND)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                hCursor: cursor_arrow,
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            // 取主屏边界，并按停靠位置决定画布尺寸（顶部/底部用宽画布，左右用侧边画布）。
            let monitor = primary_monitor_bounds();
            let (canvas_w_dip, canvas_h_dip) = canvas_dimensions(cfg.island_position);
            // 分层窗口样式：不重定向位图（配合交换链直出）+ 置顶 + 工具窗口（不进任务栏）+ 不激活。
            let ex_style =
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;

            let (hwnd, window_band) = crate::desktop::create_island_window_with_band(
                ex_style,
                class_name,
                w!("Wacisland"),
                WS_POPUP,
                monitor.screen.left,
                monitor.screen.top,
                canvas_w_dip as i32,
                canvas_h_dip as i32,
                hinst.into(),
            )?;

            // 先记录系统 DPI，再按配置（自动跟随或手动百分比）算出实际生效的 DPI。
            let system_dpi = (GetDpiForWindow(hwnd) as f32).max(96.0);
            let dpi = effective_dpi(system_dpi, cfg);
            let scale = dpi / 96.0;
            let w_px = (canvas_w_dip * scale).round() as i32;
            let h_px = (canvas_h_dip * scale).round() as i32;
            let (win_x, win_y) = monitor.anchor(cfg.island_position, w_px, h_px);

            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                w_px,
                h_px,
                SWP_NOACTIVATE | SWP_NOCOPYBITS | SWP_NOOWNERZORDER,
            )?;

            let (init_w, init_h, init_r) = idle_pill_dimensions(cfg);
            let swap_chain = gpu.create_composition_swap_chain(w_px as u32, h_px as u32)?;
            let dc = gpu.create_device_context(dpi)?;
            let max_bitmap_px = dc.GetMaximumBitmapSize();
            let target_bitmap = gpu.bind_swap_chain_target(&dc, &swap_chain, dpi)?;
            let composition = IslandCompositionSurface::new(
                comp_host,
                hwnd,
                &swap_chain,
                w_px as f32,
                h_px as f32,
            )?;
            let renderer = IslandRenderer::new(gpu, &dc, dpi)?;
            let initial = place_pill(
                cfg,
                (w_px as f32 / scale, h_px as f32 / scale),
                init_w,
                init_h,
            );
            let side = Side::from_position(cfg.island_position);
            let edge_padding = if side.is_some() { 0.0 } else { region_padding(&composition, cfg.material) };
            let region = pixel_region(
                initial,
                init_r,
                scale,
                edge_padding,
                side,
            );
            let mut region_buffer = Vec::new();
            let last_region = apply_window_region(
                hwnd,
                region,
                &mut region_buffer,
                composition.uses_hwnd_acrylic(),
            )
            .then_some(region);

            // 液态玻璃需要截取桌面背景，因此必须把自身从截屏中排除，否则会采到自画内容。
            let want_capture_exclude =
                cfg.hide_from_capture || cfg.material == GlassMaterial::LiquidGlass;
            let mut capture_excluded = false;
            if want_capture_exclude {
                match crate::desktop::exclude_from_capture(hwnd, true) {
                    Ok(()) => capture_excluded = true,
                    Err(err) => {
                        logger::warn("CAPTURE", &format!("Could not apply capture exclusion: {err}"));
                    }
                }
            }

            // Ultra-light cursor hit-test timer (20ms -> ~0% CPU, hover/leave/outside-click handling)
            SetTimer(hwnd, TIMER_CURSOR_POLL_ID, 20, None);

            logger::info(
                "ISLAND",
                &format!(
                    "Main island window created: {}x{}px @ {:.0} DPI (sys={:.0}, auto_scale={}, mon_w={}px, band={} [{}])",
                    w_px,
                    h_px,
                    dpi,
                    system_dpi,
                    cfg.auto_scale,
                    monitor.width(),
                    window_band,
                    crate::desktop::window_band_name(window_band)
                ),
            );

            let k = cfg.spring_stiffness;
            let bounce = cfg.spring_bounce as f32 / 100.0;
            let now = Instant::now();
            let seed = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x5EED_CAFE_u64);
            let mut xiaoyu = XiaoyuController::new(seed);
            if cfg.shows_xiaoyu() {
                xiaoyu.start_enter(XIAOYU_COMPACT_REST_W);
            }

            Ok(Self {
                hwnd,
                system_dpi,
                dpi,
                canvas_w_dip,
                canvas_h_dip,
                monitor_w_px: monitor.width(),
                max_bitmap_px,
                cursor_arrow,
                cursor_hand,
                swap_chain,
                dc,
                target_bitmap,
                composition,
                renderer,
                liquid_glass: LiquidGlassEngine::new(),
                capture_excluded,
                width_spring: Spring::new(init_w, k, bounce),
                width_approaching_from_above: false,
                height_spring: Spring::new(init_h, k, bounce),
                radius_spring: Spring::new(init_r, k, bounce),
                morph_spring: Spring::new(0.0, k * 1.05, 0.0),
                pager: SessionPager::new(k, bounce),
                cover_transition: 0.0,
                track_blur_pulse: 0.0,
                last_track_revision: None,
                motion_enabled: system_animation_enabled(),
                expanded: false,
                is_visible: false,
                fullscreen_blocked: false,
                fullscreen_last_checked: None,
                hover_target: HitTarget::None,
                pressed_target: HitTarget::None,
                pointer_inside_pill: false,
                hover_enter_at: None,
                hover_leave_at: None,
                expand_hover_bridge: None,
                collapse_cursor_anchor: None,
                last_cursor_screen: None,
                outside_mouse_down: false,
                last_idle_minute: current_minute_stamp(),
                dragging_seek: false,
                seek_preview: None,
                last_region,
                region_buffer,
                side_outline: None,
                last_frame_at: now,
                trim_after: None,
                frame_timer_ms: 0,
                dirty: true,
                created_at: now,
                fps_window_start: now,
                fps_frames: 0,
                fps_logged: false,
                current_fps: 0.0,
                needs_gpu_recovery: false,
                last_position: cfg.island_position,
                active_toast: None,
                toast_expires_at: None,
                lyric_timeline: LyricTimeline::new(),
                lyric_track_rev: 0,
                lyric_track_key: String::new(),
                lyric_current: LyricSlotOwned::Empty,
                lyric_outgoing: LyricSlotOwned::Empty,
                side_lyric_scroll_since: None,
                lyric_slide_spring: Spring::new(1.0, 210.0, 0.0),
                lyric_elapsed: 1.0,
                lyric_transition_min_secs: LYRIC_TRANSITION_MIN_SECS,
                lyric_transitioning: false,
                lyric_countdown_remaining: 0.0,
                canvas_shrink_eligible_at: None,
                xiaoyu,
            })
        }
    }

    /// 重新读取系统的"允许动画"设置；关闭系统动画时后续转场退化为瞬切。
    pub fn refresh_system_animation(&mut self) {
        self.motion_enabled = system_animation_enabled();
        self.dirty = true;
    }

    /// 显示一条 Toast：占用岛体 5 秒，期间强制收起展开态。
    pub fn show_toast(&mut self, notif: ToastNotification) {
        self.active_toast = Some(notif);
        self.toast_expires_at = Some(Instant::now() + Duration::from_secs(5));
        self.expanded = false;
        self.expand_hover_bridge = None;
        self.dirty = true;
    }

    /// 是否存在未过期的 Toast（渲染器据此抢占主内容区）。
    pub fn has_active_toast(&self) -> bool {
        self.active_toast.is_some()
    }

    /// 立即撤下 Toast 并返回它，供上层决定是否点击激活。无 Toast 时返回 None。
    pub fn dismiss_toast(&mut self) -> Option<ToastNotification> {
        let taken = self.active_toast.take();
        if taken.is_some() {
            self.toast_expires_at = None;
            self.dirty = true;
        }
        taken
    }

    /// 标记需要下一帧重绘（尺寸/内容变化时由外部调用）。
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// 计算当前胶囊在屏幕坐标下的包围盒（DIP 布局 * 缩放 + 窗口原点），用于展开桥接判定。
    fn current_pill_screen_rect(&self) -> Option<RECT> {
        let mut wr = RECT::default();
        unsafe {
            GetWindowRect(self.hwnd, &mut wr).ok()?;
        }
        let scale = self.dpi / 96.0;
        let p = self.renderer.layout.outline_bounds();
        if p.w <= 1.0 || p.h <= 1.0 {
            return None;
        }
        Some(RECT {
            left: wr.left + (p.x * scale).round() as i32,
            top: wr.top + (p.y * scale).round() as i32,
            right: wr.left + ((p.x + p.w) * scale).round() as i32,
            bottom: wr.top + ((p.y + p.h) * scale).round() as i32,
        })
    }

    /// 切换展开/收起状态。
    ///
    /// 展开时记录紧凑态屏幕矩形作为"悬停桥"，避免紧凑宽度大于展开宽度时
    /// 光标停留在原位触发误收起；收起时记录光标锚点，防止变化后的胶囊再次包住光标造成反复展开。
    pub fn set_expanded(&mut self, exp: bool) {
        if self.expanded != exp {
            self.expanded = exp;
            self.xiaoyu.on_expanded_changed(exp);
            // 切换瞬间清空 hover 计时，避免用旧计时立刻触发下一步动作。
            self.hover_enter_at = None;
            self.hover_leave_at = None;
            if exp {
                self.expand_hover_bridge = self.current_pill_screen_rect();
                self.collapse_cursor_anchor = None;
            } else {
                self.expand_hover_bridge = None;
                let mut pt = POINT::default();
                if unsafe { GetCursorPos(&mut pt).is_ok() } {
                    self.collapse_cursor_anchor = Some((pt.x, pt.y));
                }
            }
            self.dirty = true;
            logger::info("ISLAND", if exp { "Expanded" } else { "Collapsed" });
        }
    }

    /// 刷新全屏遮挡状态；仅在开启 `hide_in_fullscreen` 时生效，且限频 200ms 以免高频探测。
    pub fn refresh_fullscreen(&mut self, cfg: &AppConfig) {
        let now = Instant::now();
        let blocked = if !cfg.hide_in_fullscreen {
            self.fullscreen_last_checked = None;
            false
        } else if self.fullscreen_last_checked.is_none_or(|last| now - last >= Duration::from_millis(200)) {
            self.fullscreen_last_checked = Some(now);
            crate::desktop::fullscreen_on_island_monitor(self.hwnd)
        } else {
            return;
        };
        if blocked != self.fullscreen_blocked {
            self.fullscreen_blocked = blocked;
            self.dirty = true;
        }
    }

    /// 是否需要音频数据：只在可见、有会话、正在播放且开启可视化时才订阅频谱。
    pub fn wants_audio(&self, cfg: &AppConfig, media: &MediaSnapshot) -> bool {
        self.is_visible && media.has_session && media.is_playing && cfg.show_visualizer
    }

    /// 隐藏时释放离屏模糊图层与液态玻璃资源，降低显存占用。
    pub fn release_hidden_surfaces_if_hidden(&mut self) {
        if !self.is_visible {
            self.renderer.release_hidden_surfaces();
            self.liquid_glass.release_resources();
        }
    }

    /// 让"截屏排除"状态与配置保持一致；切换到液态玻璃时必须失效旧背景缓存。
    fn sync_capture_exclusion(&mut self, cfg: &AppConfig) {
        let want = cfg.hide_from_capture || cfg.material == GlassMaterial::LiquidGlass;
        if want != self.capture_excluded {
            match crate::desktop::exclude_from_capture(self.hwnd, want) {
                Ok(()) => {
                    self.capture_excluded = want;
                    if want && cfg.material == GlassMaterial::LiquidGlass {
                        self.liquid_glass.invalidate_backdrop();
                        self.dirty = true;
                    }
                }
                Err(err) => {
                    logger::warn("CAPTURE", &format!("Could not sync capture exclusion: {err}"));
                }
            }
        }
    }

    /// Non-blocking desktop backdrop poll for Liquid Glass: only marks the island dirty when
    /// pixels behind the active pill actually changed.
    /// 中文补充：非阻塞轮询液态玻璃所需的桌面背景，仅当胶囊背后像素真正变化时才标记重绘；
    /// 材质不是液态玻璃或窗口不可见时直接释放资源并让 GPU 回收显存。
    pub fn poll_liquid_glass(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        self.sync_capture_exclusion(cfg);
        if cfg.material != GlassMaterial::LiquidGlass || !self.is_visible {
            if self.liquid_glass.is_active() {
                self.liquid_glass.release_resources();
                gpu.trim_gpu_memory();
            }
            return;
        }
        if self.liquid_glass.poll_desktop_backdrop(
            gpu,
            self.hwnd,
            self.dpi,
            self.renderer.layout.pill,
        ) == BackdropUpdate::Updated
        {
            self.dirty = true;
        }
    }

    /// 依据配置与媒体/全屏状态决定显示或隐藏；隐藏时清理一切交互与弹簧中间态。
    fn apply_config_visibility(&mut self, cfg: &AppConfig, has_media: bool) {
        let should_show = !cfg.hidden && !self.fullscreen_blocked && (has_media || cfg.show_when_idle);
        if should_show != self.is_visible {
            self.is_visible = should_show;
            self.dirty = true;
            if !should_show {
                if self.dragging_seek {
                    unsafe { let _ = ReleaseCapture(); }
                }
                self.dragging_seek = false;
                self.seek_preview = None;
                self.hover_target = HitTarget::None;
                self.pressed_target = HitTarget::None;
                self.pointer_inside_pill = false;
                self.set_expanded(false);
                self.hover_enter_at = None;
                self.hover_leave_at = None;
                self.expand_hover_bridge = None;
                self.collapse_cursor_anchor = None;
                self.last_cursor_screen = None;
                self.renderer.release_hidden_surfaces();
                self.liquid_glass.release_resources();
            }
            unsafe {
                let _ = ShowWindow(
                    self.hwnd,
                    if should_show {
                        SW_SHOWNOACTIVATE
                    } else {
                        SW_HIDE
                    },
                );
            }
            if should_show {
                self.ensure_topmost_if_needed(None);
            }
            logger::info(
                "ISLAND",
                if should_show {
                    "Island shown"
                } else {
                    "Island hidden"
                },
            );
        }
        let k = cfg.spring_stiffness;
        let bounce = cfg.spring_bounce as f32 / 100.0;
        self.width_spring.set_tuning(k, bounce);
        self.height_spring.set_tuning(k, bounce);
        self.radius_spring.set_tuning(k, bounce);
        self.morph_spring.set_tuning(k * 1.05, 0.0);
        self.pager.set_tuning(k, bounce);
    }

    /// 重新对齐到主屏（显示器切换/分辨率变化后调用），只移动不改变尺寸。
    pub fn recenter_on_primary(&mut self) {
        let monitor = primary_monitor_bounds();
        self.monitor_w_px = monitor.width();
        self.dirty = true;
        let scale = self.dpi / 96.0;
        let w_px = (self.canvas_w_dip * scale).round() as i32;
        let h_px = (self.canvas_h_dip * scale).round() as i32;
        let (win_x, win_y) = monitor.anchor(self.last_position, w_px, h_px);
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
            );
        }
        self.ensure_topmost_if_needed(None);
        logger::info(
            "ISLAND",
            &format!("Recentered on display (mon_w={}px)", monitor.width()),
        );
    }

    /// Event-driven, fullscreen-safe topmost check & repair (zero polling, zero redundant DWM churn).
    /// 中文补充：事件驱动的置顶修复，仅在真正被压到下层时重设 Z 序，避免无谓的 DWM 开销。
    pub fn ensure_topmost_if_needed(&self, own_overlay: Option<HWND>) {
        if !self.is_visible {
            return;
        }
        match crate::desktop::ensure_window_topmost_if_needed(self.hwnd, own_overlay) {
            crate::desktop::TopmostCheckResult::Restored => {
                logger::info("ZORDER", "Restored island topmost Z-order after shell/window transition");
            }
            crate::desktop::TopmostCheckResult::ResetStuckBit => {
                logger::info("ZORDER", "Reset stuck WS_EX_TOPMOST bit and restored island above desktop/window");
            }
            _ => {}
        }
    }

    /// 无条件把窗口提到 TOPMOST（不做检测），用于全屏退出等需要立刻抢回的时机。
    pub fn raise_topmost(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE | windows::Win32::UI::WindowsAndMessaging::SWP_NOMOVE,
            );
            if self.is_visible {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
        }
    }

    /// 设置渲染帧定时器间隔（毫秒）；间隔未变则直接返回，0 表示停表。
    fn set_frame_timer(&mut self, interval_ms: u32) {
        if self.frame_timer_ms == interval_ms {
            return;
        }
        unsafe {
            if interval_ms != 0 {
                if SetTimer(self.hwnd, TIMER_PERF_FRAME_ID, interval_ms, None) == 0 {
                    return;
                }
            } else {
                let _ = windows::Win32::UI::WindowsAndMessaging::KillTimer(
                    self.hwnd,
                    TIMER_PERF_FRAME_ID,
                );
            }
        }
        self.frame_timer_ms = interval_ms;
    }

    // Keep interaction and spring motion at display refresh. The audio bands
    // and elapsed time can share a lower-frequency timer between interactions.
    /// 是否需要持续渲染：可见、未等待 GPU 恢复，且存在脏标记/形变/拖拽。
    pub fn needs_continuous_render(&self) -> bool {
        self.is_visible && !self.needs_gpu_recovery
            && (self.dirty || self.is_morph_active() || self.dragging_seek)
    }

    /// 是否可借用低频光标定时器完成渲染（无帧定时器且无需持续渲染时走 20ms 轮询）。
    pub fn should_render_on_cursor_timer(&self, cfg: &AppConfig) -> bool {
        self.frame_timer_ms == 0 && (cfg.performance_mode || !self.needs_continuous_render())
    }

    /// 任一弹簧仍在收敛，或存在进行中的转场/倒计时/小鱼高刷需求，即视为形变活跃。
    fn is_morph_active(&self) -> bool {
        self.width_spring.is_active(0.05)
            || self.height_spring.is_active(0.05)
            || self.radius_spring.is_active(0.05)
            || self.morph_spring.is_active(0.001)
            || self.pager.is_active()
            || self.cover_transition > 0.0
            || self.track_blur_pulse > 0.0
            || self.lyric_transitioning
            || self.lyric_countdown_visible()
            || self
                .xiaoyu
                .wants_high_refresh(!self.last_position.is_side())
    }

    /// 倒计时是否正显示在可见的歌词轨道上（此时需要持续刷新以更新秒数）。
    fn lyric_countdown_visible(&self) -> bool {
        self.active_toast.is_none()
            && self.last_position.is_side() == self.expanded
            && matches!(self.lyric_current, LyricSlotOwned::Countdown)
    }

    /// 小鱼展开态标题：优先节日/时段问候语，退回到表情自带的默认标题。
    fn xiaoyu_headline(&self) -> &'static str {
        self.xiaoyu
            .expanded_greeting()
            .or_else(|| self.xiaoyu.active_greeting())
            .unwrap_or_else(|| self.xiaoyu.current_expression().expanded_title_zh())
    }

    /// Applies system or manual DPI scaling by resizing the HWND, SwapChain, D2D target, and Composition visuals.
    /// 中文补充：读取窗口当前系统 DPI 后按配置（自动跟随/手动百分比）重新缩放整体表面。
    pub fn apply_scale(&mut self, gpu: &GpuContext, cfg: &AppConfig) {
        self.apply_system_dpi(gpu, cfg, unsafe { GetDpiForWindow(self.hwnd) });
    }

    /// 以给定系统 DPI 更新状态，并在生效 DPI 变化超过 0.5 时才真正重建表面（避免抖动）。
    pub fn apply_system_dpi(&mut self, gpu: &GpuContext, cfg: &AppConfig, dpi: u32) {
        if dpi > 0 {
            self.system_dpi = dpi as f32;
        }
        let target_dpi = effective_dpi(self.system_dpi, cfg);
        if (target_dpi - self.dpi).abs() >= 0.5 {
            self.resize_surface(gpu, target_dpi, self.canvas_w_dip, self.canvas_h_dip);
        }
    }

    /// Dynamically resizes the HWND, SwapChain, D2D target, and Composition visuals
    /// whenever DPI scale or required canvas width (for long titles/lyrics) changes.
    /// 中文补充：重建顺序为 1x1 占位位图 -> 释放依赖尺寸的临时资源 -> ResizeBuffers -> 重新绑定目标 ->
    /// 更新 HWND 位置尺寸与合成层；任何一步失败都保留旧缓冲区或标记需要 GPU 恢复。
    fn resize_surface(
        &mut self,
        gpu: &GpuContext,
        target_dpi: f32,
        target_canvas_w_dip: f32,
        target_canvas_h_dip: f32,
    ) {
        let scale = target_dpi / 96.0;
        let w_px = (target_canvas_w_dip * scale).round().max(1.0) as i32;
        let h_px = (target_canvas_h_dip * scale).round().max(1.0) as i32;
        let (win_x, win_y) = primary_monitor_bounds().anchor(self.last_position, w_px, h_px);

        unsafe {
            let Ok(dummy) = gpu.create_offscreen_bitmap(&self.dc, 1, 1, target_dpi) else {
                return;
            };
            self.renderer.release_transient_blur_surfaces();
            self.liquid_glass.release_swap_chain_target();
            self.dc.SetTarget(None);
            self.target_bitmap = dummy;
            let resized = self
                .swap_chain
                .ResizeBuffers(
                    0,
                    w_px as u32,
                    h_px as u32,
                    DXGI_FORMAT_UNKNOWN,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                )
                .is_ok();

            // A failed resize leaves the previous buffers usable. Restore the original target.
            let bound_dpi = if resized { target_dpi } else { self.dpi };
            let Ok(bitmap) = gpu.bind_swap_chain_target(&self.dc, &self.swap_chain, bound_dpi)
            else {
                self.needs_gpu_recovery = true;
                return;
            };
            self.target_bitmap = bitmap;
            if !resized {
                return;
            }

            self.dc.SetDpi(target_dpi, target_dpi);
            self.dpi = target_dpi;
            self.canvas_w_dip = target_canvas_w_dip;
            self.canvas_h_dip = target_canvas_h_dip;
            let _ = SetWindowPos(
                self.hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                w_px,
                h_px,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
            self.composition.resize(w_px as f32, h_px as f32);
            self.renderer.set_canvas_dpi(target_dpi);
            self.last_region = None;
            self.side_outline = None;
            self.dirty = true;
            logger::info(
                "ISLAND",
                &format!("Surface resized: {w_px}x{h_px}px (canvas_w={target_canvas_w_dip:.0}dp @ {target_dpi:.0} DPI)"),
            );
        }
    }

    /// Keeps input within the pill pixels without clipping fractional visual alpha.
    /// 中文补充：按胶囊形状同步 Win32 窗口区域（SetWindowRgn），保证点击穿透区域与可见像素一致。
    fn sync_window_rgn(
        &mut self,
        pill: Rect,
        radius: f32,
        material: GlassMaterial,
        side: Option<Side>,
    ) {
        // The side scan already rounds its full silhouette outward, including
        // the two concave fillets. Inflating the body here would admit empty
        // corner pixels into the HWND during fractional-DPI morphs.
        let padding = if side.is_some() {
            0.0
        } else {
            region_padding(&self.composition, material)
        };
        let region = pixel_region(pill, radius, self.dpi / 96.0, padding, side);
        let redraw = self.composition.uses_hwnd_acrylic();
        if self.last_region != Some(region)
            && apply_window_region(self.hwnd, region, &mut self.region_buffer, redraw)
        {
            self.last_region = Some(region);
        }
    }

    /// Polled every 20ms to seamlessly toggle click-through, handle hover/leave delays,
    /// detect outside clicks for ClickOutside collapse, and refresh the idle clock on minute change.
    /// 中文补充：20ms 光标轮询入口。负责空闲时钟走字、hover/leave 延时判定、
    /// 展开桥接矩形维护、外部点击收起，以及命中目标（光标形状）更新。
    pub fn poll_cursor(&mut self, cfg: &AppConfig) {
        if !self.is_visible {
            return;
        }
        // Keep idle clock accurate on minute boundaries without burning CPU
        let min_now = current_minute_stamp();
        if min_now != self.last_idle_minute {
            self.last_idle_minute = min_now;
            if (!cfg.island_position.is_side() && cfg.idle_content == IdleContent::Time)
                || self.expanded
            {
                self.dirty = true;
            }
        }

        let mut pt = POINT::default();
        let mut wr = RECT::default();
        // 取不到光标或窗口位置时跳过本帧，保持上一次状态。
        unsafe {
            if GetCursorPos(&mut pt).is_err() || GetWindowRect(self.hwnd, &mut wr).is_err() {
                return;
            }
        }
        let prev_cursor = self.last_cursor_screen;
        self.last_cursor_screen = Some((pt.x, pt.y));

        // 光标离开收起锚点超过 4px 后即失效，避免用户只是把鼠标挪开一点又落回胶囊。
        if let Some(anchor) = self.collapse_cursor_anchor {
            if cursor_moved_beyond(anchor, (pt.x, pt.y), 4) {
                self.collapse_cursor_anchor = None;
            }
        }

        // 屏幕像素 -> 逻辑 DIP 坐标：减去窗口原点后按 DPI 缩放。
        let scale = self.dpi / 96.0;
        let lx = (pt.x - wr.left) as f32 / scale;
        let ly = (pt.y - wr.top) as f32 / scale;

        let layout = &self.renderer.layout;
        // 已在胶囊内时预留 3 DIP 容差，防止圆角边缘抖动导致指针反复进出。
        let inside = layout.contains(lx, ly, if self.pointer_inside_pill { 3.0 } else { 0.0 });

        // Once the pointer enters the expanded pill's final horizontal span, retire the
        // pre-expand compact-wing bridge so later leaves collapse normally.
        if self.expanded && inside && self.morph_spring.target > 0.5 {
            let pill_center_x = layout.pill.x + layout.pill.w * 0.5;
            let expanded_half_w = self.width_spring.target * 0.5;
            let in_final_shape = if cfg.island_position.is_side() {
                (ly - (layout.pill.y + layout.pill.h * 0.5)).abs()
                    <= (self.height_spring.target * 0.5 - 2.0).max(0.0)
            } else {
                (lx - pill_center_x).abs() <= (expanded_half_w - 2.0).max(0.0)
            };
            if in_final_shape {
                self.expand_hover_bridge = None;
            }
        }

        // 展开桥：紧凑态比展开态更宽时，用旧胶囊矩形兜住光标，防止刚展开就被判定"离开"。
        let in_expand_bridge = if self.expanded && cfg.collapse_trigger == CollapseTrigger::Leave {
            if let Some(bridge) = self.expand_hover_bridge {
                let pad = (3.0 * scale).round() as i32;
                let hit = point_in_screen_rect(pt.x, pt.y, bridge, pad);
                if !hit {
                    self.expand_hover_bridge = None;
                }
                hit
            } else {
                false
            }
        } else {
            false
        };

        // ===== 光标在胶囊内（或正在拖拽进度条）=====
        if inside || self.dragging_seek {
            self.outside_mouse_down = false;
            // 刚进入：通知小鱼、清除离开计时，并在 Hover 模式下起算展开延时。
            if !self.pointer_inside_pill {
                self.pointer_inside_pill = true;
                self.xiaoyu.notify_user_activity();
                self.hover_leave_at = None;
                if cfg.expand_trigger == ExpandTrigger::Hover && !self.expanded {
                    let pill_growing_into_cursor = (self.width_spring.value
                        < self.width_spring.target - 0.5
                        || self.width_spring.velocity > 2.0)
                        && prev_cursor
                            .is_some_and(|prev| !cursor_moved_beyond(prev, (pt.x, pt.y), 3));
                    let suppressed =
                        self.collapse_cursor_anchor.is_some() || pill_growing_into_cursor;
                    if !suppressed {
                        self.hover_enter_at = Some(Instant::now());
                    }
                }
            }
            if cfg.expand_trigger == ExpandTrigger::Hover && !self.expanded {
                // 悬停达到 `expand_delay_ms` 才展开，避免掠过时误触。
                if let Some(t0) = self.hover_enter_at {
                    if t0.elapsed().as_millis() >= cfg.expand_delay_ms as u128 {
                        self.set_expanded(true);
                    }
                }
            }
            let new_hit = self.renderer.hit_test(lx, ly);
            if new_hit != self.hover_target {
                self.hover_target = new_hit;
                self.dirty = true;
            }
        } else {
            // ===== 光标在胶囊外 =====
            if self.pointer_inside_pill {
                self.pointer_inside_pill = false;
                self.hover_target = HitTarget::None;
                self.pressed_target = HitTarget::None;
                self.hover_enter_at = None;
                self.hover_leave_at = if in_expand_bridge {
                    None
                } else {
                    Some(Instant::now())
                };
                self.dirty = true;
            }
            if self.expanded {
                match cfg.collapse_trigger {
                    CollapseTrigger::Leave => {
                        if in_expand_bridge {
                            self.hover_leave_at = None;
                        } else {
                            let t_leave = *self.hover_leave_at.get_or_insert_with(Instant::now);
                            if t_leave.elapsed().as_millis() >= cfg.collapse_delay_ms as u128 {
                                self.set_expanded(false);
                            }
                        }
                    }
                    CollapseTrigger::ClickOutside => {
                        // 用全局按键状态检测"外部按下"：胶囊窗口本身收不到外部点击消息。
                        let btn_down = unsafe {
                            ((GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000) != 0
                                || ((GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16) & 0x8000) != 0
                        };
                        if btn_down && !self.outside_mouse_down {
                            self.set_expanded(false);
                        }
                        self.outside_mouse_down = btn_down;
                    }
                }
            } else {
                self.outside_mouse_down = false;
            }
        }
    }

    /// Shows pointer finger (`IDC_HAND`) when the island can be clicked to expand or hovering interactive controls.
    /// 中文补充：根据当前命中目标切换手型/箭头光标，胶囊本体仅在可点击时显示手型。
    pub fn apply_cursor(&self, cfg: &AppConfig) {
        let pointer = match self.hover_target {
            HitTarget::BtnPrev
            | HitTarget::BtnPlayPause
            | HitTarget::BtnNext
            | HitTarget::BtnSettings
            | HitTarget::ProgressBar
            | HitTarget::PrevSession
            | HitTarget::NextSession
            | HitTarget::AlbumArt => true,
            HitTarget::PillBody => {
                self.active_toast.is_some()
                    || (!self.expanded && cfg.expand_trigger == ExpandTrigger::Click)
                    || self.expanded
            }
            HitTarget::None => false,
        };
        unsafe {
            SetCursor(if pointer {
                self.cursor_hand
            } else {
                self.cursor_arrow
            });
        }
    }

    /// 处理鼠标移动：拖拽进度条时更新预览位置，否则重算命中目标。
    ///
    /// 参数为客户端像素坐标，内部按 DPI 换算成 DIP 再交给渲染器做命中测试。
    pub fn on_mouse_move(&mut self, x_px: i32, y_px: i32) {
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;

        if self.dragging_seek {
            let pb = self.renderer.layout.progress_bar;
            if pb.w > 1.0 {
                self.seek_preview = Some(clamp01((lx - pb.x) / pb.w));
                self.dirty = true;
            }
            return;
        }

        let new_hit = self.renderer.hit_test(lx, ly);
        if new_hit != self.hover_target {
            self.hover_target = new_hit;
            self.dirty = true;
        }
    }

    /// 左键按下：记录按压目标；若命中进度条则进入拖拽并捕获鼠标。
    ///
    /// 捕获鼠标（`SetCapture`）保证指针移出窗口后仍能收到移动/抬起消息。
    pub fn on_lbutton_down(&mut self, x_px: i32, y_px: i32) {
        self.ensure_topmost_if_needed(None);
        self.xiaoyu.notify_user_activity();
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;
        let hit = self.renderer.hit_test(lx, ly);
        self.pressed_target = hit;

        if hit == HitTarget::ProgressBar {
            self.dragging_seek = true;
            unsafe {
                SetCapture(self.hwnd);
            }
            let pb = self.renderer.layout.progress_bar;
            if pb.w > 1.0 {
                self.seek_preview = Some(clamp01((lx - pb.x) / pb.w));
            }
        }
        self.dirty = true;
    }

    /// 左键抬起：完成点击分发（Toast 激活、进度条 seek、媒体控制、会话切换、展开/收起）。
    ///
    /// 返回需要冒泡给宿主的 `IslandEvent`；要求按下与抬起命中同一目标，避免误触。
    pub fn on_lbutton_up(
        &mut self,
        x_px: i32,
        y_px: i32,
        cfg: &AppConfig,
        media: &MediaSnapshot,
    ) -> IslandEvent {
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;
        let was_pressed = self.pressed_target;
        self.pressed_target = HitTarget::None;
        if let Some(notif) = self.dismiss_toast() {
            crate::toast::activate_toast(&notif);
            return IslandEvent::None;
        }

        // 结束拖拽：释放鼠标捕获，把预览比例按总时长换算为秒并下发 Seek 命令。
        if self.dragging_seek {
            self.dragging_seek = false;
            unsafe {
                let _ = ReleaseCapture();
            }
            let ratio = self.seek_preview.take();
            self.dirty = true;
            if let Some(r) = ratio {
                if media.can_seek && media.has_timeline() {
                    let target_s = (r as f64) * media.duration_secs;
                    self.lyric_timeline.notify_user_seek(target_s);
                    logger::info("UI", &format!("Seek bar dragged to {:.1}s", target_s));
                    return IslandEvent::MediaCmd(MediaCommand::SeekSeconds(target_s));
                }
            }
            return IslandEvent::None;
        }

        let hit = self.renderer.hit_test(lx, ly);
        self.dirty = true;

        // 按下与抬起命中不同目标时视为取消点击，不触发任何动作。
        if hit != was_pressed {
            return IslandEvent::None;
        }

        // 按命中的控件分发动作；会话切换交给 pager 播放分页动画。
        match hit {
            HitTarget::BtnPlayPause => {
                logger::info("UI", "Clicked Play/Pause");
                IslandEvent::MediaCmd(MediaCommand::TogglePlayPause)
            }
            HitTarget::BtnPrev => {
                logger::info("UI", "Clicked Previous");
                IslandEvent::MediaCmd(MediaCommand::Previous)
            }
            HitTarget::BtnNext => {
                logger::info("UI", "Clicked Next");
                IslandEvent::MediaCmd(MediaCommand::Next)
            }
            HitTarget::BtnSettings => {
                logger::info("UI", "Clicked Settings button on island");
                IslandEvent::OpenSettings
            }
            HitTarget::PrevSession => {
                self.pager.start(-1, media);
                self.dirty = true;
                IslandEvent::CycleSession(-1)
            }
            HitTarget::NextSession => {
                self.pager.start(1, media);
                self.dirty = true;
                IslandEvent::CycleSession(1)
            }
            HitTarget::AlbumArt => {
                if media.has_session && !media.app_id.trim().is_empty() {
                    logger::info(
                        "UI",
                        &format!("Clicked album art -> activating '{}' ({})", media.source_app, media.app_id),
                    );
                    crate::toast::activate_aumid(&media.app_id, "", "", &media.source_app);
                }
                IslandEvent::None
            }
            HitTarget::PillBody => {
                if cfg.expand_trigger == ExpandTrigger::Click || !self.expanded {
                    self.set_expanded(!self.expanded);
                } else {
                    self.set_expanded(false);
                }
                IslandEvent::None
            }
            _ => IslandEvent::None,
        }
    }

    /// 右键抬起：取当前光标屏幕坐标，请求宿主弹出右键菜单。
    pub fn on_rbutton_up(&mut self) -> IslandEvent {
        let mut pt = POINT::default();
        unsafe {
            let _ = GetCursorPos(&mut pt);
        }
        IslandEvent::ShowContextMenu(pt.x, pt.y)
    }

    /// Renders one frame.
    /// - In Standard Mode (`!cfg.performance_mode`): runs uncapped at monitor-native VSync (`Present(1, 0)`).
    /// - In Performance Mode (`cfg.performance_mode`): uses gentle 30 FPS timer pacing.
    ///
    /// 中文补充：每帧主循环。按顺序完成——位置/DPI/全屏与可见性校验、会话分页动画推进、
    /// 封面与模糊脉冲、歌词轨道匹配与转场、小鱼生命周期、紧凑/展开目标尺寸计算、
    /// 弹簧积分、画布增减、胶囊几何与窗口区域同步、液态玻璃预绘制，
    /// 最后把 SMTC 快照 + 歌词 + 频谱 + 小鱼帧交给 `renderer.render` 并 Present。
    ///
    /// - `spectrum_levels`：WASAPI 采样的 N 段频谱能量；
    /// - `lyric_track`：与当前曲目匹配的歌词轨道（可为 None）。
    pub fn tick_and_render(
        &mut self,
        gpu: &GpuContext,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        spectrum_levels: [f32; SPECTRUM_BANDS],
        lyric_track: Option<&LyricTrack>,
    ) {
        let side = Side::from_position(cfg.island_position);
        let side_mode = side.is_some();
        // 停靠位置变化：若跨越"顶部/底部 <-> 左右"布局族则重建画布，并清空所有悬停中间态。
        if self.last_position != cfg.island_position {
            let changed_layout = self.last_position.is_side() != side_mode;
            self.last_position = cfg.island_position;
            self.hover_enter_at = None;
            self.hover_leave_at = None;
            self.expand_hover_bridge = None;
            self.collapse_cursor_anchor = None;
            self.pointer_inside_pill = false;
            self.hover_target = HitTarget::None;
            self.side_lyric_scroll_since = None;
            if changed_layout {
                let (w, h) = canvas_dimensions(cfg.island_position);
                self.resize_surface(gpu, self.dpi, w, h);
                self.lyric_outgoing = LyricSlotOwned::Empty;
                self.lyric_transitioning = false;
            }
            self.recenter_on_primary();
            self.dirty = true;
        }
        // 每帧前置校验：全屏遮挡、DPI 变化、GPU 恢复挂起、Toast 过期、可见性。
        self.refresh_fullscreen(cfg);
        self.apply_scale(gpu, cfg);
        if self.needs_gpu_recovery {
            return;
        }
        // Toast 到期自动撤下。
        if let Some(exp) = self.toast_expires_at {
            if Instant::now() >= exp {
                self.active_toast = None;
                self.toast_expires_at = None;
                self.dirty = true;
            }
        }
        self.apply_config_visibility(cfg, media.has_session || self.active_toast.is_some());
        self.renderer.expire_blur_surface();
        if !self.is_visible {
            self.set_frame_timer(0);
            self.current_fps = 0.0;
            self.trim_if_idle(gpu);
            return;
        }

        // 帧间隔做上下限夹取，既防 0 除也防长卡顿后弹簧一步跳过头。
        let now = Instant::now();
        let dt = (now - self.last_frame_at).as_secs_f32().clamp(0.0005, 0.05);
        self.last_frame_at = now;

        // 模糊脉冲只在"系统允许动画 + 配置开启转场模糊 + 非性能模式"时启用。
        let allow_blur = self.motion_enabled && cfg.transition_blur && !cfg.performance_mode;
        // 收起、Toast 抢占或没有会话时，分页动画必须立即中止。
        if !self.expanded || self.active_toast.is_some() || !media.has_session {
            self.pager.cancel();
        }
        // 冻结阶段用旧会话快照渲染，避免 SMTC 已换源导致提前闪新内容。
        let pager_active = self.pager.update(dt, media, allow_blur);
        let frozen_outgoing = self.pager.outgoing_clone();
        let displayed_media = frozen_outgoing.as_deref().unwrap_or(media);

        // 换曲检测：track_revision 变化时触发一次性模糊脉冲，随后按 dt 线性衰减。
        let revision = displayed_media.has_session.then_some(displayed_media.track_revision);
        let previous_pulse = self.track_blur_pulse;
        self.track_blur_pulse = if !allow_blur || revision.is_none() || pager_active {
            0.0
        } else if self.last_track_revision.is_some() && self.last_track_revision != revision {
            1.0
        } else {
            (previous_pulse - dt * 3.6).max(0.0)
        };
        self.last_track_revision = revision;
        self.dirty |= previous_pulse != self.track_blur_pulse;

        // 同步封面纹理；封面真正更换时注入 1.0 的过渡值并逐帧衰减，形成交叉淡入。
        let art_changed = self.renderer.sync_album_art(&self.dc, displayed_media);
        let previous_transition = self.cover_transition;
        self.cover_transition = if !allow_blur || !displayed_media.has_session || pager_active {
            0.0
        } else if art_changed {
            1.0
        } else {
            (previous_transition - dt * 6.0).max(0.0)
        };
        self.dirty |= art_changed || previous_transition != self.cover_transition;

        // 歌词轨道必须同时满足：开启歌词、有会话、revision 与 track_key 都与实时快照匹配。
        let live_matched_lyric = lyric_track.filter(|t| {
            cfg.lyrics_enabled
                && media.has_session
                && t.track_revision == media.track_revision
                && track_key_matches(&t.track_key, media)
        });
        // Always advance timeline with the real live SMTC snapshot (never frozen pager outgoing)
        // so active & background sessions stay accurately synchronized across session switches.
        let lyric_pos_secs = self.lyric_timeline.advance(media, live_matched_lyric);
        // 在"实时快照"的基础上再做一次过滤，保证歌词与当前实际显示的会话（可能是冻结的旧会话）一致。
        let matched_lyric_track = live_matched_lyric.filter(|t| {
            displayed_media.has_session
                && t.track_revision == displayed_media.track_revision
                && (frozen_outgoing.is_none() || track_key_matches(&t.track_key, displayed_media))
        });
        let next_cue = matched_lyric_track.map_or(LyricDisplayCue::None, |t| {
            let eff = (lyric_pos_secs + cfg.lyrics_offset_secs as f64).max(0.0);
            t.display_cue_at(eff)
        });

        let mut lyric_just_started = false;
        let effective_transition = cfg.effective_lyric_transition();
        // 歌词轨道仅在"无 Toast 且 侧边模式 == 展开态"时可见（顶部/底部只在展开时显示歌词）。
        let lyric_lane_visible = self.active_toast.is_none() && side_mode == self.expanded;

        // 有匹配轨道：解析出下一句提示内容，必要时启动转场动画。
        if let Some(track) = matched_lyric_track {
            self.lyric_countdown_remaining = match next_cue {
                LyricDisplayCue::Countdown { remaining_secs } => remaining_secs,
                _ => 0.0,
            };
            // 歌词内容变化：换曲直接切（不动画），同曲换句则走滑动/模糊转场。
            let changed_track = displayed_media.track_revision != self.lyric_track_rev
                || self.lyric_track_key != track.track_key;
            if changed_track || !self.lyric_current.matches_cue(&next_cue) {
                self.side_lyric_scroll_since = None;
                let next_slot = match next_cue {
                    LyricDisplayCue::None => LyricSlotOwned::Empty,
                    LyricDisplayCue::Line(text) => LyricSlotOwned::Text(text.to_owned()),
                    LyricDisplayCue::Countdown { .. } => LyricSlotOwned::Countdown,
                };
                let prev = std::mem::replace(&mut self.lyric_current, next_slot);
                if changed_track {
                    self.lyric_track_rev = displayed_media.track_revision;
                    self.lyric_track_key.clone_from(&track.track_key);
                }
                if !changed_track
                    && lyric_lane_visible
                    && self.motion_enabled
                    && (!prev.is_empty() || !self.lyric_current.is_empty())
                {
                    // 保留旧内容作为 outgoing，并新建一条 0 -> 1 的弹簧驱动转场进度。
                    self.lyric_outgoing = prev;
                    let stiffness = if effective_transition == LyricTransition::Blur {
                        180.0
                    } else {
                        210.0
                    };
                    self.lyric_transition_min_secs = if matches!(
                        effective_transition,
                        LyricTransition::SlideWave | LyricTransition::SlideWaveBlur
                    ) {
                        wave_transition_duration_secs(
                            self.lyric_outgoing.char_count(),
                            self.lyric_current.char_count(),
                        )
                    } else {
                        LYRIC_TRANSITION_MIN_SECS
                    };
                    self.lyric_slide_spring = Spring::new(0.0, stiffness, 0.0);
                    self.lyric_slide_spring.set_target(1.0);
                    self.lyric_elapsed = 0.0;
                    self.lyric_transitioning = true;
                    lyric_just_started = true;
                } else {
                    self.lyric_outgoing = LyricSlotOwned::Empty;
                    self.lyric_transitioning = false;
                    self.lyric_slide_spring.snap_to_target();
                    self.lyric_elapsed = 1.0;
                }
                self.dirty |= lyric_lane_visible;
            }
        } else {
            // 无可匹配轨道：清空歌词槽位与所有转场中间态（只在确有内容时置脏）。
            if !self.lyric_current.is_empty()
                || !self.lyric_outgoing.is_empty()
                || self.lyric_transitioning
            {
                self.lyric_current = LyricSlotOwned::Empty;
                self.lyric_outgoing = LyricSlotOwned::Empty;
                self.lyric_transitioning = false;
                self.lyric_slide_spring.snap_to_target();
                self.lyric_elapsed = 1.0;
                self.lyric_countdown_remaining = 0.0;
                self.dirty |= lyric_lane_visible;
            }
            self.lyric_track_rev = displayed_media.track_revision;
            self.lyric_track_key.clear();
        }

        // 侧边收起态不显示歌词，因此进入收起时立刻终止进行中的歌词转场。
        if side_mode && !self.expanded && self.lyric_transitioning {
            self.lyric_transitioning = false;
            self.lyric_outgoing = LyricSlotOwned::Empty;
        }

        // 推进歌词转场弹簧；同时满足"弹簧收敛"与"达到最短时长"才算结束。
        if self.lyric_transitioning {
            // Avoid jumping on frame 0 with stale idle timer dt; start smoothly near 0 and switch into VSync.
            let step_dt = if lyric_just_started { dt.min(0.008) } else { dt };
            let spring_active = self.lyric_slide_spring.update(step_dt, 0.0015);
            self.lyric_elapsed += step_dt;
            if !spring_active && self.lyric_elapsed >= self.lyric_transition_min_secs {
                self.lyric_transitioning = false;
                self.lyric_outgoing = LyricSlotOwned::Empty;
                self.lyric_slide_spring.snap_to_target();
            }
            self.dirty = true;
        }

        // ---- 尺寸目标计算：显示器可用宽度作为所有上限的基准（DIP） ----
        let monitor_width = self.monitor_w_px as f32 / (self.dpi / 96.0);
        let mon_w_dip = monitor_width.max(MIN_CANVAS_W_DIP);
        let has_active_lyric_slot = cfg.lyrics_enabled && !self.lyric_current.is_empty();
        // Always keep title width cached so expanded-state ellipsis stabilization knows if title overflows
        if !side_mode && media.has_session && !media.title.trim().is_empty() {
            let _ = self.renderer.measure_compact_title_width(gpu, &media.title);
        }
        // Manage Xiaoyu Assistant lifecycle (enter on idle Xiaoyu, playful exit when switching to Time/Blank)
        // 小鱼生命周期：有媒体/Toast 时立即隐去，空闲且配置开启时进场，关闭时播放退场。
        let was_xiaoyu_visible = self.xiaoyu.is_visible();
        if media.has_session || self.active_toast.is_some() {
            if self.xiaoyu.is_visible() {
                self.xiaoyu.hide_immediately();
                self.renderer.release_xiaoyu_resources();
                self.dirty = true;
            }
        } else if cfg.shows_xiaoyu() {
            if !self.xiaoyu.is_visible() || self.xiaoyu.is_exiting() {
                self.xiaoyu.start_enter(XIAOYU_COMPACT_REST_W);
                self.dirty = true;
            }
        } else if self.xiaoyu.is_visible() && !self.xiaoyu.is_exiting() {
            self.xiaoyu.start_exit();
            self.dirty = true;
        }

        if self.xiaoyu.is_visible() {
            // 只把"紧凑宽度"告诉小鱼，防止它在展开态漫游到胶囊边缘之外。
            let st = unsafe { GetLocalTime() };
            // Always feed COMPACT width (never expanded width!) so Xiaoyu never roams past compact pill edges
            let compact_stage_w = if !side_mode && !self.xiaoyu.is_exiting() {
                if let Some(greeting) = self.xiaoyu.compact_width_greeting() {
                    let gw = self.renderer.measure_xiaoyu_greeting_width(gpu, greeting);
                    (42.0 + gw + 14.0).clamp(XIAOYU_COMPACT_REST_W, 260.0)
                } else {
                    XIAOYU_COMPACT_REST_W
                }
            } else {
                XIAOYU_COMPACT_REST_W
            };
            self.xiaoyu
                .tick(dt, compact_stage_w, st.wHour, st.wMinute, self.expanded);
            if !self.xiaoyu.is_visible() && was_xiaoyu_visible {
                self.renderer.release_xiaoyu_resources();
            }
            self.dirty = true;
        }

        // ---- 紧凑态尺寸：按 侧边 / 有媒体 / 小鱼 / 空闲 四种形态分别计算 ----
        let (compact_width, compact_height, compact_radius) = if side_mode {
            (
                MINI_SIZE,
                side::compact_height(media.has_session && cfg.show_visualizer),
                MINI_RADIUS,
            )
        } else if media.has_session {
            let right_block = if cfg.show_visualizer { 32.0 } else { 8.0 };
            let lyric_right_edge = if cfg.show_visualizer {
                27.0 + LYRIC_GAP_RIGHT_VIZ
            } else {
                LYRIC_GAP_RIGHT_PLAIN
            };
            // 紧凑宽度随内容自适应：歌词 > 倒计时 > 标题 > 纯可视化 > 极简占位。
            let width = match (&self.lyric_current, cfg.lyrics_enabled) {
                (LyricSlotOwned::Text(text), true) => {
                    let lyric_w = self.renderer.measure_compact_lyric_width(gpu, text);
                    // Exact match to MediaHeader art_right (6+18=24) + LYRIC_GAP_LEFT and visualizer left (pill.w - 27)
                    let natural_width = 24.0 + LYRIC_GAP_LEFT + lyric_w + lyric_right_edge;
                    natural_width.clamp(100.0, MAX_LYRIC_CANVAS_W_DIP - 32.0)
                }
                (LyricSlotOwned::Countdown, true) => {
                    let natural_width = 24.0 + LYRIC_GAP_LEFT + LYRIC_COUNTDOWN_CONTENT_W + lyric_right_edge;
                    natural_width.max(100.0)
                }
                _ if cfg.show_compact_title && !media.title.trim().is_empty() => {
                    let title_w = self.renderer.measure_compact_title_width(gpu, &media.title);
                    let natural_width = 6.0 + 18.0 + 7.0 + title_w + 6.0 + right_block;
                    natural_width.clamp(100.0, (mon_w_dip - 24.0).max(200.0))
                }
                _ if cfg.show_visualizer => 96.0,
                _ => 72.0,
            };
            (width, COMPACT_PILL_H, COMPACT_PILL_H * 0.5)
        } else if self.xiaoyu.is_visible() {
            let w = if !self.xiaoyu.is_exiting() {
                if let Some(greeting) = self.xiaoyu.compact_width_greeting() {
                    let gw = self.renderer.measure_xiaoyu_greeting_width(gpu, greeting);
                    (42.0 + gw + 14.0).clamp(XIAOYU_COMPACT_REST_W, 260.0)
                } else {
                    XIAOYU_COMPACT_REST_W
                }
            } else {
                XIAOYU_COMPACT_REST_W
            };
            (w, XIAOYU_COMPACT_H, XIAOYU_COMPACT_H * 0.5)
        } else {
            idle_pill_dimensions(cfg)
        };
        let side_media_expanded =
            side_mode && self.expanded && media.has_session && self.active_toast.is_none();
        // 侧边画布还要受 GPU 最大位图尺寸约束，避免超长歌词撑爆纹理。
        let side_canvas_limit = if side_mode {
            let render_limit = self.max_bitmap_px as f32 / (self.dpi / 96.0);
            monitor_width.min(render_limit)
        } else {
            0.0
        };
        let mut side_lyric_overflow = 0.0;
        // ---- 展开态尺寸：侧边（媒体/小鱼/空白）、有媒体、小鱼、空闲 四种分支 ----
        let (expanded_width, expanded_h, expanded_r) = if side_mode {
            let width = if side_media_expanded {
                let content_w = match &self.lyric_current {
                    LyricSlotOwned::Text(text) => {
                        let w = self.renderer.measure_compact_lyric_width(gpu, text);
                        let visible_width =
                            side_canvas_limit - side_content_reserve(cfg.show_visualizer) - 4.0;
                        side_lyric_overflow = (w - visible_width).max(0.0);
                        w
                    }
                    LyricSlotOwned::Countdown => LYRIC_COUNTDOWN_CONTENT_W,
                    LyricSlotOwned::Empty => {
                        self.renderer.measure_compact_title_width(gpu, &media.title)
                    }
                };
                side_media_width(content_w, cfg.show_visualizer)
                    .min((side_canvas_limit - 2.0).max(MINI_SIZE))
            } else if let Some(headline) = self.xiaoyu.is_visible().then(|| self.xiaoyu_headline())
            {
                82.0 + self.renderer.measure_xiaoyu_greeting_width(gpu, headline)
            } else {
                MINI_BLANK_EXPANDED_W
            };
            let height = if side_media_expanded {
                side::MINI_MEDIA_H
            } else {
                MINI_SIZE
            };
            (width, height, MINI_SIZE * 0.5)
        } else if media.has_session {
            (cfg.expanded_width, 142.0, 28.0)
        } else if self.xiaoyu.is_visible() {
            let headline = self.xiaoyu_headline();
            let subline = current_xiaoyu_subline(cfg.use_24h_time);
            let ew = self
                .renderer
                .measure_xiaoyu_expanded_width(gpu, headline, &subline);
            (ew, XIAOYU_EXPANDED_H, 24.0)
        } else {
            (264.0, 66.0, 22.0)
        };
        // 侧边歌词溢出：先静止 0.65s 再以 56dp/s 匀速来回滚动，滚完即进入静止。
        let (side_lyric_offset, side_scroll_active) = if side_lyric_overflow > 0.0 {
            let start = *self.side_lyric_scroll_since.get_or_insert(now);
            let travel = ((now - start).as_secs_f32() - 0.65).max(0.0) * 56.0;
            (
                side_lyric_overflow * 0.5 - travel.min(side_lyric_overflow),
                travel <= side_lyric_overflow + 2.0,
            )
        } else {
            self.side_lyric_scroll_since = None;
            (0.0, false)
        };
        // ---- 目标形态选择：Toast 优先，其次展开态，最后紧凑态 ----
        let (mut target_w, target_h, target_r, target_morph) = if let Some(ref notif) = self.active_toast {
            let max_toast_w = if side_mode { SIDE_CANVAS_W - 28.0 } else { (mon_w_dip * 0.80).max(260.0) };
            let tw = self.renderer.measure_toast_width(gpu, notif).clamp(230.0, max_toast_w);
            (tw, 54.0, 27.0, 0.0)
        } else if self.expanded {
            (expanded_width, expanded_h, expanded_r, 1.0)
        } else {
            (compact_width, compact_height, compact_radius, 0.0)
        };
        if side_media_expanded && self.dragging_seek {
            // A changing lyric must not move the endpoints under the captured pointer.
            target_w = self.width_spring.target;
        }

        // 记录逼近方向：从更宽处收缩才允许"缓冲下冲"，扩张时绝不位移补偿。
        if (self.width_spring.target - target_w).abs() > 0.25 {
            self.width_approaching_from_above = self.width_spring.value > target_w;
        }
        self.width_spring.set_target(target_w);
        self.height_spring.set_target(target_h);
        self.radius_spring.set_target(target_r);
        self.morph_spring.set_target(target_morph);

        let was_morph_active = self.is_morph_active();
        // Always animate island size/morph changes with springs so no resize ever snaps.
        // 四条弹簧并行积分：宽、高、圆角、形态插值；任一仍在动即视为形变活跃。
        let a1 = self.width_spring.update(dt, 0.05);
        let a2 = self.height_spring.update(dt, 0.05);
        let a3 = self.radius_spring.update(dt, 0.05);
        let a4 = self.morph_spring.update(dt, 0.001);
        let morph_active = a1 || a2 || a3 || a4 || pager_active;
        self.dirty |= was_morph_active && !morph_active;
        // 高刷条件：任何形变/转场/倒计时/小鱼动作/拖拽都需要每帧重绘。
        let fast_animating = morph_active
            || self.cover_transition > 0.0
            || self.track_blur_pulse > 0.0
            || self.lyric_transitioning
            || self.lyric_countdown_visible()
            || self.xiaoyu.wants_high_refresh(!side_mode)
            || self.dragging_seek;
        // 环境动画（频谱跳动、小鱼呼吸、侧边歌词滚动）只需低频刷新即可肉眼平滑。
        let ambient_playing = (media.has_session
            && media.is_playing
            && (cfg.show_visualizer || (self.expanded && media.has_timeline())))
            || self.xiaoyu.is_visible()
            || side_scroll_active;

        // 完全静止：停掉帧定时器并把 GPU 资源延迟回收，回到 20ms 光标轮询省电。
        let canvas_shrink_due = self
            .canvas_shrink_eligible_at
            .is_some_and(|when| now >= when);
        if !self.dirty && !fast_animating && !ambient_playing && !canvas_shrink_due {
            self.set_frame_timer(0);
            self.current_fps = 0.0;
            self.trim_if_idle(gpu);
            return;
        }
        self.dirty = false;

        // Grow canvas generously when a super-long lyric exceeds current width, and only shrink
        // back after 15s of settled smaller width so SwapChain ResizeBuffers NEVER flashes mid-song!
        // 中文补充：超长歌词先把画布一次性放大并留 120dp 余量；缩回必须等 15s 冷却，
        // 否则频繁 ResizeBuffers 会在歌曲中途造成闪屏。
        let max_canvas_w = if side_mode {
            side_canvas_limit.max(SIDE_CANVAS_W)
        } else if has_active_lyric_slot {
            MAX_LYRIC_CANVAS_W_DIP
        } else {
            mon_w_dip
        };
        let needed_w = target_w.max(self.width_spring.value) + 28.0;
        let base_w = if side_mode {
            SIDE_CANVAS_W
        } else {
            MIN_CANVAS_W_DIP
        };
        if needed_w > self.canvas_w_dip && self.canvas_w_dip < max_canvas_w {
            let next_cw = (needed_w + 120.0).min(max_canvas_w);
            self.canvas_shrink_eligible_at = None;
            self.resize_surface(gpu, self.dpi, next_cw, self.canvas_h_dip);
        } else if !morph_active
            && !self.lyric_transitioning
            && !self.dragging_seek
            && self.canvas_w_dip > base_w
            && target_w <= base_w - 40.0
            && self.width_spring.value <= base_w - 40.0
        {
            // 塌缩到基准宽度：首次命中先登记冷却截止时间，到期后才真正缩小画布。
            match self.canvas_shrink_eligible_at {
                None => {
                    self.canvas_shrink_eligible_at =
                        Some(now + Duration::from_secs(CANVAS_SHRINK_COOLDOWN_SECS));
                }
                Some(deadline) if now >= deadline || !media.has_session => {
                    self.canvas_shrink_eligible_at = None;
                    self.resize_surface(gpu, self.dpi, base_w, self.canvas_h_dip);
                }
                _ => {}
            }
        } else {
            self.canvas_shrink_eligible_at = None;
        }

        if self.needs_gpu_recovery {
            return;
        }
        // Shared geometry for the renderer, input region and desktop backdrop.
        // 中文补充：以下几何量是渲染器、窗口区域与桌面背景采样的唯一来源，三者必须共用同一份数据。
        // Only cushion undershoot when shrinking from a larger width; NEVER teleport when growing!
        let w = if self.width_approaching_from_above {
            soften_undershoot(
                self.width_spring.value,
                target_w,
                if side_media_expanded { 1.5 } else { 5.0 },
            )
        } else {
            self.width_spring.value
        }
        .clamp(
            if side_mode { MINI_SIZE } else { 72.0 },
            if side_mode {
                (self.canvas_w_dip - 2.0).min((side_canvas_limit - 2.0).max(MINI_SIZE))
            } else {
                self.canvas_w_dip - 8.0
            },
        );
        // 侧边形态：高度至少保持基准单元，避免弹簧下冲时壳体被压扁。
        let h = if side_mode {
            // Keep the shell at least as tall as the base unit while its height settles.
            self.height_spring.value.max(MINI_SIZE)
        } else if media.has_session {
            soften_undershoot(self.height_spring.value, compact_height, 3.0)
        } else {
            self.height_spring.value
        }
        .clamp(18.0, self.canvas_h_dip - 18.0);
        let corner_r = self.radius_spring.value.clamp(
            if side_mode { MINI_RADIUS } else { 9.0 },
            (w * 0.5).min(h * 0.5),
        );
        let morph_t = clamp01(self.morph_spring.value);
        let scale = self.dpi / 96.0;
        // 侧边画布先把 DIP 尺寸对齐到整像素再回算，保证窗口区域与渲染像素严格一致。
        let canvas = if side_mode {
            (
                (self.canvas_w_dip * scale).round() / scale,
                (self.canvas_h_dip * scale).round() / scale,
            )
        } else {
            (self.canvas_w_dip, self.canvas_h_dip)
        };
        let pill = place_pill(cfg, canvas, w, h);
        // pixels：同一矩形换算到物理像素，供合成层背景与窗口区域使用。
        let pixels = Rect {
            x: pill.x * scale,
            y: pill.y * scale,
            w: w * scale,
            h: h * scale,
        };
        let side_shape = side.map(|side| SideShape {
            rect: pill,
            radius: corner_r,
            side,
        });
        // 侧边轮廓几何体：形状变化时才重建 Direct2D Geometry，并同步给合成层做圆角裁剪。
        if let Some(shape) = side_shape {
            if self
                .side_outline
                .as_ref()
                .is_none_or(|(previous, _)| *previous != shape)
            {
                self.side_outline = unsafe { self.dc.GetFactory() }
                    .and_then(|factory| shape.geometry(&factory))
                    .ok()
                    .map(|geometry| {
                        self.composition.set_side_outline(&geometry, scale);
                        (shape, geometry)
                    });
            }
        } else {
            self.side_outline = None;
            self.composition.clear_side_outline();
        }
        // 把最新胶囊矩形/圆角交给 DWM 合成层（blur 材质的背景采样依赖它）。
        self.composition.update_pill_backdrop(
            cfg.material,
            cfg.blur_strength,
            pixels.x,
            pixels.y,
            pixels.w,
            pixels.h,
            corner_r * scale,
        );
        self.sync_window_rgn(pill, corner_r, cfg.material, side);
        self.sync_capture_exclusion(cfg);
        // 液态玻璃需要"先采背景、再画前景"：这里临时解绑 D2D 目标，单独渲染到交换链，
        // 渲染完再绑回目标位图，供后续 D2D 前景绘制。
        let liquid_glass_prepass = if cfg.material == GlassMaterial::LiquidGlass {
            let _ = self
                .liquid_glass
                .poll_desktop_backdrop(gpu, self.hwnd, self.dpi, pill);
            let target_px = unsafe { self.target_bitmap.GetPixelSize() };
            unsafe { self.dc.SetTarget(None) };
            let drew = self.liquid_glass.render_to_swap_chain(
                gpu,
                &self.swap_chain,
                self.hwnd,
                target_px.width,
                target_px.height,
                self.dpi,
                pill,
                corner_r,
                LiquidGlassStyle::from_config(cfg),
            );
            unsafe { self.dc.SetTarget(&self.target_bitmap) };
            drew
        } else {
            if self.liquid_glass.is_active() {
                self.liquid_glass.release_resources();
                gpu.trim_gpu_memory();
            }
            false
        };

        // 歌词渲染状态：把当前/旧槽位、弹簧进度与倒计时打包成渲染器可直接消费的视图。
        let lyric_render = LyricRenderState {
            current: self.lyric_current.as_content(),
            outgoing: self.lyric_outgoing.as_content(),
            transitioning: self.lyric_transitioning,
            spring_value: self.lyric_slide_spring.value,
            elapsed_secs: self.lyric_elapsed,
            transition_mode: effective_transition,
            countdown_remaining: self.lyric_countdown_remaining,
            horizontal_offset: side_lyric_offset,
        };

        // 小鱼帧只在"无媒体、无 Toast、小鱼可见"时生成；几何随 morph_t 与胶囊矩形一起变形。
        let xiaoyu_frame = if !media.has_session
            && self.active_toast.is_none()
            && self.xiaoyu.is_visible()
        {
            Some(
                self.xiaoyu
                    .frame_for_unified_morph(pill.x, pill.y, pill.w, pill.h, morph_t, side.map(|s| (MINI_SIZE, s == Side::Right))),
            )
        } else {
            None
        };

        // 2. Render Direct2D GPU foreground + real WASAPI spectrum + blur morph transitions
        // 中文补充：单次调用完成前景绘制——胶囊几何、封面过渡、频谱、歌词、小鱼、Toast、
        // 分页位移/透明度/模糊，全部由前面汇总好的状态驱动。
        self.renderer.render(
            gpu,
            &self.dc,
            &self.target_bitmap,
            if side_mode {
                self.composition.clips_side_outline()
            } else {
                self.composition.clips_pill()
            },
            cfg,
            displayed_media,
            spectrum_levels,
            pill,
            corner_r,
            morph_t,
            compact_width,
            self.cover_transition,
            self.track_blur_pulse,
            allow_blur,
            self.hover_target,
            self.pressed_target,
            self.seek_preview,
            self.active_toast.as_ref(),
            self.pager.slide_spring.value,
            self.pager.opacity,
            self.pager.blur_pulse,
            lyric_render,
            xiaoyu_frame.as_ref(),
            expanded_width,
            side_shape,
            self.side_outline.as_ref().map(|(_, geometry)| geometry),
            liquid_glass_prepass,
        );

        // Non-blocking Present(0, 0) for CreateSwapChainForComposition:
        // DWM composites the surface on hardware VSync, and main() paces continuous animation
        // with DwmFlush(). This guarantees wndproc / mouse / settings NEVER stall on Present!
        // 中文补充：Present(0,0) 不阻塞，由 DWM 在硬件 VSync 上合成；主循环用 DwmFlush 控节奏，
        // 因此窗口过程/鼠标消息/设置界面永远不会被 Present 卡住。
        let present_hr = unsafe { self.swap_chain.Present(0, DXGI_PRESENT(0)) };
        self.trim_after = Some(now + Duration::from_secs(8));

        // 设备丢失（驱动更新/休眠唤醒）无法在本帧恢复：标记并停表，交给上层重建。
        if present_hr == DXGI_ERROR_DEVICE_REMOVED || present_hr == DXGI_ERROR_DEVICE_RESET {
            logger::error(
                "GFX",
                &format!(
                    "DXGI device lost in Present: 0x{:08X}; scheduling GPU recovery",
                    present_hr.0 as u32
                ),
            );
            self.needs_gpu_recovery = true;
            self.set_frame_timer(0);
            return;
        }

        // Update FPS meter
        // 以 1 秒为窗口统计实时帧率，并在启动 3 秒后打印一次基准日志。
        self.fps_frames += 1;
        let win_elapsed = self.fps_window_start.elapsed().as_secs_f32();
        if win_elapsed >= 1.0 {
            self.current_fps = (self.fps_frames as f32) / win_elapsed;
            self.fps_frames = 0;
            self.fps_window_start = Instant::now();
            if !self.fps_logged && self.created_at.elapsed().as_secs() >= 3 {
                self.fps_logged = true;
                logger::info(
                    "PERF",
                    &format!(
                        "Live render={:.1} FPS (perf_mode={}) | WASAPI 5-bands=[{:.2}, {:.2}, {:.2}, {:.2}, {:.2}]",
                        self.current_fps,
                        cfg.performance_mode,
                        spectrum_levels[0],
                        spectrum_levels[1],
                        spectrum_levels[2],
                        spectrum_levels[3],
                        spectrum_levels[4]
                    ),
                );
            }
        }

        // 帧定时器节流：性能模式下动画期间 33ms（约 30FPS），普通模式下仅环境动画用 16ms，
        // 其余情形置 0（停表），由主循环按需唤醒或退回光标轮询驱动。
        let timer_ms = match (cfg.performance_mode, fast_animating, ambient_playing) {
            (true, true, _) | (true, _, true) => 33,
            (false, false, true) => 16,
            _ => 0,
        };
        self.set_frame_timer(timer_ms);
    }

    /// 空闲一段时间后让 GPU 回收缓存（trim_after 由每次 Present 刷新为 +8s）。
    fn trim_if_idle(&mut self, gpu: &GpuContext) {
        if self.trim_after.is_some_and(|deadline| Instant::now() >= deadline) {
            self.trim_after = None;
            gpu.trim_gpu_memory();
        }
    }
}

/// 释放顺序：先销毁 HWND（隐式撤销窗口区域与定时器），D2D/DXGI 对象随后由各字段自身的
/// `Drop` 释放；此处不手动置空，避免与合成层析构顺序冲突。
impl Drop for IslandWindow {
    /// 销毁窗口并连带清理关联的定时器、窗口区域与合成视觉。
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

/// Retains a visible rebound while keeping compact content within its available insets.
/// 中文补充：把弹簧的负向过冲按双曲函数压缩，保留肉眼可见的回弹手感，
/// 又保证内容不会越过预留内边距。`room` 越大允许的回弹越接近线性。
pub(super) fn soften_undershoot(value: f32, rest: f32, room: f32) -> f32 {
    let distance = (rest - value).max(0.0);
    if distance == 0.0 {
        return value;
    }
    rest - distance / (1.0 + distance / room)
}

/// 窗口区域相对胶囊的额外外扩量（DIP）。
///
/// 传统 Acrylic 材质会绘制整块区域，必须保持贴合；其余材质给 0.5dp 容差，
/// 避免分数像素下圆角抗锯齿被硬裁剪。
fn region_padding(composition: &IslandCompositionSurface, material: GlassMaterial) -> f32 {
    if material == GlassMaterial::Acrylic && composition.uses_hwnd_acrylic() {
        // The legacy HWND material paints the entire region, so keep its envelope tight.
        0.0
    } else {
        0.5
    }
}

/// 把 DIP 布局换算成物理像素的窗口区域；侧边模式下额外拼上凹形圆角（SEAM_FILLET）。
///
/// - `pill`：DIP 胶囊矩形；`radius`：DIP 圆角；`scale`：DPI/96；
/// - `padding`：外扩容差；`side`：停靠侧，None 表示顶部/底部标准胶囊。
fn pixel_region(
    pill: Rect,
    radius: f32,
    scale: f32,
    padding: f32,
    side: Option<Side>,
) -> PillRegion {
    let pixels = Rect {
        x: pill.x * scale,
        y: pill.y * scale,
        w: pill.w * scale,
        h: pill.h * scale,
    };
    let region = PillRegion::new(pixels, radius * scale, padding);
    if let Some(side) = side {
        let seam = if side == Side::Left {
            pixels.x
        } else {
            pixels.x + pixels.w
        };
        region.with_side(side, SEAM_FILLET * scale, seam)
    } else {
        region
    }
}

/// 调用 `SetWindowRgn` 应用区域，成功返回 true。
///
/// 失败时必须自行 `DeleteObject` 释放区域句柄；成功后句柄归系统所有，不能再删。
/// `buffer` 由调用方复用，避免每帧重新分配 RECT 列表。
fn apply_window_region(
    hwnd: HWND,
    outline: PillRegion,
    buffer: &mut Vec<RECT>,
    redraw: bool,
) -> bool {
    let region = outline.create(buffer);
    if region.is_invalid() {
        return false;
    }
    unsafe {
        if SetWindowRgn(hwnd, region, redraw) != 0 {
            return true;
        }
        let _ = DeleteObject(region);
    }
    false
}

/// 查询系统是否允许"客户端区域动画"（无障碍/省电设置会关闭它），失败时按开启处理。
fn system_animation_enabled() -> bool {
    let mut enabled = BOOL(1);
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_GETCLIENTAREAANIMATION,
            0,
            Some((&mut enabled as *mut BOOL).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        );
    }
    enabled.as_bool()
}

/// 计算生效 DPI：自动缩放时跟随系统（下限 96），否则用配置的手动百分比。
fn effective_dpi(system_dpi: f32, cfg: &AppConfig) -> f32 {
    if cfg.auto_scale {
        system_dpi.max(96.0)
    } else {
        96.0 * (cfg.manual_scale_percent as f32 / 100.0)
    }
}

/// 空闲态胶囊尺寸 `(宽, 高, 圆角)`（DIP），按停靠侧与空闲内容（空白/时间/小雨）区分。
fn idle_pill_dimensions(cfg: &AppConfig) -> (f32, f32, f32) {
    if cfg.island_position.is_side() {
        return (MINI_SIZE, MINI_SIZE, MINI_RADIUS);
    }
    // Apple iOS Dynamic Island resting pill ratio is 126:37 (~3.41:1), scaled sleekly for desktop (26dp height)
    if cfg.idle_content == IdleContent::Xiaoyu {
        return (
            XIAOYU_COMPACT_REST_W,
            XIAOYU_COMPACT_H,
            XIAOYU_COMPACT_H * 0.5,
        );
    }
    let h = 26.0;
    let r = h * 0.5;
    let w = match cfg.idle_content {
        IdleContent::Blank => 90.0, // ~3.46:1 authentic iOS cutout proportion
        IdleContent::Time => {
            if cfg.use_24h_time {
                120.0 // e.g. "12月2日 00:42" (-34px vs old 154px)
            } else {
                134.0 // e.g. "12月2日 12:42 AM" (-20px vs old 154px)
            }
        }
        IdleContent::Xiaoyu => XIAOYU_COMPACT_REST_W,
    };
    (w, h, r)
}

/// 当前时刻的"分钟戳"（小时*60+分钟），用于低成本检测分钟跳变而无需每帧比较时间字符串。
fn current_minute_stamp() -> u16 {
    let st = unsafe { GetLocalTime() };
    st.wHour * 60 + st.wMinute
}

/// 各停靠位置对应的画布尺寸（DIP）：左右用侧边竖条画布，顶部/底部用横向画布。
fn canvas_dimensions(position: IslandPosition) -> (f32, f32) {
    if position.is_side() {
        (SIDE_CANVAS_W, SIDE_CANVAS_H)
    } else {
        (MIN_CANVAS_W_DIP, CANVAS_H_DIP)
    }
}

/// 在画布内计算胶囊矩形位置：顶部/底部水平居中，左右沿边缘垂直居中。
///
/// `canvas` 为画布尺寸、`w`/`h` 为胶囊尺寸，全部为 DIP；偏移量做了最小值钳制，
/// 防止窗口超出屏幕边缘。
fn place_pill(cfg: &AppConfig, (canvas_w, canvas_h): (f32, f32), w: f32, h: f32) -> Rect {
    let (x, y) = match cfg.island_position {
        IslandPosition::Top => ((canvas_w - w) * 0.5, cfg.top_offset.max(4.0)),
        IslandPosition::Bottom => (
            (canvas_w - w) * 0.5,
            (canvas_h - cfg.bottom_offset.max(4.0) - h).max(4.0),
        ),
        IslandPosition::Left => (0.0, (canvas_h - h) * 0.5),
        IslandPosition::Right => (canvas_w - w, (canvas_h - h) * 0.5),
    };
    Rect { x, y, w, h }
}

/// 主屏边界：`screen` 为完整屏幕矩形，`work` 为扣除任务栏后的工作区。
struct MonitorBounds {
    screen: RECT,
    work: RECT,
}

/// 主屏几何辅助方法：宽度与各停靠位置的窗口左上角坐标。
impl MonitorBounds {
    /// 屏幕总宽度（像素）。
    fn width(&self) -> i32 {
        self.screen.right - self.screen.left
    }

    /// 计算窗口左上角坐标：顶部/底部水平居中（底部贴工作区下沿），左右垂直居中于工作区。
    fn anchor(&self, position: IslandPosition, width: i32, height: i32) -> (i32, i32) {
        let centered_x = self.screen.left + (self.width() - width) / 2;
        let middle_y = self.work.top + (self.work.bottom - self.work.top - height) / 2;
        match position {
            IslandPosition::Top => (centered_x, self.screen.top),
            IslandPosition::Bottom => (centered_x, self.work.bottom - height),
            IslandPosition::Left => (self.screen.left, middle_y),
            IslandPosition::Right => (self.screen.right - width, middle_y),
        }
    }
}

/// 取主显示器边界；查询失败时退化为 1920x1080 / 1920x1040 的安全默认值。
fn primary_monitor_bounds() -> MonitorBounds {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut info).as_bool() {
            return MonitorBounds {
                screen: info.rcMonitor,
                work: info.rcWork,
            };
        }
    }
    MonitorBounds {
        screen: RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        },
        work: RECT {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1040,
        },
    }
}


/// 分页状态机回归测试：验证换源冻结、慢 SMTC 等待、性能模式禁用模糊、取消复位等约束。
#[cfg(test)]
mod pager_tests {
    use super::*;

    /// 构造测试用媒体快照（固定为有会话且在播放）。
    fn mock_media(app_id: &str, title: &str) -> MediaSnapshot {
        MediaSnapshot {
            has_session: true,
            is_playing: true,
            title: title.into(),
            app_id: app_id.into(),
            source_app: app_id.into(),
            ..MediaSnapshot::default()
        }
    }

    /// 换源前绝不提前显示新会话：WindUp/Exit 期间必须保持旧快照。
    #[test]
    fn pager_never_flashes_new_session_before_invisible_handoff() {
        let mut pager = SessionPager::new(290.0, 0.34);
        let sess_a = mock_media("cloudmusic.exe", "Song A");
        let sess_b = mock_media("msedge.exe", "Video B");

        pager.start(1, &sess_a);
        assert_eq!(pager.phase, PagePhase::WindUp);

        // Even though SMTC already returned sess_b on frame 1 (16ms),
        // displayed_media MUST stay frozen on sess_a during WindUp and Exit!
        for _ in 0..3 {
            assert!(pager.update(0.016, &sess_b, true));
            assert_eq!(pager.displayed_media(&sess_b).app_id, "cloudmusic.exe");
            assert!(pager.slide_spring.value >= 0.0); // reverse pull right (+x)
            assert_eq!(pager.opacity, 1.0);
        }

        // Advance through Exit: still frozen on sess_a until opacity reaches 0.0
        let mut saw_exit = false;
        let mut saw_zero_handoff = false;
        for _ in 0..20 {
            pager.update(0.010, &sess_b, true);
            match pager.phase {
                PagePhase::Exit => {
                    saw_exit = true;
                    assert_eq!(pager.displayed_media(&sess_b).app_id, "cloudmusic.exe");
                }
                PagePhase::WaitSwap => {
                    saw_zero_handoff = true;
                    assert_eq!(pager.opacity, 0.0);
                }
                PagePhase::Enter => {
                    assert_eq!(pager.displayed_media(&sess_b).app_id, "msedge.exe");
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_exit, "should pass through Exit phase");
        assert!(saw_zero_handoff, "should hand off at opacity == 0.0");

        // Settle Enter spring cleanly to Idle
        for _ in 0..120 {
            if !pager.update(0.016, &sess_b, true) {
                break;
            }
        }
        assert_eq!(pager.phase, PagePhase::Idle);
        assert!(pager.outgoing.is_none());
        assert_eq!(pager.opacity, 1.0);
        assert_eq!(pager.slide_spring.value, 0.0);
    }

    /// SMTC 更新慢于动画时，应在 WaitSwap 中保持透明等待，收到新源后再弹入。
    #[test]
    fn pager_waits_invisibly_for_slow_smtc_then_enters() {
        let mut pager = SessionPager::new(290.0, 0.34);
        let sess_a = mock_media("cloudmusic.exe", "Song A");
        let sess_b = mock_media("spotify.exe", "Song B");

        pager.start(-1, &sess_a);
        // Advance through WindUp + Exit while SMTC still reports sess_a
        for _ in 0..20 {
            pager.update(0.010, &sess_a, true);
            if pager.phase == PagePhase::WaitSwap {
                break;
            }
        }
        assert_eq!(pager.phase, PagePhase::WaitSwap);
        assert_eq!(pager.opacity, 0.0);

        // Still waiting 30ms later while SMTC hasn't updated yet -> stays invisible
        pager.update(0.030, &sess_a, true);
        assert_eq!(pager.phase, PagePhase::WaitSwap);
        assert_eq!(pager.opacity, 0.0);

        // Now sess_b arrives -> immediately enters from left (-42px)
        pager.update(0.010, &sess_b, true);
        assert_eq!(pager.phase, PagePhase::Enter);
        assert_eq!(pager.displayed_media(&sess_b).app_id, "spotify.exe");
        assert!(pager.slide_spring.value < 0.0);
    }

    /// 性能模式（allow_blur=false）下全程 blur_pulse 必须恒为 0。
    #[test]
    fn pager_disables_blur_in_performance_mode() {
        let mut pager = SessionPager::new(290.0, 0.34);
        let sess_a = mock_media("a.exe", "A");
        let sess_b = mock_media("b.exe", "B");
        pager.start(1, &sess_a);
        for _ in 0..150 {
            let active = pager.update(0.016, &sess_b, false);
            assert_eq!(pager.blur_pulse, 0.0);
            if !active {
                break;
            }
        }
        assert_eq!(pager.phase, PagePhase::Idle);
    }

    /// cancel 必须立即回到 Idle 并丢弃冻结快照，不留残影。
    #[test]
    fn pager_cancel_clears_frozen_snapshot_immediately() {
        let mut pager = SessionPager::new(290.0, 0.34);
        let sess_a = mock_media("a.exe", "A");
        pager.start(1, &sess_a);
        pager.update(0.020, &sess_a, true);
        pager.cancel();
        assert_eq!(pager.phase, PagePhase::Idle);
        assert!(pager.outgoing.is_none());
        assert_eq!(pager.opacity, 1.0);
        assert_eq!(pager.slide_spring.value, 0.0);
        assert_eq!(pager.blur_pulse, 0.0);
    }

    /// 展开桥与光标位移阈值共同防止"展开-收起"抖动。
    #[test]
    fn hover_bridge_and_cursor_movement_helpers_prevent_wing_oscillation() {
        let compact_wing = RECT {
            left: 740,
            top: 8,
            right: 1180,
            bottom: 36,
        };
        // Stationary cursor on right wing stays inside bridge (with 3px pad)
        assert!(point_in_screen_rect(1170, 20, compact_wing, 3));
        // Moving down below the compact wing exits the bridge cleanly
        assert!(!point_in_screen_rect(1170, 50, compact_wing, 3));
        // Micro-jitter <= 3px does not clear collapse anchor, deliberate move >= 4px does
        assert!(!cursor_moved_beyond((1170, 20), (1172, 21), 4));
        assert!(cursor_moved_beyond((1170, 20), (1174, 20), 4));
    }
}

/// 判断屏幕坐标点是否落在矩形（含 `pad` 外扩容差）内。
#[inline]
fn point_in_screen_rect(x: i32, y: i32, r: RECT, pad: i32) -> bool {
    x >= r.left - pad && x <= r.right + pad && y >= r.top - pad && y <= r.bottom + pad
}

/// 光标相对锚点任一轴向位移达到阈值即视为"移动过"；用于过滤像素级抖动。
#[inline]
fn cursor_moved_beyond(a: (i32, i32), b: (i32, i32), threshold_px: i32) -> bool {
    (b.0 - a.0).abs() >= threshold_px || (b.1 - a.1).abs() >= threshold_px
}
