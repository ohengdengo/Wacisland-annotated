//! 岛屿（灵动岛）的 Direct2D 绘制层。
//!
//! 设计要点：
//! - 渲染器只负责“画”，不持有窗口、也不驱动动画时钟；几何、媒体快照、歌词状态、
//!   悬停/按压目标全部由调用方逐帧传入，因此它可以被无状态地重复调用。
//! - 内部只缓存可复用的 GPU 资源（文本格式、画刷、模糊 effect、离屏位图）与测量结果，
//!   且都按内容 key 失效，避免每帧重建。
//! - 所有坐标均为 DIP；物理像素 = DIP * dpi / 96，只在分配离屏位图和计算描边宽度时换算。
//!
//! 数据流：`IslandLayout` 产出命中矩形 → 各 `draw_*` 子过程绘制 → `HitTarget` 回传交互层。
use std::time::Instant;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_BORDER_MODE_HARD, D2D1_BORDER_MODE_SOFT, D2D1_COMPOSITE_MODE_SOURCE_OVER,
    D2D1_GRADIENT_STOP, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1Brush, ID2D1DeviceContext5, ID2D1Effect, ID2D1Geometry, ID2D1RadialGradientBrush,
    ID2D1RenderTarget, ID2D1SolidColorBrush, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_DRAW_TEXT_OPTIONS_NO_SNAP, D2D1_ELLIPSE,
    D2D1_EXTEND_MODE_CLAMP, D2D1_GAMMA_2_2,
    D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED, D2D1_GAUSSIANBLUR_OPTIMIZATION_SPEED,
    D2D1_GAUSSIANBLUR_PROP_BORDER_MODE,
    D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION, D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION,
    D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1,
    D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_CLUSTER_METRICS, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
    DWRITE_TEXT_ALIGNMENT_TRAILING,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

use crate::audio::SPECTRUM_BANDS;
use crate::config::{AppConfig, GlassMaterial, IdleContent, LyricTransition};
use crate::gfx::svg::{IconKind, SvgIconCache};
use crate::gfx::{rgba, GpuContext};
use crate::physics::{clamp01, lerp, smoothstep};
use crate::smtc::MediaSnapshot;
use crate::toast::ToastNotification;
use crate::xiaoyu::{XiaoyuChatWave, XiaoyuFrame, XiaoyuRenderer};

use super::side::{Side, SideShape, MINI_MEDIA_H, MINI_SIZE};
use super::COMPACT_PILL_H;

// ---------------------------------------------------------------------------
// 尺寸常量：单位一律为 DIP，绘制时由 dpi 换算为物理像素。
// ---------------------------------------------------------------------------
/// 紧凑歌词画布的最小宽度，保证「封面 + 标题 + 可视化条」不被挤压。
pub const MIN_CANVAS_W_DIP: f32 = 680.0;
/// 歌词画布宽度上限，防止超长歌词把交换链撑爆。
pub const MAX_LYRIC_CANVAS_W_DIP: f32 = 4096.0;
/// 画布固定高度，胶囊在其中垂直居中。
pub const CANVAS_H_DIP: f32 = 224.0;
/// KTV 三点倒计时占用的内容宽度。
pub const LYRIC_COUNTDOWN_CONTENT_W: f32 = 38.0;
/// 歌词轨与左侧封面之间的间隙。
pub const LYRIC_GAP_LEFT: f32 = 5.5;
/// 歌词轨与右侧可视化条之间的间隙。
pub const LYRIC_GAP_RIGHT_VIZ: f32 = 6.0;
/// 无可视化条时，歌词轨到右边缘的间隙。
pub const LYRIC_GAP_RIGHT_PLAIN: f32 = 8.5;
/// Visual optical-center compensation for Microsoft YaHei UI CJK/Latin metrics inside 28dp pill.
const LYRIC_TEXT_OPTICAL_Y_OFFSET: f32 = -0.85;
/// 没有封面取色时的默认强调色（RGB，0..1）。
const NEUTRAL_ACCENT: [f32; 3] = [0.34, 0.74, 1.0];
/// 歌词模糊离屏位图左右各留的余量，避免高斯模糊在边缘被硬裁。
const LYRIC_BLUR_PAD_X: f32 = 10.0;
/// 歌词模糊通道的高度，与紧凑胶囊等高。
const LYRIC_BLUR_LANE_H: f32 = COMPACT_PILL_H;
/// 紧凑态封面缩略图边长。
const COMPACT_ART_SIZE: f32 = 18.0;
/// 紧凑态封面圆角半径。
const COMPACT_ART_RADIUS: f32 = 6.5;
/// 紧凑态可视化条宽度。
const COMPACT_VIZ_W: f32 = 19.0;
/// 紧凑态可视化条高度。
const COMPACT_VIZ_H: f32 = 12.0;
/// 侧边（贴屏）形态的内容内边距。
const SIDE_ITEM_INSET: f32 = 12.0;
/// 侧边形态单行高度；封面行与控件行各占一半。
const SIDE_ROW_H: f32 = MINI_MEDIA_H * 0.5;
/// 侧边形态单个传输按钮宽度。
const SIDE_BUTTON_W: f32 = 24.0;
/// 侧边形态按钮组总宽：设置 + 上一首 + 播放 + 下一首。
const SIDE_BUTTON_GROUP_W: f32 = 4.0 * SIDE_BUTTON_W;
/// 侧边形态进度条两端时间文本占位宽度。
const SIDE_TIME_LANE: f32 = 40.0;
/// 侧边形态无歌曲进度时，左侧提示文本的占位宽度。
const SIDE_NO_TIMELINE_LANE: f32 = 65.0;
/// 侧边媒体形态最小宽度：左右内边距 + 时间轨 + 按钮组 + 余量。
const SIDE_MEDIA_MIN_W: f32 =
    2.0 * (SIDE_ITEM_INSET + SIDE_TIME_LANE) + SIDE_BUTTON_GROUP_W + 40.0;
/// 歌词滑动切换的位移距离。
const LYRIC_SLIDE_DISTANCE: f32 = 13.0;
/// 滑动 + 模糊模式下歌词高斯模糊的峰值 sigma。
const LYRIC_SLIDE_BLUR_SIGMA: f32 = 3.2;
/// 纯模糊模式（Blur）下歌词高斯模糊的峰值 sigma。
const LYRIC_PURE_BLUR_SIGMA: f32 = 3.6;
/// 逐字符波浪切换的位移距离。
const WAVE_SLIDE_DISTANCE: f32 = 13.5;
/// 逐字符波浪切换的模糊 sigma。
const WAVE_BLUR_SIGMA: f32 = 3.0;
/// 波浪入场前的统一延迟，让离场先启动，形成接力感。
const WAVE_INCOMING_LEAD_SECS: f32 = 0.055;
/// 离场逐字符错峰间隔。
const WAVE_OUT_PER_CHAR_SECS: f32 = 0.015;
/// 离场错峰总时长上限。
const WAVE_OUT_MAX_SPREAD_SECS: f32 = 0.18;
/// 入场逐字符错峰间隔。
const WAVE_IN_PER_CHAR_SECS: f32 = 0.018;
/// 入场错峰总时长上限。
const WAVE_IN_MAX_SPREAD_SECS: f32 = 0.24;

/// 波浪歌词中的一个字符簇：以 UTF-16 下标定位，附带 DirectWrite 排版的横向偏移与宽度。
#[derive(Debug, Clone, Copy)]
struct WaveCluster {
    utf16_start: usize,
    utf16_end: usize,
    x_offset: f32,
    width: f32,
}

/// 一行波浪歌词的排版缓存；仅当文本变化时才重新向 DirectWrite 取簇度量。
#[derive(Debug, Default)]
struct CachedWaveLayout {
    text: String,
    wide: Vec<u16>,
    clusters: Vec<WaveCluster>,
    total_width: f32,
}

/// 维护上述缓存：文本未变则直接复用，避免每帧排版与分配。
impl CachedWaveLayout {
    /// 文本变化时重新取簇度量；不变则立即返回（每帧都会调用，必须廉价）。
    fn sync(&mut self, gpu: &GpuContext, fmt_leading: &IDWriteTextFormat, text: &str) {
        if self.text == text {
            return;
        }
        self.text.clear();
        self.text.push_str(text);
        self.wide.clear();
        self.wide.extend(text.encode_utf16());
        self.clusters.clear();
        self.total_width = 0.0;
        if self.wide.is_empty() {
            return;
        }
        unsafe {
            let Ok(layout) =
                gpu.dwrite_factory
                    .CreateTextLayout(&self.wide, fmt_leading, 20000.0, 28.0)
            else {
                return;
            };
            let mut metrics =
                windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
            if layout.GetMetrics(&mut metrics).is_ok() {
                self.total_width = metrics.widthIncludingTrailingWhitespace;
            }
            let mut count = 0u32;
            let _ = layout.GetClusterMetrics(None, &mut count);
            if count == 0 {
                return;
            }
            let mut raw = vec![DWRITE_CLUSTER_METRICS::default(); count as usize];
            if layout.GetClusterMetrics(Some(&mut raw), &mut count).is_ok() {
                let mut x = 0.0_f32;
                let mut u16_pos = 0usize;
                for c in raw.into_iter().take(count as usize) {
                    let len = c.length as usize;
                    let end = (u16_pos + len).min(self.wide.len());
                    if end > u16_pos {
                        self.clusters.push(WaveCluster {
                            utf16_start: u16_pos,
                            utf16_end: end,
                            x_offset: x,
                            width: c.width,
                        });
                    }
                    x += c.width;
                    u16_pos = end;
                }
                if self.total_width <= 0.0 {
                    self.total_width = x;
                }
            }
        }
    }
}

/// Exact closed-form unit damped harmonic spring response (0 -> 1) at time `t >= 0`.
/// Gives every staggered character genuine nonlinear spring physics with zero per-char state.
fn eval_unit_spring(t: f32, stiffness: f32, bounce: f32) -> f32 {
    if t <= 0.0 {
        return 0.0;
    }
    let freq = stiffness.sqrt();
    let damping_ratio = (1.0 - bounce).clamp(0.01, 1.0);
    let decay = freq * damping_ratio;
    let osc = freq * (1.0 - damping_ratio * damping_ratio).sqrt();
    let env = (-decay * t).exp();
    let (s, c) = if osc > 1e-4 {
        let (sin, cos) = (osc * t).sin_cos();
        (sin / osc, cos)
    } else {
        (t, 1.0)
    };
    1.0 - env * (c + decay * s)
}

/// 逐字符错峰间隔：按字符数摊薄总错峰时长，并受单字符间隔上限约束。
#[inline]
fn wave_stagger_secs(count: usize, max_spread: f32, per_char: f32) -> f32 {
    if count <= 1 {
        0.0
    } else {
        (max_spread / (count - 1) as f32).min(per_char)
    }
}

/// Computes exact completion duration for `SlideWave` so the last character's spring fully settles.
pub fn wave_transition_duration_secs(out_chars: usize, in_chars: usize) -> f32 {
    let out_spread = if out_chars > 1 {
        wave_stagger_secs(out_chars, WAVE_OUT_MAX_SPREAD_SECS, WAVE_OUT_PER_CHAR_SECS)
            * (out_chars - 1) as f32
    } else {
        0.0
    };
    let in_spread = if in_chars > 1 {
        wave_stagger_secs(in_chars, WAVE_IN_MAX_SPREAD_SECS, WAVE_IN_PER_CHAR_SECS)
            * (in_chars - 1) as f32
    } else {
        0.0
    };
    (WAVE_INCOMING_LEAD_SECS + in_spread + 0.45).max(out_spread + 0.24)
}

/// 波浪切换的三种绘制通路：整体直绘、仅清晰部分、仅模糊部分。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaveBlurPass {
    /// Draw full alpha directly (used by `SlideWave`).
    All,
    /// Draw crisp portion `(1 - blur_weight)` directly on main target (used by `SlideWaveBlur`).
    CrispOnly,
    /// Draw soft blurred portion `blur_weight` into offscreen blur bitmap (used by `SlideWaveBlur`).
    BlurOnly,
}

/// Fast O(1) check whether any character/dot in a wave pass currently has non-zero blur weight,
/// avoiding wasted offscreen render-target switches & GPU blur dispatches on fully crisp/invisible frames.
fn wave_has_any_blur(elapsed: f32, count: usize, is_outgoing: bool) -> bool {
    if count == 0 {
        return false;
    }
    if is_outgoing {
        let spread = if count > 1 {
            wave_stagger_secs(count, WAVE_OUT_MAX_SPREAD_SECS, WAVE_OUT_PER_CHAR_SECS)
                * (count - 1) as f32
        } else {
            0.0
        };
        elapsed > 0.015 && elapsed < spread + 0.205
    } else {
        let spread = if count > 1 {
            wave_stagger_secs(count, WAVE_IN_MAX_SPREAD_SECS, WAVE_IN_PER_CHAR_SECS)
                * (count - 1) as f32
        } else {
            0.0
        };
        elapsed > WAVE_INCOMING_LEAD_SECS && elapsed < WAVE_INCOMING_LEAD_SECS + spread + 0.245
    }
}

/// Returns `(dy, alpha, blur_weight)` for outgoing character `idx` in `SlideWave` / `SlideWaveBlur`.
fn wave_char_outgoing(elapsed: f32, idx: usize, count: usize) -> (f32, f32, f32) {
    let stagger = wave_stagger_secs(count, WAVE_OUT_MAX_SPREAD_SECS, WAVE_OUT_PER_CHAR_SECS);
    let u = (elapsed - idx as f32 * stagger).max(0.0);
    if u <= 0.0 {
        return (0.0, 1.0, 0.0);
    }
    let p = clamp01(u / 0.21);
    let curve = p * p * (3.0 - 2.0 * p);
    let dy = -WAVE_SLIDE_DISTANCE * curve;
    let alpha = 1.0 - smoothstep(0.03, 0.20, u);
    let blur_w = smoothstep(0.015, 0.10, u);
    (dy, alpha, blur_w)
}

/// Returns `(dy, alpha, blur_weight)` for incoming character `idx` in `SlideWave` / `SlideWaveBlur`.
fn wave_char_incoming(elapsed: f32, idx: usize, count: usize) -> (f32, f32, f32) {
    let stagger = wave_stagger_secs(count, WAVE_IN_MAX_SPREAD_SECS, WAVE_IN_PER_CHAR_SECS);
    let u = elapsed - (WAVE_INCOMING_LEAD_SECS + idx as f32 * stagger);
    if u <= 0.0 {
        return (WAVE_SLIDE_DISTANCE, 0.0, 1.0);
    }
    let spring = eval_unit_spring(u, 260.0, 0.0);
    let dy = WAVE_SLIDE_DISTANCE * (1.0 - spring);
    let alpha = smoothstep(0.0, 0.13, u);
    let blur_w = 1.0 - smoothstep(0.07, 0.24, u);
    (dy, alpha, blur_w)
}

/// 单行歌词槽的内容“意图”：空、一段文本、或 KTV 倒计时。
///
/// 只描述“要画什么”，不含颜色/位置；具体几何与透明度由绘制函数结合布局与动画状态决定，
/// 因此同一个值既可用于主目标直绘，也可用于离屏模糊位图，两条通路行为一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LyricContent<'a> {
    Empty,
    Text(&'a str),
    Countdown,
}

/// 内容槽判空；绘制前常用它提前跳过整段工作。
impl LyricContent<'_> {
    /// 判断是否为空槽（`Empty`）。
    pub fn is_empty(self) -> bool {
        matches!(self, Self::Empty)
    }
}

/// 一帧歌词动画的全部输入：当前槽、离场槽、弹簧进度、过渡方式与剩余倒计时。
///
/// 由上层（island 主循环）生成并逐帧传入，渲染层只读，不修改其中的时间线。
#[derive(Debug, Clone, Copy)]
pub struct LyricRenderState<'a> {
    pub current: LyricContent<'a>,
    pub outgoing: LyricContent<'a>,
    pub transitioning: bool,
    /// Nonlinear damped spring value (starts at 0.0, springs organically to 1.0).
    pub spring_value: f32,
    /// Monotonic transition elapsed seconds (for strictly non-reversing opacity & blur).
    pub elapsed_secs: f32,
    pub transition_mode: LyricTransition,
    /// Countdown remaining seconds in `(0.0, COUNTDOWN_WINDOW_SECS]` when showing KTV dots.
    pub countdown_remaining: f32,
    pub horizontal_offset: f32,
}

/// 静止态默认值：无过渡、弹簧已收敛到 1.0，保证首帧不会出现“入场动画”。
impl Default for LyricRenderState<'_> {
    /// 构造无过渡、已收敛的静止状态。
    fn default() -> Self {
        Self {
            current: LyricContent::Empty,
            outgoing: LyricContent::Empty,
            transitioning: false,
            spring_value: 1.0,
            elapsed_secs: 1.0,
            transition_mode: LyricTransition::SlideBlur,
            countdown_remaining: 0.0,
            horizontal_offset: 0.0,
        }
    }
}

/// 单个歌词图层的运动学结果：纵向位移、透明度、模糊 sigma。
#[derive(Debug, Clone, Copy)]
struct LyricLayerKinematics {
    dy: f32,
    alpha: f32,
    blur_sigma: f32,
}

/// 根据过渡模式与弹簧值，分别算出「离场层」和「入场层」的运动学参数。
fn lyric_transition_kinematics(
    spring_val: f32,
    elapsed: f32,
    mode: LyricTransition,
    allow_blur: bool,
) -> (LyricLayerKinematics, LyricLayerKinematics) {
    let t = elapsed.max(0.0);
    let use_slide = matches!(mode, LyricTransition::SlideBlur | LyricTransition::Slide);
    let use_blur = allow_blur && matches!(mode, LyricTransition::SlideBlur | LyricTransition::Blur);

    // Outgoing glides upward along a crisp nonlinear exponential curve (never reverses).
    let out_dy = if use_slide {
        -LYRIC_SLIDE_DISTANCE * (1.0 - (-8.5 * t).exp())
    } else {
        0.0
    };
    // Incoming rises along the real nonlinear damped harmonic spring (organic velocity + subtle settle).
    let in_dy = if use_slide {
        LYRIC_SLIDE_DISTANCE * (1.0 - spring_val)
    } else {
        0.0
    };

    let (out_alpha, in_alpha) = match mode {
        LyricTransition::Blur => (
            1.0 - smoothstep(0.0, 0.24, t),
            smoothstep(0.09, 0.34, t),
        ),
        LyricTransition::Slide | LyricTransition::SlideWave | LyricTransition::SlideWaveBlur => (
            1.0 - smoothstep(0.0, 0.22, t),
            smoothstep(0.05, 0.26, t),
        ),
        LyricTransition::SlideBlur => (
            1.0 - smoothstep(0.0, 0.23, t),
            smoothstep(0.05, 0.28, t),
        ),
    };

    let (out_sigma, in_sigma) = if use_blur {
        let peak = if mode == LyricTransition::Blur {
            LYRIC_PURE_BLUR_SIGMA
        } else {
            LYRIC_SLIDE_BLUR_SIGMA
        };
        let s_out = peak * (1.0 - (-10.5 * t).exp());
        let s_in = if mode == LyricTransition::Blur {
            peak * (1.0 - smoothstep(0.09, 0.40, t))
        } else {
            peak * (1.0 - smoothstep(0.05, 0.36, t))
        };
        (s_out, s_in)
    } else {
        (0.0, 0.0)
    };

    (
        LyricLayerKinematics {
            dy: out_dy,
            alpha: out_alpha,
            blur_sigma: out_sigma,
        },
        LyricLayerKinematics {
            dy: in_dy,
            alpha: in_alpha,
            blur_sigma: in_sigma,
        },
    )
}

/// 命中测试的语义结果。交互层据此分发点击/悬停，绘制层只负责记录几何。
///
/// 除 `None` 外所有值都意味着指针落在胶囊内；`PillBody` 是兜底区域（拖动窗口）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitTarget {
    None,
    PillBody,
    BtnPrev,
    BtnPlayPause,
    BtnNext,
    BtnSettings,
    ProgressBar,
    PrevSession,
    NextSession,
    AlbumArt,
}

/// 轴对齐矩形（DIP），同时用于布局与命中。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

/// 矩形的基本谓词与 D2D 转换；宽或高非正视为空矩形，永远不命中。
impl Rect {
    /// 点是否落在矩形内；空矩形永远返回 false。
    pub fn contains(&self, px: f32, py: f32) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px <= self.x + self.w
            && py >= self.y
            && py <= self.y + self.h
    }

    /// 圆角矩形包含测试（四角按圆角裁掉），`padding` 可外扩命中容差。
    pub fn contains_rounded(&self, x: f32, y: f32, radius: f32, padding: f32) -> bool {
        if self.w <= 0.0 || self.h <= 0.0 {
            return false;
        }
        let half_w = self.w * 0.5;
        let half_h = self.h * 0.5;
        let r = radius.min(half_w).min(half_h);
        let dx = ((x - (self.x + half_w)).abs() - (half_w - r)).max(0.0);
        let dy = ((y - (self.y + half_h)).abs() - (half_h - r)).max(0.0);
        dx * dx + dy * dy <= (r + padding).powi(2)
    }

    /// 转为 Direct2D 的 `D2D_RECT_F`（left/top/right/bottom 形式）。
    pub fn d2d(&self) -> D2D_RECT_F {
        D2D_RECT_F {
            left: self.x,
            top: self.y,
            right: self.x + self.w,
            bottom: self.y + self.h,
        }
    }
}

/// 一帧的布局快照：所有可交互区域的 DIP 矩形。
///
/// 绘制与命中测试共用同一份数据，保证「画在哪」和「点在哪」永远一致；
/// 它在 `render` 开头被重新填充，之后只读，供 `hit_test` 与各绘制函数查询。
#[derive(Debug, Clone, Default)]
pub struct IslandLayout {
    pub pill: Rect,
    pub corner_radius: f32,
    pub btn_prev: Rect,
    pub btn_play: Rect,
    pub btn_next: Rect,
    pub btn_settings: Rect,
    pub progress_hit: Rect,
    pub progress_bar: Rect,
    pub btn_page_prev: Rect,
    pub btn_page_next: Rect,
    pub art_hit: Rect,
    panel_opacity: f32,
    side_shape: Option<SideShape>,
}

/// 布局的查询与“侧边形态”专用排布。
impl IslandLayout {
    /// 侧边形态下改为单行布局：设置贴屏边，传输按钮固定「上一首 / 播放 / 下一首」顺序。
    fn layout_side_media_controls(&mut self, side: Side, media: &MediaSnapshot) {
        let row_y = self.pill.y + self.pill.h * 0.5;
        let left = self.pill.x + SIDE_ITEM_INSET;
        let right = self.pill.x + self.pill.w - SIDE_ITEM_INSET;
        let (settings_x, transport_x, timeline_left, timeline_right) = match side {
            Side::Left => (left, left + SIDE_BUTTON_W, left + SIDE_BUTTON_GROUP_W, right),
            Side::Right => {
                let transport_x = right - SIDE_BUTTON_GROUP_W;
                (right - SIDE_BUTTON_W, transport_x, left, transport_x)
            }
        };
        let button = |x| Rect {
            x,
            y: row_y,
            w: SIDE_BUTTON_W,
            h: SIDE_ROW_H,
        };
        // Settings hugs the screen edge. Transport always reads previous, play, next.
        self.btn_settings = button(settings_x);
        self.btn_prev = button(transport_x);
        self.btn_play = button(transport_x + SIDE_BUTTON_W);
        self.btn_next = button(transport_x + 2.0 * SIDE_BUTTON_W);

        let has_timeline = media.has_timeline();
        let (left_label, right_label) = if has_timeline {
            (SIDE_TIME_LANE, SIDE_TIME_LANE)
        } else {
            (SIDE_NO_TIMELINE_LANE, 4.0)
        };
        let bar_x = timeline_left + left_label;
        let bar_w = (timeline_right - right_label - bar_x).max(0.0);
        self.progress_bar = Rect {
            x: bar_x,
            y: row_y + (SIDE_ROW_H - 4.0) * 0.5,
            w: bar_w,
            h: 4.0,
        };
        self.progress_hit = if has_timeline && media.can_seek {
            Rect {
                x: bar_x - 4.0,
                y: row_y,
                w: bar_w + 8.0,
                h: SIDE_ROW_H,
            }
        } else {
            Rect::default()
        };
    }

    /// 胶囊轮廓包含测试：优先用侧边形态的复合形状，否则用圆角矩形。
    pub(super) fn contains(&self, x: f32, y: f32, padding: f32) -> bool {
        if let Some(shape) = self.side_shape {
            shape.contains(x, y, padding)
        } else {
            self.pill
                .contains_rounded(x, y, self.corner_radius, padding)
        }
    }

    /// 轮廓外接矩形，用于计算合成层与裁剪层的覆盖范围。
    pub(super) fn outline_bounds(&self) -> Rect {
        self.side_shape.map_or(self.pill, SideShape::bounds)
    }
}

/// 侧边形态下的媒体头布局：封面、可视化条、歌词轨及其裁剪区都已按单行排好。
struct SideMediaHeader {
    art: Rect,
    viz: Rect,
    lyric: Rect,
    lyric_clip: Rect,
    progress: f32,
}

/// 侧边形态歌词轨两侧必须预留的固定宽度（封面槽 + 可视化槽）。
pub(super) fn side_content_reserve(show_visualizer: bool) -> f32 {
    let left = SIDE_ITEM_INSET + COMPACT_ART_SIZE + LYRIC_GAP_LEFT;
    let right = if show_visualizer {
        SIDE_ITEM_INSET + COMPACT_VIZ_W + LYRIC_GAP_RIGHT_VIZ
    } else {
        SIDE_ITEM_INSET
    };
    left + right
}

/// 由内容宽度反推侧边胶囊总宽（内容 + 两侧预留 + 少量字形溢出余量）。
pub(super) fn side_media_width(content_width: f32, show_visualizer: bool) -> f32 {
    // Leave a small optical margin for glyph overhangs, just as on the horizontal island.
    (content_width + side_content_reserve(show_visualizer) + 2.0).max(SIDE_MEDIA_MIN_W)
}

/// 按 morph 进度在「紧凑双元素竖排」与「单行贴边」之间插值出侧边布局。
impl SideMediaHeader {
    /// 按 `morph` 在「紧凑竖排两元素」与「单行贴边」之间插值；`progress` 供透明度派生使用。
    fn new(pill: Rect, side: Side, morph: f32, show_visualizer: bool) -> Self {
        let progress = smoothstep(0.08, 0.93, morph);
        let cy = pill.y + pill.h * 0.5;
        // Keep both rows centered as one group while the height spring settles.
        let first_row_y = cy - SIDE_ROW_H;
        let first_row_cy = first_row_y + SIDE_ROW_H * 0.5;
        let mini_half = MINI_SIZE * 0.5;
        let compact_cx = match side {
            Side::Left => pill.x + mini_half,
            Side::Right => pill.x + pill.w - mini_half,
        };
        let compact_art_cy = if show_visualizer {
            pill.y + pill.h * 0.25
        } else {
            cy
        };
        let art = Rect {
            x: lerp(
                compact_cx - COMPACT_ART_SIZE * 0.5,
                pill.x + SIDE_ITEM_INSET,
                progress,
            ),
            y: lerp(compact_art_cy, first_row_cy, progress) - COMPACT_ART_SIZE * 0.5,
            w: COMPACT_ART_SIZE,
            h: COMPACT_ART_SIZE,
        };
        let viz = Rect {
            x: lerp(
                compact_cx - COMPACT_VIZ_W * 0.5,
                pill.x + pill.w - SIDE_ITEM_INSET - COMPACT_VIZ_W,
                progress,
            ),
            y: lerp(pill.y + pill.h * 0.75, first_row_cy, progress),
            w: COMPACT_VIZ_W,
            h: COMPACT_VIZ_H,
        };
        let lane_left = art.x + art.w + LYRIC_GAP_LEFT;
        let lane_right = if show_visualizer {
            viz.x - LYRIC_GAP_RIGHT_VIZ
        } else {
            pill.x + pill.w - SIDE_ITEM_INSET
        };
        let lyric = Rect {
            x: lane_left,
            y: first_row_cy - LYRIC_BLUR_LANE_H * 0.5,
            w: (lane_right - lane_left).max(0.0),
            h: LYRIC_BLUR_LANE_H,
        };
        let lyric_clip = Rect {
            y: first_row_y,
            h: SIDE_ROW_H,
            ..lyric
        };
        Self {
            art,
            viz,
            lyric,
            lyric_clip,
            progress,
        }
    }
}

/// 横向岛屿的媒体头布局：封面、标题、可视化条随 morph 从紧凑态插值到展开态。
struct MediaHeader {
    art: Rect,
    title: Rect,
    title_scale: f32,
    /// Constant final DirectWrite width for expanded title & artist (immune to spring overshoot!).
    expanded_title_lane: f32,
    visualizer: Rect,
    progress: f32,
}

/// 媒体头的布局计算与派生透明度。
impl MediaHeader {
    /// `t` 由胶囊高度推得的展开进度（0=紧凑，1=展开），所有子元素都按它插值。
    fn new(
        pill: Rect,
        compact_width: f32,
        expanded_width: f32,
        show_visualizer: bool,
        has_metadata: bool,
    ) -> Self {
        // Keep the compact layout fixed around the spring's final crossing.
        let t = smoothstep(32.0, 142.0, pill.h);
        // Only apply gentle rebound inset on small collapse undershoots (<= 6dp),
        // never on large compact-to-compact lyric width changes.
        let undershoot = compact_width - pill.w;
        let inset = if undershoot > 0.0 && undershoot <= 6.0 {
            undershoot * 0.5 * (1.0 - t)
        } else {
            0.0
        };
        let art_size = lerp(COMPACT_ART_SIZE, 50.0, t);
        let art = Rect {
            x: pill.x + lerp(6.0, 16.0, t) - inset,
            y: pill.y + lerp(5.0, 15.0, t),
            w: art_size,
            h: art_size,
        };
        let title_x = art.x + art.w + lerp(7.0, 12.0, t);
        let title_scale = lerp(1.0, 1.2, t);
        let title_h = 17.0 * title_scale;
        let compact_reserve = if show_visualizer { 32.0 } else { 8.0 };
        let reserve = lerp(compact_reserve, 44.0, t) - inset;
        let compact_lane = (compact_width - 31.0 - compact_reserve).max(1.0);
        let expanded_title_lane = (expanded_width - 78.0 - 44.0).max(40.0);
        let title_lane = lerp(compact_lane, pill.w.max(compact_lane), t) * title_scale;
        // Anchor compact vertical center to the fixed 28dp compact height (14dp)
        // so height-spring rebound never jitters the title or cover vertically.
        let compact_title_y = pill.y + 14.0 - 17.0 * 0.5;
        let expanded_title_y =
            pill.y + 15.0 + 25.0 - if has_metadata { 8.0 } else { 0.0 } - (17.0 * 1.2) * 0.5;
        let title = Rect {
            x: title_x,
            y: lerp(compact_title_y, expanded_title_y, t),
            w: (pill.x + pill.w - reserve - title_x).clamp(0.0, title_lane),
            h: title_h,
        };
        let visualizer = Rect {
            x: pill.x + pill.w - lerp(27.0, 36.0, t) + inset,
            y: pill.y + lerp(14.0, 56.0, t),
            w: lerp(COMPACT_VIZ_W, 22.0, t),
            h: 0.0,
        };
        Self {
            art,
            title,
            title_scale,
            expanded_title_lane,
            visualizer,
            progress: t,
        }
    }

    /// 封面透明度：暂停时略压暗，展开态恢复满不透明，换曲瞬间再轻微淡出。
    fn cover_opacity(&self, playing: bool, transition: f32) -> f32 {
        lerp(if playing { 1.0 } else { 0.65 }, 1.0, self.progress) * (1.0 - 0.25 * transition)
    }
}

/// 形态过渡时的整体模糊强度；关闭模糊、或 sigma 过小时直接归零以省掉一次 GPU pass。
fn transition_blur_sigma(enabled: bool, morph: f32, track_pulse: f32) -> f32 {
    if !enabled {
        return 0.0;
    }
    let compact_sigma = (morph * 11.0).min(9.0);
    let expanded_sigma = (1.0 - morph) * 12.0;
    let shape_sigma = lerp(compact_sigma, expanded_sigma, smoothstep(0.30, 0.68, morph));
    let sigma = (shape_sigma + track_pulse * 6.5).min(12.0);
    if sigma > 0.35 {
        sigma
    } else {
        0.0
    }
}

/// 计算居中正方形裁切区域，供封面等比填充（不拉伸变形）。
fn square_crop(width: f32, height: f32) -> D2D_RECT_F {
    let size = width.min(height);
    let left = (width - size) * 0.5;
    let top = (height - size) * 0.5;
    D2D_RECT_F {
        left,
        top,
        right: left + size,
        bottom: top + size,
    }
}

/// 纯几何/运动学单元测试：不触碰 GPU，只验证布局数值与命中行为。
#[cfg(test)]
mod tests {
    use super::{
        side_media_width, square_crop, transition_blur_sigma, IslandLayout, MediaHeader, Rect,
        Side, SideMediaHeader, MINI_MEDIA_H, MINI_SIZE, SIDE_ITEM_INSET, SIDE_ROW_H,
    };
    use crate::island::soften_undershoot;
    use crate::physics::Spring;
    use crate::smtc::MediaSnapshot;

    /// 侧边歌词轨必须完整容纳一行歌词，且不会越过单行裁剪区。
    #[test]
    fn side_header_reserves_the_whole_lyric_in_one_row() {
        for show_visualizer in [false, true] {
            for width in [30.0, 400.0, 1200.0, 3200.0] {
                let w = side_media_width(width, show_visualizer);
                let pill = Rect {
                    x: 8.0,
                    y: 11.0,
                    w,
                    h: MINI_MEDIA_H,
                };
                for side in [Side::Left, Side::Right] {
                    let header = SideMediaHeader::new(pill, side, 1.0, show_visualizer);
                    assert!(header.lyric.w >= width);
                    assert_eq!(header.lyric_clip.y, pill.y);
                    assert_eq!(header.lyric_clip.h, SIDE_ROW_H);
                    assert_eq!(SIDE_ROW_H, MINI_SIZE);
                    assert!(header.art.y + header.art.h <= pill.y + SIDE_ROW_H);
                    if show_visualizer {
                        assert!(header.viz.x > header.lyric.x + header.lyric.w);
                        assert!(header.viz.y + header.viz.h * 0.5 <= pill.y + SIDE_ROW_H);
                    }
                }
            }
        }
    }

    /// 侧边形态下设置按钮贴屏边，传输按钮保持「上一首 / 播放 / 下一首」顺序。
    #[test]
    fn side_media_controls_stay_at_the_seam_and_keep_transport_order() {
        for duration_secs in [0.0, 180.0] {
            let media = MediaSnapshot {
                has_session: true,
                can_seek: true,
                duration_secs,
                ..Default::default()
            };
            for content_width in [30.0, 600.0, 1400.0] {
                let pill = Rect {
                    x: 24.0,
                    y: 8.0,
                    w: side_media_width(content_width, true),
                    h: MINI_MEDIA_H,
                };
                let mut left = IslandLayout {
                    pill,
                    ..Default::default()
                };
                let mut right = left.clone();
                left.layout_side_media_controls(Side::Left, &media);
                right.layout_side_media_controls(Side::Right, &media);
                assert_eq!(left.btn_settings.x - pill.x, SIDE_ITEM_INSET);
                assert_eq!(
                    pill.x + pill.w - (right.btn_settings.x + right.btn_settings.w),
                    SIDE_ITEM_INSET
                );
                assert_eq!(left.btn_prev.x, left.btn_settings.x + left.btn_settings.w);
                assert_eq!(right.btn_settings.x, right.btn_next.x + right.btn_next.w);
                for layout in [&left, &right] {
                    assert_eq!(layout.btn_play.x, layout.btn_prev.x + layout.btn_prev.w);
                    assert_eq!(layout.btn_next.x, layout.btn_play.x + layout.btn_play.w);
                }
                assert!(left.progress_bar.x >= left.btn_next.x + left.btn_next.w);
                assert!(right.progress_bar.x + right.progress_bar.w <= right.btn_prev.x);
                assert_eq!(left.progress_bar.w, right.progress_bar.w);
                if media.has_timeline() {
                    assert!(left.progress_hit.x >= left.btn_next.x + left.btn_next.w);
                    assert!(right.progress_hit.x + right.progress_hit.w <= right.btn_prev.x);
                } else {
                    assert_eq!(left.progress_hit, Rect::default());
                    assert_eq!(right.progress_hit, Rect::default());
                }
            }
        }
    }

    /// 仅在启用过渡模糊时返回非零 sigma。
    #[test]
    fn blur_applies_only_to_enabled_transitions() {
        assert_eq!(transition_blur_sigma(false, 0.5, 1.0), 0.0);
        assert_eq!(transition_blur_sigma(true, 0.0, 0.0), 0.0);
        assert_eq!(transition_blur_sigma(true, 1.0, 0.0), 0.0);
        assert!(transition_blur_sigma(true, 0.45, 0.0) > 4.0);
        assert_eq!(transition_blur_sigma(true, 0.0, 1.0), 6.5);
        assert_eq!(transition_blur_sigma(true, 1.0, 1.0), 6.5);
    }

    /// 高度弹簧回弹时，紧凑标题仍锁定在固定的 28dp 车道内，不会上下抖动。
    #[test]
    fn compact_title_keeps_its_lane_during_rebound() {
        for fps in [30, 60, 120, 144, 280] {
            for bounce in [0.0, 0.34, 0.40] {
                for (compact, visualizer) in [(150.0, true), (126.0, false), (480.0, true)] {
                    let mut width = Spring::new(326.0, 290.0, bounce);
                    let mut height = Spring::new(142.0, 290.0, bounce);
                    width.set_target(compact);
                    height.set_target(28.0);
                    let settled = MediaHeader::new(
                        Rect {
                            x: 0.0,
                            y: 10.0,
                            w: compact,
                            h: 28.0,
                        },
                        compact,
                        326.0,
                        visualizer,
                        true,
                    );
                    let dt = 1.0 / fps as f32;
                    for _ in 0..fps {
                        width.update(dt, 0.05);
                        height.update(dt, 0.05);
                        let w = soften_undershoot(width.value, compact.min(326.0), 5.0);
                        let h = soften_undershoot(height.value, 28.0, 3.0);
                        let header = MediaHeader::new(
                            Rect {
                                x: 0.0,
                                y: 10.0,
                                w,
                                h,
                            },
                            compact,
                            326.0,
                            visualizer,
                            true,
                        );
                        if height.value <= 28.0 && compact <= 326.0 {
                            assert!((header.title.w - settled.title.w).abs() < 0.001);
                        }
                        // Expanded title layout lane stays strictly invariant to pill.w spring bounce
                        assert_eq!(header.expanded_title_lane, settled.expanded_title_lane);
                        assert!(header.art.y >= 10.0);
                        assert!(header.art.y + header.art.h <= 10.0 + h);
                    }
                }
            }
        }
    }

    /// 封面按中心正方形裁切后填充，宽图与高图都不被拉伸。
    #[test]
    fn crops_wide_and_tall_art_to_center_without_stretching() {
        let wide = square_crop(150.0, 50.0);
        assert_eq!(
            (wide.left, wide.top, wide.right, wide.bottom),
            (50.0, 0.0, 100.0, 50.0)
        );
        let tall = square_crop(50.0, 150.0);
        assert_eq!(
            (tall.left, tall.top, tall.right, tall.bottom),
            (0.0, 50.0, 50.0, 100.0)
        );
    }

    /// 圆角命中区域会拒绝矩形四角的透明像素，避免“点到看不见的地方”。
    #[test]
    fn rounded_hit_area_rejects_its_transparent_corners() {
        let pill = Rect {
            x: 22.1,
            y: 10.0,
            w: 150.0,
            h: 28.0,
        };
        assert!(!pill.contains_rounded(22.1, 10.0, 14.0, 0.0));
        assert!(pill.contains_rounded(97.1, 24.0, 14.0, 0.0));
        assert!(!pill.contains_rounded(97.1, 39.0, 14.0, 0.0));
        assert!(pill.contains_rounded(97.1, 39.0, 14.0, 3.0));
    }

    /// 歌词过渡使用非线性弹簧且模糊可见（非纯线性插值）。
    #[test]
    fn lyric_kinematics_use_nonlinear_spring_and_visible_blur() {
        use super::{lyric_transition_kinematics, LyricTransition, LYRIC_SLIDE_BLUR_SIGMA};
        // Mid-transition with nonlinear spring rising cleanly
        let (out_mid, in_mid) =
            lyric_transition_kinematics(0.75, 0.14, LyricTransition::SlideBlur, true);
        assert!(out_mid.dy < -8.0);
        assert!(in_mid.dy > 2.0 && in_mid.dy < 4.5);
        assert!(out_mid.blur_sigma > 2.2 && out_mid.blur_sigma <= LYRIC_SLIDE_BLUR_SIGMA);
        assert!(in_mid.blur_sigma > 1.8 && in_mid.blur_sigma <= LYRIC_SLIDE_BLUR_SIGMA);

        // Nonlinear spring overshoot moves incoming slightly past 0 then settles cleanly
        let (_, in_over) =
            lyric_transition_kinematics(1.04, 0.28, LyricTransition::SlideBlur, true);
        assert!(in_over.dy < 0.0);

        // Slide-only / performance mode disables blur completely
        let (out_slide, in_slide) =
            lyric_transition_kinematics(0.6, 0.12, LyricTransition::Slide, true);
        assert_eq!(out_slide.blur_sigma, 0.0);
        assert_eq!(in_slide.blur_sigma, 0.0);
        assert!(out_slide.dy < 0.0 && in_slide.dy > 0.0);

        // Blur-only disables vertical slide and provides visible optical blur
        let (out_blur, in_blur) =
            lyric_transition_kinematics(0.5, 0.16, LyricTransition::Blur, true);
        assert_eq!(out_blur.dy, 0.0);
        assert_eq!(in_blur.dy, 0.0);
        assert!(out_blur.blur_sigma > 2.5);
        assert!(in_blur.blur_sigma > 2.0);
    }

    /// 波浪切换按字符错峰，形成连续的弹簧缎带而非整体位移。
    #[test]
    fn wave_slide_staggers_characters_in_a_continuous_spring_ribbon() {
        use super::{wave_char_incoming, wave_char_outgoing, wave_transition_duration_secs};
        let n = 10;
        // Outgoing: earlier characters peel upward and soften into blur ahead of later characters
        let (dy0, a0, bw0) = wave_char_outgoing(0.10, 0, n);
        let (dy4, a4, bw4) = wave_char_outgoing(0.10, 4, n);
        let (dy9, a9, bw9) = wave_char_outgoing(0.10, 9, n);
        assert!(dy0 < dy4 && dy4 < dy9);
        assert!(a0 < a4 && a9 == 1.0);
        assert!(bw0 > bw4 && bw9 == 0.0);

        // Incoming: earlier characters rise and sharpen into focus ahead of later characters
        let (idy0, ia0, ibw0) = wave_char_incoming(0.18, 0, n);
        let (idy4, ia4, ibw4) = wave_char_incoming(0.18, 4, n);
        let (_, ia9, _) = wave_char_incoming(0.18, 9, n);
        assert!(idy0 < idy4);
        assert!(ia0 > ia4 && ia9 == 0.0);
        assert!(ibw0 < ibw4);

        // After computed transition duration, last character has cleanly settled crisp at dy ~ 0, alpha = 1
        // and critically-damped spring never overshoots upward (dy >= 0 throughout).
        let dur = wave_transition_duration_secs(n, n);
        for step in 0..=40 {
            let t = dur * (step as f32 / 40.0);
            let (dy, _, _) = wave_char_incoming(t, 0, n);
            assert!(dy >= -0.01, "unexpected upward overshoot dy={dy} at t={t}");
        }
        let (end_dy, end_a, end_bw) = wave_char_incoming(dur, n - 1, n);
        assert!(end_dy.abs() < 0.25);
        assert_eq!(end_a, 1.0);
        assert_eq!(end_bw, 0.0);
    }
}

/// 岛屿绘制器。
///
/// 刻意不持有窗口句柄、消息循环或动画状态：每一帧由调用方传入几何与快照，
/// 它只保留可复用资源（文本格式、画刷、模糊 effect、离屏位图）和按 key 失效的测量缓存，
/// 因此可安全地在任意帧单独调用，也便于在窗口重建后继续复用。
pub struct IslandRenderer {
    fmt_compact_title: IDWriteTextFormat,
    fmt_compact_lyric: IDWriteTextFormat,
    fmt_compact_lyric_leading: IDWriteTextFormat,
    fmt_idle_time: IDWriteTextFormat,
    fmt_idle_sub: IDWriteTextFormat,
    fmt_exp_title: IDWriteTextFormat,
    fmt_exp_artist: IDWriteTextFormat,
    fmt_time_left: IDWriteTextFormat,
    fmt_time_right: IDWriteTextFormat,
    fmt_timeline_unavailable: IDWriteTextFormat,
    fmt_toast_title: IDWriteTextFormat,
    fmt_toast_body: IDWriteTextFormat,
    fmt_toast_app: IDWriteTextFormat,
    fmt_toast_time: IDWriteTextFormat,

    dpi: f32,
    blur_effect: Option<ID2D1Effect>,
    lyric_blur_effect_out: Option<ID2D1Effect>,
    lyric_blur_effect_in: Option<ID2D1Effect>,
    offscreen_content: Option<ID2D1Bitmap1>,
    lyric_blur_out: Option<ID2D1Bitmap1>,
    lyric_blur_in: Option<ID2D1Bitmap1>,
    lyric_blur_px_size: (u32, u32),
    morph_blur_last_used_at: Instant,
    lyric_blur_last_used_at: Instant,
    solid_brush: ID2D1SolidColorBrush,
    cached_clip_key: (u32, u32, u32, u32, u32),
    cached_clip_geo: Option<windows::Win32::Graphics::Direct2D::ID2D1RoundedRectangleGeometry>,
    cached_art_clip_key: (i32, i32, i32, i32, i32),
    cached_art_clip_geo: Option<windows::Win32::Graphics::Direct2D::ID2D1RoundedRectangleGeometry>,
    svg: SvgIconCache,

    album_art: Option<ID2D1Bitmap1>,
    album_art_key: Option<(u64, u64)>,
    toast_art_id: u64,
    toast_avatar: Option<ID2D1Bitmap1>,
    toast_app_icon: Option<ID2D1Bitmap1>,
    accent_rgb: [f32; 3],
    cover_glow_transition: f32,
    background_glow: Option<([u32; 4], ID2D1RadialGradientBrush)>,
    target_accent_rgb: [f32; 3],
    cached_title_text: String,
    cached_title_width: f32,
    cached_lyric_text: String,
    cached_lyric_utf16: Vec<u16>,
    cached_lyric_width: f32,
    cached_xiaoyu_greeting: &'static str,
    cached_xiaoyu_greeting_utf16: Vec<u16>,
    cached_xiaoyu_greeting_width: f32,
    cached_xiaoyu_exp_headline: &'static str,
    cached_xiaoyu_exp_subline: String,
    cached_xiaoyu_exp_width: f32,
    xiaoyu_wave_cache: CachedWaveLayout,
    xiaoyu_renderer: XiaoyuRenderer,
    wave_out_cache: CachedWaveLayout,
    wave_in_cache: CachedWaveLayout,

    pub layout: IslandLayout,
}

// ---------------------------------------------------------------------------
// 资源创建与生命周期：文本格式、离屏位图、模糊 effect 均在首次使用时惰性创建。
// ---------------------------------------------------------------------------
impl IslandRenderer {
    /// 一次性创建所有 DirectWrite 文本格式与基础画刷；其余 GPU 资源延迟分配。
    pub fn new(
        gpu: &GpuContext,
        dc: &ID2D1DeviceContext5,
        dpi: f32,
    ) -> windows::core::Result<Self> {
        let font = "Microsoft YaHei UI";
        let text_font = crate::gfx::windows_version().ui_text_font();
        let fmt_compact_title = gpu.create_text_format(
            font,
            11.5,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_compact_lyric = gpu.create_text_format(
            font,
            11.5,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_compact_lyric_leading = gpu.create_text_format(
            font,
            11.5,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_idle_time = gpu.create_text_format(
            font,
            11.6,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_CENTER,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_idle_sub = gpu.create_text_format(
            font,
            11.2,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_exp_title = gpu.create_text_format(
            font,
            13.8,
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_exp_artist = gpu.create_text_format(
            font,
            11.4,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_time_left = gpu.create_text_format(
            text_font,
            10.2,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_time_right = gpu.create_text_format(
            text_font,
            10.2,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_timeline_unavailable = gpu.create_text_format(
            font,
            8.5,
            DWRITE_FONT_WEIGHT_MEDIUM,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            false,
        )?;
        let fmt_toast_title = gpu.create_text_format(
            font,
            13.2,
            DWRITE_FONT_WEIGHT_BOLD,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_toast_body = gpu.create_text_format(
            font,
            11.4,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_LEADING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_toast_app = gpu.create_text_format(
            font,
            11.0,
            DWRITE_FONT_WEIGHT_SEMI_BOLD,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;
        let fmt_toast_time = gpu.create_text_format(
            text_font,
            10.5,
            DWRITE_FONT_WEIGHT_NORMAL,
            DWRITE_TEXT_ALIGNMENT_TRAILING,
            DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
            true,
        )?;

        let solid_brush = unsafe { dc.CreateSolidColorBrush(&rgba(1.0, 1.0, 1.0, 1.0), None)? };

        Ok(Self {
            fmt_compact_title,
            fmt_compact_lyric,
            fmt_compact_lyric_leading,
            fmt_idle_time,
            fmt_idle_sub,
            fmt_exp_title,
            fmt_exp_artist,
            fmt_time_left,
            fmt_time_right,
            fmt_timeline_unavailable,
            fmt_toast_title,
            fmt_toast_body,
            fmt_toast_app,
            fmt_toast_time,
            dpi,
            blur_effect: None,
            lyric_blur_effect_out: None,
            lyric_blur_effect_in: None,
            offscreen_content: None,
            lyric_blur_out: None,
            lyric_blur_in: None,
            lyric_blur_px_size: (0, 0),
            morph_blur_last_used_at: Instant::now(),
            lyric_blur_last_used_at: Instant::now(),
            solid_brush,
            cached_clip_key: (0, 0, 0, 0, 0),
            cached_clip_geo: None,
            cached_art_clip_key: (-1, -1, -1, -1, -1),
            cached_art_clip_geo: None,
            svg: SvgIconCache::new(),
            album_art: None,
            album_art_key: None,
            toast_art_id: 0,
            toast_avatar: None,
            toast_app_icon: None,
            accent_rgb: NEUTRAL_ACCENT,
            cover_glow_transition: 0.0,
            background_glow: None,
            target_accent_rgb: NEUTRAL_ACCENT,
            cached_title_text: String::new(),
            cached_title_width: 0.0,
            cached_lyric_text: String::new(),
            cached_lyric_utf16: Vec::new(),
            cached_lyric_width: 0.0,
            cached_xiaoyu_greeting: "",
            cached_xiaoyu_greeting_utf16: Vec::new(),
            cached_xiaoyu_greeting_width: 0.0,
            cached_xiaoyu_exp_headline: "",
            cached_xiaoyu_exp_subline: String::new(),
            cached_xiaoyu_exp_width: 312.0,
            xiaoyu_wave_cache: CachedWaveLayout::default(),
            xiaoyu_renderer: XiaoyuRenderer::new(),
            wave_out_cache: CachedWaveLayout::default(),
            wave_in_cache: CachedWaveLayout::default(),
            layout: IslandLayout::default(),
        })
    }

    /// 切换 DPI 后必须释放离屏位图：它们按旧 dpi 的物理像素尺寸分配，不能直接复用。
    pub fn set_canvas_dpi(&mut self, dpi: f32) {
        self.dpi = dpi;
        self.release_transient_blur_surfaces();
    }

    /// Measures the exact horizontal width (in DIPs) of a compact media title using DirectWrite,
    /// cached by string content so there is zero per-frame layout allocation.
    /// 逐段测量 Toast 各区块宽度并累加出胶囊总宽（含固定内边距与图标槽）。
    pub fn measure_toast_width(&mut self, gpu: &GpuContext, notif: &ToastNotification) -> f32 {
        let title_w = self.measure_compact_title_width(gpu, &notif.title) * 1.15;
        let body_w = self.measure_compact_title_width(gpu, &notif.body).min(460.0);
        let app_w = self.measure_compact_title_width(gpu, &notif.app_name).clamp(36.0, 110.0);
        let time_w = self.measure_compact_title_width(gpu, &notif.time_label).max(36.0);
        let right_w = app_w.max(time_w);
        let center_w = title_w.max(body_w).clamp(96.0, 480.0);
        // Left pad(10) + avatar(36) + gap(11) + center + gap(18) + right + right pad(18)
        10.0 + 36.0 + 11.0 + center_w + 18.0 + right_w + 18.0
    }

    /// 按通知 id 缓存头像/应用图标位图；通知消失时一并释放，避免持有过期纹理。
    fn sync_toast_bitmaps(&mut self, dc: &ID2D1DeviceContext5, toast: Option<&ToastNotification>) {
        let Some(notif) = toast else {
            if self.toast_art_id != 0 {
                self.toast_art_id = 0;
                self.toast_avatar = None;
                self.toast_app_icon = None;
            }
            return;
        };
        if self.toast_art_id == notif.id {
            return;
        }
        self.toast_art_id = notif.id;
        self.toast_avatar = notif.avatar.as_ref().and_then(|a| a.upload(dc).ok());
        self.toast_app_icon = notif.app_icon.as_ref().and_then(|a| a.upload(dc).ok());
    }

    /// 用圆角几何体作为图层遮罩绘制位图；遮罩用后必须手动 drop，避免引用计数泄漏。
    fn draw_rounded_bitmap(
        &self,
        dc: &ID2D1DeviceContext5,
        bitmap: &ID2D1Bitmap1,
        rect: Rect,
        radius: f32,
    ) {
        unsafe {
            if let Ok(geo) = build_rounded_rect_geometry(dc, rect, radius) {
                let mut params = rounded_clip(rect, &geo, 1.0);
                dc.PushLayer(&params, None);
                dc.DrawBitmap(
                    bitmap,
                    Some(&D2D_RECT_F {
                        left: rect.x,
                        top: rect.y,
                        right: rect.x + rect.w,
                        bottom: rect.y + rect.h,
                    }),
                    1.0,
                    windows::Win32::Graphics::Direct2D::D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                    None,
                    None,
                );
                dc.PopLayer();
                std::mem::ManuallyDrop::drop(&mut params.geometricMask);
            }
        }
    }

    /// 绘制通知卡片：左侧头像（可带应用角标），中列标题/正文，右列应用名/时间。
    fn draw_toast_content(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        notif: &ToastNotification,
        pill: Rect,
    ) {
        let is_dark = cfg.is_dark_effective();
        let icon_size = 36.0;
        let icon_rect = Rect {
            x: pill.x + 10.0,
            y: pill.y + (pill.h - icon_size) * 0.5,
            w: icon_size,
            h: icon_size,
        };
        let primary = if is_dark {
            rgba(0.98, 0.98, 1.0, 0.99)
        } else {
            rgba(0.07, 0.07, 0.10, 0.98)
        };
        let secondary = if is_dark {
            rgba(0.78, 0.80, 0.86, 0.88)
        } else {
            rgba(0.32, 0.34, 0.40, 0.90)
        };
        let muted = if is_dark {
            rgba(0.62, 0.65, 0.72, 0.76)
        } else {
            rgba(0.42, 0.44, 0.50, 0.80)
        };
        let ring_color = if is_dark {
            rgba(1.0, 1.0, 1.0, 0.16)
        } else {
            rgba(0.0, 0.0, 0.0, 0.12)
        };

        // Left slot: real sender avatar (circular) + optional bottom-right app icon badge
        if let Some(avatar_bmp) = self.toast_avatar.clone() {
            let r = if notif.avatar_circle { icon_size * 0.5 } else { 10.0 };
            self.draw_rounded_bitmap(dc, &avatar_bmp, icon_rect, r);
            unsafe {
                self.solid_brush.SetColor(&ring_color);
                dc.DrawRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: icon_rect.x + 0.35,
                            top: icon_rect.y + 0.35,
                            right: icon_rect.x + icon_rect.w - 0.35,
                            bottom: icon_rect.y + icon_rect.h - 0.35,
                        },
                        radiusX: r,
                        radiusY: r,
                    },
                    &self.solid_brush,
                    0.7,
                    None,
                );
            }
            if let Some(app_bmp) = self.toast_app_icon.clone() {
                let badge = Rect {
                    x: icon_rect.x + icon_rect.w - 13.0,
                    y: icon_rect.y + icon_rect.h - 13.0,
                    w: 15.0,
                    h: 15.0,
                };
                let cutout = if is_dark { rgba(0.07, 0.07, 0.09, 1.0) } else { rgba(0.95, 0.95, 0.97, 1.0) };
                unsafe {
                    self.solid_brush.SetColor(&cutout);
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: D2D_RECT_F {
                                left: badge.x - 1.5,
                                top: badge.y - 1.5,
                                right: badge.x + badge.w + 1.5,
                                bottom: badge.y + badge.h + 1.5,
                            },
                            radiusX: 9.0,
                            radiusY: 9.0,
                        },
                        &self.solid_brush,
                    );
                }
                self.draw_rounded_bitmap(dc, &app_bmp, badge, 7.5);
            }
        } else if let Some(app_bmp) = self.toast_app_icon.clone() {
            self.draw_rounded_bitmap(dc, &app_bmp, icon_rect, 10.0);
        } else {
            let icon_bg = if is_dark {
                rgba(1.0, 1.0, 1.0, 0.12)
            } else {
                rgba(0.0, 0.0, 0.0, 0.08)
            };
            unsafe {
                self.solid_brush.SetColor(&icon_bg);
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: icon_rect.x,
                            top: icon_rect.y,
                            right: icon_rect.x + icon_rect.w,
                            bottom: icon_rect.y + icon_rect.h,
                        },
                        radiusX: icon_size * 0.5,
                        radiusY: icon_size * 0.5,
                    },
                    &self.solid_brush,
                );
            }
            // Centered SVG glyph (draw() takes center cx, cy!)
            self.svg.draw(
                dc,
                IconKind::Sparkles,
                icon_rect.x + icon_rect.w * 0.5,
                icon_rect.y + icon_rect.h * 0.5,
                17.0,
                if is_dark { 0xF4F4F5 } else { 0x18181B },
                0.92,
            );
        }

        let right_pad = 18.0;
        let right_w = 104.0_f32.min((pill.w * 0.30).max(54.0));
        let right_x = pill.x + pill.w - right_pad - right_w;
        let center_x = icon_rect.x + icon_rect.w + 11.0;
        let center_w = (right_x - center_x - 10.0).max(40.0);
        let top_y = pill.y + (pill.h - 34.0) * 0.5;

        // Center top: Bold Sender / Title
        unsafe { self.solid_brush.SetColor(&primary); }
        draw_text(
            dc,
            &notif.title,
            &self.fmt_toast_title,
            D2D_RECT_F {
                left: center_x,
                top: top_y - 1.0,
                right: center_x + center_w,
                bottom: top_y + 17.0,
            },
            &self.solid_brush,
        );

        // Center bottom: Message body
        unsafe { self.solid_brush.SetColor(&secondary); }
        draw_text(
            dc,
            &notif.body,
            &self.fmt_toast_body,
            D2D_RECT_F {
                left: center_x,
                top: top_y + 17.0,
                right: center_x + center_w,
                bottom: top_y + 34.0,
            },
            &self.solid_brush,
        );

        // Right top: AppName (strictly right-aligned)
        unsafe { self.solid_brush.SetColor(&primary); }
        draw_text(
            dc,
            &notif.app_name,
            &self.fmt_toast_app,
            D2D_RECT_F {
                left: right_x,
                top: top_y,
                right: right_x + right_w,
                bottom: top_y + 16.0,
            },
            &self.solid_brush,
        );

        // Right bottom: Time (strictly right-aligned)
        unsafe { self.solid_brush.SetColor(&muted); }
        draw_text(
            dc,
            &notif.time_label,
            &self.fmt_toast_time,
            D2D_RECT_F {
                left: right_x,
                top: top_y + 18.0,
                right: right_x + right_w,
                bottom: top_y + 33.0,
            },
            &self.solid_brush,
        );
    }

    /// 测量紧凑态标题宽度并缓存；DirectWrite 失败时按字符数估算，保证布局不崩。
    pub fn measure_compact_title_width(&mut self, gpu: &GpuContext, title: &str) -> f32 {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return 0.0;
        }
        if self.cached_title_text == trimmed {
            return self.cached_title_width;
        }
        let w = unsafe {
            let wide: Vec<u16> = trimmed.encode_utf16().collect();
            if let Ok(layout) =
                gpu.dwrite_factory
                    .CreateTextLayout(&wide, &self.fmt_compact_title, 10000.0, 28.0)
            {
                let mut metrics =
                    windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    metrics.widthIncludingTrailingWhitespace.ceil()
                } else {
                    (trimmed.chars().count() as f32) * 11.0
                }
            } else {
                (trimmed.chars().count() as f32) * 11.0
            }
        };
        self.cached_title_text.clear();
        self.cached_title_text.push_str(trimmed);
        self.cached_title_width = w;
        w
    }

    /// Measures exact horizontal width (in DIPs) of a compact lyric line without ellipsis or width cap.
    pub fn measure_compact_lyric_width(&mut self, gpu: &GpuContext, lyric: &str) -> f32 {
        let trimmed = lyric.trim();
        if trimmed.is_empty() {
            return 0.0;
        }
        if self.cached_lyric_text == trimmed {
            return self.cached_lyric_width;
        }
        self.cached_lyric_utf16.clear();
        self.cached_lyric_utf16.extend(trimmed.encode_utf16());
        let w = unsafe {
            if let Ok(layout) =
                gpu.dwrite_factory
                    .CreateTextLayout(&self.cached_lyric_utf16, &self.fmt_compact_lyric, 20000.0, 28.0)
            {
                let mut metrics =
                    windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    metrics.widthIncludingTrailingWhitespace.ceil()
                } else {
                    (trimmed.chars().count() as f32) * 11.5
                }
            } else {
                (trimmed.chars().count() as f32) * 11.5
            }
        };
        self.cached_lyric_text.clear();
        self.cached_lyric_text.push_str(trimmed);
        self.cached_lyric_width = w;
        w
    }

    /// Measures and caches the horizontal width (in DIPs) and UTF-16 buffer of a Xiaoyu greeting phrase.
    pub fn measure_xiaoyu_greeting_width(&mut self, gpu: &GpuContext, text: &'static str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        if self.cached_xiaoyu_greeting == text {
            return self.cached_xiaoyu_greeting_width;
        }
        self.cached_xiaoyu_greeting_utf16.clear();
        self.cached_xiaoyu_greeting_utf16.extend(text.encode_utf16());
        let w = unsafe {
            if let Ok(layout) = gpu.dwrite_factory.CreateTextLayout(
                &self.cached_xiaoyu_greeting_utf16,
                &self.fmt_compact_lyric_leading,
                500.0,
                28.0,
            ) {
                let mut metrics =
                    windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
                if layout.GetMetrics(&mut metrics).is_ok() {
                    metrics.widthIncludingTrailingWhitespace.ceil()
                } else {
                    (text.chars().count() as f32) * 11.5
                }
            } else {
                (text.chars().count() as f32) * 11.5
            }
        };
        self.cached_xiaoyu_greeting = text;
        self.cached_xiaoyu_greeting_width = w;
        w
    }

    /// Measures and caches the expanded card width needed to display Xiaoyu + both text lines
    /// + settings gear completely without clipping or `...` ellipsis truncation.
    pub fn measure_xiaoyu_expanded_width(
        &mut self,
        gpu: &GpuContext,
        headline: &'static str,
        subline: &str,
    ) -> f32 {
        if self.cached_xiaoyu_exp_headline == headline
            && self.cached_xiaoyu_exp_subline == subline
        {
            return self.cached_xiaoyu_exp_width;
        }
        let measure = |text: &str, fmt: &IDWriteTextFormat, fallback_px: f32| -> f32 {
            let wide: Vec<u16> = text.encode_utf16().collect();
            unsafe {
                if let Ok(layout) = gpu.dwrite_factory.CreateTextLayout(&wide, fmt, 1000.0, 28.0) {
                    let mut metrics =
                        windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_METRICS::default();
                    if layout.GetMetrics(&mut metrics).is_ok() {
                        return metrics.widthIncludingTrailingWhitespace.ceil();
                    }
                }
            }
            (text.chars().count() as f32) * fallback_px
        };
        let hw = measure(headline, &self.fmt_exp_title, 14.0);
        let sw = measure(subline, &self.fmt_idle_sub, 10.5);
        // Left Xiaoyu showcase lane (78dp) + full text width + 14dp breathing + right gear lane (46dp)
        let needed = (78.0 + hw.max(sw) + 60.0).clamp(306.0, 420.0);
        self.cached_xiaoyu_exp_headline = headline;
        self.cached_xiaoyu_exp_subline.clear();
        self.cached_xiaoyu_exp_subline.push_str(subline);
        self.cached_xiaoyu_exp_width = needed;
        needed
    }

    /// Releases cached Xiaoyu vector geometries & buffers immediately when Xiaoyu becomes dormant.
    pub fn release_xiaoyu_resources(&mut self) {
        self.xiaoyu_renderer.clear();
        self.cached_xiaoyu_greeting = "";
        self.cached_xiaoyu_greeting_utf16.clear();
        self.cached_xiaoyu_greeting_utf16.shrink_to_fit();
        self.cached_xiaoyu_greeting_width = 0.0;
        self.cached_xiaoyu_exp_headline = "";
        self.cached_xiaoyu_exp_subline.clear();
        self.cached_xiaoyu_exp_subline.shrink_to_fit();
        self.cached_xiaoyu_exp_width = 312.0;
        self.xiaoyu_wave_cache = CachedWaveLayout::default();
    }

    /// 换曲后同步封面位图与强调色；key 未变则直接返回 false，省掉一次上传。
    pub fn sync_album_art(
        &mut self,
        dc: &ID2D1DeviceContext5,
        media: &MediaSnapshot,
    ) -> bool {
        let art_key = media
            .art
            .as_ref()
            .filter(|_| media.has_session)
            .map(|_| (media.track_revision, media.art_revision));
        if art_key == self.album_art_key {
            return false;
        }
        self.album_art_key = art_key;
        self.album_art = None;
        if let Some(art) = media.art.as_ref().filter(|_| art_key.is_some()) {
            if let Ok(bitmap) = art.upload(dc) {
                self.album_art = Some(bitmap);
                self.target_accent_rgb = art.accent;
                return true;
            }
        }
        self.target_accent_rgb = NEUTRAL_ACCENT;
        false
    }

    /// 命中测试：入参为 DIP 坐标（调用方负责把物理像素除以 dpi/96），返回语义目标。
    ///
    /// 顺序上先判轮廓，再判展开面板内的按钮，最后回落到 `PillBody`（用于拖动窗口）；
    /// 面板未完全展开时按钮不响应，避免误触半透明的过渡态。
    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        let layout = &self.layout;
        if !layout.contains(x, y, 0.0) {
            return HitTarget::None;
        }
        if layout.panel_opacity > 0.01 {
            for (area, target) in [
                (layout.btn_settings, HitTarget::BtnSettings),
                (layout.btn_play, HitTarget::BtnPlayPause),
                (layout.btn_prev, HitTarget::BtnPrev),
                (layout.btn_next, HitTarget::BtnNext),
                (layout.progress_hit, HitTarget::ProgressBar),
                (layout.btn_page_prev, HitTarget::PrevSession),
                (layout.btn_page_next, HitTarget::NextSession),
            ] {
                if area.contains(x, y) {
                    return if layout.panel_opacity >= 0.65 {
                        target
                    } else {
                        HitTarget::None
                    };
                }
            }
        }
        if layout.art_hit.contains(x, y) {
            return HitTarget::AlbumArt;
        }
        HitTarget::PillBody
    }

    /// 释放形态过渡用的整幅离屏位图与模糊 effect（画布尺寸变化时调用）。
    pub fn release_morph_blur_surface(&mut self) {
        if self.offscreen_content.is_some() || self.blur_effect.is_some() {
            unsafe {
                if let Some(effect) = self.blur_effect.take() {
                    effect.SetInput(0, None, true);
                }
            }
            self.offscreen_content = None;
        }
    }

    /// 释放歌词专用的两块小离屏位图与对应模糊 effect。
    pub fn release_lyric_blur_surfaces(&mut self) {
        if self.lyric_blur_out.is_some()
            || self.lyric_blur_in.is_some()
            || self.lyric_blur_effect_out.is_some()
            || self.lyric_blur_effect_in.is_some()
        {
            unsafe {
                if let Some(effect) = self.lyric_blur_effect_out.take() {
                    effect.SetInput(0, None, true);
                }
                if let Some(effect) = self.lyric_blur_effect_in.take() {
                    effect.SetInput(0, None, true);
                }
            }
            self.lyric_blur_out = None;
            self.lyric_blur_in = None;
            self.lyric_blur_px_size = (0, 0);
        }
    }

    /// 一次性释放所有临时模糊资源。
    pub fn release_transient_blur_surfaces(&mut self) {
        self.release_morph_blur_surface();
        self.release_lyric_blur_surfaces();
    }

    /// 空闲超时回收：形态模糊 3s、歌词模糊 5s 未使用即释放，减少常驻显存。
    pub fn expire_blur_surface(&mut self) {
        if (self.offscreen_content.is_some() || self.blur_effect.is_some())
            && self.morph_blur_last_used_at.elapsed().as_secs() >= 3
        {
            self.release_morph_blur_surface();
        }
        if (self.lyric_blur_out.is_some()
            || self.lyric_blur_in.is_some()
            || self.lyric_blur_effect_out.is_some()
            || self.lyric_blur_effect_in.is_some())
            && self.lyric_blur_last_used_at.elapsed().as_secs() >= 5
        {
            self.release_lyric_blur_surfaces();
        }
    }

    /// 窗口隐藏时释放全部显存与缓存，重新显示后按需重建。
    pub fn release_hidden_surfaces(&mut self) {
        self.release_transient_blur_surfaces();
        self.release_xiaoyu_resources();
        self.album_art = None;
        self.album_art_key = None;
    }

    /// 每帧主绘制入口。除 `&mut self` 的可复用缓存外不读写任何外部状态。
    ///
    /// 绘制顺序：
    /// 1. 布局快照（命中矩形 + 侧边/横向两种头部几何）；
    /// 2. 离屏预渲染（歌词模糊层、小语波浪模糊层、形态过渡整体模糊）；
    /// 3. 主交换链：壳体背景/亚克力 → 轮廓裁剪 → 内容 → 文字与控件 → 描边收尾。
    ///
    /// 所有坐标为 DIP；离屏位图按 `dpi / 96` 放大分配，因此跨 DPI 必须重建（见 `set_canvas_dpi`）。
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render(
        &mut self,
        gpu: &GpuContext,
        dc: &ID2D1DeviceContext5,
        main_target: &ID2D1Bitmap1,
        compositor_clips_pill: bool,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        spectrum_levels: [f32; SPECTRUM_BANDS],
        pill: Rect,
        corner_r: f32,
        morph_t: f32,
        compact_width: f32,
        cover_transition: f32,
        track_blur_pulse: f32,
        allow_blur: bool,
        hover_target: HitTarget,
        pressed_target: HitTarget,
        seek_preview: Option<f32>,
        toast: Option<&ToastNotification>,
        page_slide_x: f32,
        page_opacity: f32,
        page_blur_pulse: f32,
        lyrics: LyricRenderState<'_>,
        xiaoyu: Option<&XiaoyuFrame>,
        idle_expanded_width: f32,
        side_shape: Option<SideShape>,
        side_geometry: Option<&ID2D1Geometry>,
        liquid_glass_prepass: bool,
    ) {
        self.sync_toast_bitmaps(dc, toast);
        self.cover_glow_transition = cover_transition;
        let accent_reveal = if media.has_session {
            1.0 - cover_transition
        } else {
            0.0
        };
        self.accent_rgb = std::array::from_fn(|i| {
            lerp(NEUTRAL_ACCENT[i], self.target_accent_rgb[i], accent_reveal)
        });

        // ========== ① 布局快照 ==========
        // 先填 `layout`，之后绘制与 `hit_test` 读同一份矩形，保证「画在哪」与「点在哪」一致。
        self.layout.pill = pill;
        self.layout.corner_radius = corner_r;
        self.layout.side_shape = side_shape;
        let side_mode = side_shape.is_some();

        // Compute interactive hit rects for expanded state (iOS compact-proportioned card)
        if media.has_session {
            self.layout.btn_settings = Rect {
                x: pill.x + pill.w - 36.0,
                y: pill.y + 12.0,
                w: 24.0,
                h: 24.0,
            };
            self.layout.progress_bar = Rect {
                x: pill.x + 16.0,
                y: pill.y + 76.0,
                w: (pill.w - 32.0).max(40.0),
                h: 4.0,
            };
            self.layout.progress_hit = if media.has_timeline() && media.can_seek {
                Rect {
                    x: pill.x + 12.0,
                    y: pill.y + 67.0,
                    w: (pill.w - 24.0).max(40.0),
                    h: 22.0,
                }
            } else {
                Rect::default()
            };
            let cx = pill.x + pill.w * 0.5;
            let cy = pill.y + (pill.h - 21.0).min(116.0);
            self.layout.btn_play = Rect {
                x: cx - 19.0,
                y: cy - 19.0,
                w: 38.0,
                h: 38.0,
            };
            self.layout.btn_prev = Rect {
                x: cx - 64.0,
                y: cy - 16.0,
                w: 32.0,
                h: 32.0,
            };
            self.layout.btn_next = Rect {
                x: cx + 32.0,
                y: cy - 16.0,
                w: 32.0,
                h: 32.0,
            };
            let sess_count = media.available_sessions.len();
            if toast.is_none() && sess_count > 1 {
                let cur_idx = media
                    .available_sessions
                    .iter()
                    .position(|e| e.source_id.eq_ignore_ascii_case(&media.app_id))
                    .unwrap_or(0);
                let show_prev = sess_count >= 3 || cur_idx > 0;
                let show_next = sess_count >= 3 || cur_idx == 0;
                let hit_h = if side_mode { pill.h } else { 34.0 };
                let tab_w = if side_mode { 10.0 } else { 14.0 };
                let hit_y = pill.y + (pill.h - hit_h) * 0.5;
                self.layout.btn_page_prev = if show_prev {
                    Rect {
                        x: pill.x + 1.0,
                        y: hit_y,
                        w: tab_w,
                        h: hit_h,
                    }
                } else {
                    Rect::default()
                };
                self.layout.btn_page_next = if show_next {
                    Rect {
                        x: pill.x + pill.w - 1.0 - tab_w,
                        y: hit_y,
                        w: tab_w,
                        h: hit_h,
                    }
                } else {
                    Rect::default()
                };
            } else {
                self.layout.btn_page_prev = Rect::default();
                self.layout.btn_page_next = Rect::default();
            }
        } else {
            // Compact icon-only settings button on right of idle expanded card
            self.layout.btn_settings = Rect {
                x: pill.x + pill.w - 40.0,
                y: pill.y + pill.h * 0.5 - 14.0,
                w: 28.0,
                h: 28.0,
            };
            self.layout.btn_play = Rect::default();
            self.layout.btn_prev = Rect::default();
            self.layout.btn_next = Rect::default();
            self.layout.progress_hit = Rect::default();
            self.layout.progress_bar = Rect::default();
            self.layout.btn_page_prev = Rect::default();
            self.layout.btn_page_next = Rect::default();
        }

        if let Some(shape) = side_shape.filter(|_| media.has_session) {
            self.layout.layout_side_media_controls(shape.side, media);
        } else if side_mode {
            self.layout.btn_settings = Rect {
                x: pill.x + pill.w - 32.0,
                y: pill.y + (pill.h - 18.0) * 0.5,
                w: 18.0,
                h: 18.0,
            };
        }

        let panel_opacity = if side_mode {
            let min_width_fade = if !media.has_session && xiaoyu.is_none() {
                smoothstep(38.0, 52.0, pill.w)
            } else if !media.has_session {
                smoothstep(74.0, 104.0, pill.w)
            } else {
                smoothstep(SIDE_MEDIA_MIN_W - 54.0, SIDE_MEDIA_MIN_W - 12.0, pill.w)
                    * smoothstep(MINI_MEDIA_H - 12.0, MINI_MEDIA_H - 2.0, pill.h)
            };
            smoothstep(0.46, 0.92, morph_t) * min_width_fade
        } else if media.has_session {
            smoothstep(121.0, 141.0, pill.h) * smoothstep(0.54, 0.92, morph_t)
        } else {
            smoothstep(48.0, 64.0, pill.h) * smoothstep(0.42, 0.90, morph_t)
        };
        self.layout.panel_opacity = panel_opacity;
        let interactions_ready = panel_opacity >= 0.65;
        let hover_target = if interactions_ready {
            hover_target
        } else {
            HitTarget::None
        };
        let pressed_target = if interactions_ready {
            pressed_target
        } else {
            HitTarget::None
        };
        let combined_blur_pulse = track_blur_pulse.max(page_blur_pulse);
        let sigma = transition_blur_sigma(allow_blur, morph_t, combined_blur_pulse);
        let metadata = media.artist_or_album();
        let slide_pill = if page_slide_x.abs() > 0.05 && toast.is_none() {
            Rect { x: pill.x + page_slide_x, ..pill }
        } else {
            pill
        };
        let header = (media.has_session && !side_mode).then(|| {
            MediaHeader::new(
                slide_pill,
                compact_width,
                cfg.expanded_width,
                cfg.show_visualizer,
                !metadata.is_empty(),
            )
        });
        let side_header = side_shape.filter(|_| media.has_session).map(|shape| {
            SideMediaHeader::new(
                slide_pill,
                shape.side,
                morph_t,
                cfg.show_visualizer,
            )
        });
        // Bind AlbumArt click zone strictly when a media session with AUMID is displayed (never in idle or Toast)
        self.layout.art_hit = if toast.is_none() && media.has_session && !media.app_id.trim().is_empty() {
            if side_mode {
                side_header.as_ref().filter(|_| interactions_ready).map_or(Rect::default(), |h| h.art)
            } else {
                header.as_ref().map_or(Rect::default(), |h| h.art)
            }
        } else {
            Rect::default()
        };

        // ========== ② 离屏预渲染：歌词 / 波浪模糊层 ==========
        // 必须在主交换链 BeginDraw 之前完成，否则会打断同一 target 的绘制批次。
        // Pre-render subtle lyric blur surfaces onto TWO independent ID2D1Effects BEFORE main SwapChain BeginDraw
        // so outgoing & incoming never overwrite each other in Direct2D's deferred command buffer,
        // and album cover & visualizer remain 100% crisp.
        let lyric_allow_blur = allow_blur && !cfg.performance_mode;
        let (kin_out, kin_in) = lyric_transition_kinematics(
            lyrics.spring_value,
            lyrics.elapsed_secs,
            lyrics.transition_mode,
            lyric_allow_blur,
        );
        let has_lyric = toast.is_none()
            && media.has_session
            && (!lyrics.current.is_empty() || (lyrics.transitioning && !lyrics.outgoing.is_empty()));
        let lyric_alpha = if side_mode {
            panel_opacity
        } else {
            header
                .as_ref()
                .map_or(0.0, |h| 1.0 - smoothstep(0.04, 0.36, h.progress))
        };
        let side_lyric_lane = side_header.as_ref().map(|header| header.lyric);
        let is_wave_mode = matches!(
            lyrics.transition_mode,
            LyricTransition::SlideWave | LyricTransition::SlideWaveBlur
        );
        // Pre-sync cached per-character DirectWrite cluster metrics for wave modes (zero per-frame alloc)
        if has_lyric && lyrics.transitioning && is_wave_mode && lyric_alpha > 0.01 {
            if let LyricContent::Text(out_txt) = lyrics.outgoing {
                self.wave_out_cache
                    .sync(gpu, &self.fmt_compact_lyric_leading, out_txt);
            }
            if let LyricContent::Text(in_txt) = lyrics.current {
                self.wave_in_cache
                    .sync(gpu, &self.fmt_compact_lyric_leading, in_txt);
            }
        }

        let wave_blur_active =
            lyrics.transition_mode == LyricTransition::SlideWaveBlur && lyric_allow_blur;
        let wave_out_count = match lyrics.outgoing {
            LyricContent::Text(_) => self.wave_out_cache.clusters.len(),
            LyricContent::Countdown => 3,
            LyricContent::Empty => 0,
        };
        let wave_in_count = match lyrics.current {
            LyricContent::Text(_) => self.wave_in_cache.clusters.len(),
            LyricContent::Countdown => 3,
            LyricContent::Empty => 0,
        };
        let pre_blur_out = sigma == 0.0
            && has_lyric
            && lyric_alpha > 0.01
            && lyrics.transitioning
            && !lyrics.outgoing.is_empty()
            && if wave_blur_active {
                wave_has_any_blur(lyrics.elapsed_secs, wave_out_count, true)
            } else {
                kin_out.alpha > 0.01 && kin_out.blur_sigma > 0.06
            };
        let pre_blur_in = sigma == 0.0
            && has_lyric
            && lyric_alpha > 0.01
            && lyrics.transitioning
            && !lyrics.current.is_empty()
            && if wave_blur_active {
                wave_has_any_blur(lyrics.elapsed_secs, wave_in_count, false)
            } else {
                kin_in.alpha > 0.01 && kin_in.blur_sigma > 0.06
            };

        let mut prepared_lyric_out: Option<(ID2D1Bitmap1, f32, f32)> = None;
        let mut prepared_lyric_in: Option<(ID2D1Bitmap1, f32, f32)> = None;

        if pre_blur_out || pre_blur_in {
            let live_lane_w = if let Some(lane) = side_lyric_lane {
                lane.w
            } else if let Some(hdr) = &header {
                let lane_left = hdr.art.x + hdr.art.w + LYRIC_GAP_LEFT;
                let lane_right = if cfg.show_visualizer {
                    hdr.visualizer.x - LYRIC_GAP_RIGHT_VIZ
                } else {
                    slide_pill.x + slide_pill.w - LYRIC_GAP_RIGHT_PLAIN
                };
                lane_right - lane_left
            } else {
                0.0
            }
            .max(32.0);
            let lyric_bmp_w_dip = live_lane_w + LYRIC_BLUR_PAD_X * 2.0;
            let scale = self.dpi / 96.0;
            let px_w = ((lyric_bmp_w_dip * scale).ceil() as u32).clamp(32, 12288);
            let px_h = ((LYRIC_BLUR_LANE_H * scale).ceil() as u32).clamp(16, 256);

            if self.lyric_blur_effect_out.is_none() {
                self.lyric_blur_effect_out = gpu.create_gaussian_blur_effect(dc).ok();
            }
            if self.lyric_blur_effect_in.is_none() {
                self.lyric_blur_effect_in = gpu.create_gaussian_blur_effect(dc).ok();
            }
            if self.lyric_blur_effect_out.is_some() && self.lyric_blur_effect_in.is_some() {
                // Reuse existing tiny lyric bitmaps if large enough; grow only when needed.
                let need_realloc = self.lyric_blur_out.is_none()
                    || self.lyric_blur_in.is_none()
                    || px_w > self.lyric_blur_px_size.0
                    || px_h != self.lyric_blur_px_size.1;
                if need_realloc {
                    let alloc_w = ((px_w.max(self.lyric_blur_px_size.0) + 255) & !255)
                        .clamp(256, 12288);
                    self.lyric_blur_out = gpu.create_offscreen_bitmap(dc, alloc_w, px_h, self.dpi).ok();
                    self.lyric_blur_in = gpu.create_offscreen_bitmap(dc, alloc_w, px_h, self.dpi).ok();
                    if self.lyric_blur_out.is_some() && self.lyric_blur_in.is_some() {
                        self.lyric_blur_px_size = (alloc_w, px_h);
                    } else {
                        self.lyric_blur_px_size = (0, 0);
                    }
                }

                let tone = if cfg.is_dark_effective() { 0.97 } else { 0.09 };
                let center_x = lyric_bmp_w_dip * 0.5;
                if pre_blur_out {
                    if let Some(bmp) = self.lyric_blur_out.clone() {
                        if wave_blur_active {
                            if self.render_lyric_wave_to_offscreen(
                                dc,
                                &bmp,
                                lyrics.outgoing,
                                &self.wave_out_cache,
                                true,
                                lyrics.elapsed_secs,
                                tone,
                                0.97 * lyric_alpha,
                                center_x,
                                LYRIC_BLUR_LANE_H * 0.5,
                                lyrics.countdown_remaining,
                            ) {
                                prepared_lyric_out = Some((bmp, WAVE_BLUR_SIGMA, lyric_bmp_w_dip));
                            }
                        } else if self.render_lyric_slot_to_offscreen(
                            dc,
                            &bmp,
                            lyrics.outgoing,
                            tone,
                            0.97 * lyric_alpha * kin_out.alpha,
                            center_x,
                            LYRIC_BLUR_LANE_H * 0.5 + kin_out.dy,
                            lyrics.countdown_remaining,
                        ) {
                            prepared_lyric_out = Some((bmp, kin_out.blur_sigma, lyric_bmp_w_dip));
                        }
                    }
                }
                if pre_blur_in {
                    if let Some(bmp) = self.lyric_blur_in.clone() {
                        if wave_blur_active {
                            if self.render_lyric_wave_to_offscreen(
                                dc,
                                &bmp,
                                lyrics.current,
                                &self.wave_in_cache,
                                false,
                                lyrics.elapsed_secs,
                                tone,
                                0.97 * lyric_alpha,
                                center_x + lyrics.horizontal_offset,
                                LYRIC_BLUR_LANE_H * 0.5,
                                lyrics.countdown_remaining,
                            ) {
                                prepared_lyric_in = Some((bmp, WAVE_BLUR_SIGMA, lyric_bmp_w_dip));
                            }
                        } else if self.render_lyric_slot_to_offscreen(
                            dc,
                            &bmp,
                            lyrics.current,
                            tone,
                            0.97 * lyric_alpha * kin_in.alpha,
                            center_x + lyrics.horizontal_offset,
                            LYRIC_BLUR_LANE_H * 0.5 + kin_in.dy,
                            lyrics.countdown_remaining,
                        ) {
                            prepared_lyric_in = Some((bmp, kin_in.blur_sigma, lyric_bmp_w_dip));
                        }
                    }
                }
            }
        }

        // Pre-render soft blur layer for Xiaoyu's per-character speech wave (reuses lyric_blur_in
        // which is completely idle when no media is playing — zero extra VRAM, auto-expires after 5s).
        let mut prepared_xiaoyu_blur: Option<(ID2D1Bitmap1, f32, f32)> = None;
        let xiaoyu_compact_text_alpha = if side_mode {
            0.0
        } else {
            1.0 - smoothstep(0.05, 0.34, morph_t)
        };
        if toast.is_none() && !media.has_session && xiaoyu_compact_text_alpha > 0.01 {
            if let Some(xy) = xiaoyu {
                if let Some(greeting) = xy.greeting {
                    self.xiaoyu_wave_cache
                        .sync(gpu, &self.fmt_compact_lyric_leading, greeting);
                    let is_wave_anim = matches!(
                        xy.chat_wave,
                        XiaoyuChatWave::Entering | XiaoyuChatWave::Exiting
                    );
                    let is_outgoing = xy.chat_wave == XiaoyuChatWave::Exiting;
                    let char_count = self.xiaoyu_wave_cache.clusters.len();
                    if sigma == 0.0
                        && allow_blur
                        && !cfg.performance_mode
                        && is_wave_anim
                        && wave_has_any_blur(xy.chat_wave_elapsed, char_count, is_outgoing)
                    {
                        let bmp_w_dip =
                            self.xiaoyu_wave_cache.total_width.max(32.0) + LYRIC_BLUR_PAD_X * 2.0;
                        let scale = self.dpi / 96.0;
                        let px_w = ((bmp_w_dip * scale).ceil() as u32).clamp(32, 4096);
                        let px_h = ((LYRIC_BLUR_LANE_H * scale).ceil() as u32).clamp(16, 256);
                        if self.lyric_blur_effect_in.is_none() {
                            self.lyric_blur_effect_in = gpu.create_gaussian_blur_effect(dc).ok();
                        }
                        if self.lyric_blur_effect_in.is_some() {
                            let need_realloc = self.lyric_blur_in.is_none()
                                || px_w > self.lyric_blur_px_size.0
                                || px_h != self.lyric_blur_px_size.1;
                            if need_realloc {
                                let alloc_w = ((px_w.max(self.lyric_blur_px_size.0) + 127) & !127)
                                    .clamp(128, 4096);
                                self.lyric_blur_in =
                                    gpu.create_offscreen_bitmap(dc, alloc_w, px_h, self.dpi).ok();
                                if self.lyric_blur_in.is_some() {
                                    self.lyric_blur_px_size = (alloc_w, px_h);
                                }
                            }
                            if let Some(bmp) = self.lyric_blur_in.clone() {
                                let tone = if cfg.is_dark_effective() { 0.96 } else { 0.09 };
                                let center_x =
                                    LYRIC_BLUR_PAD_X + self.xiaoyu_wave_cache.total_width * 0.5;
                                if self.render_lyric_wave_to_offscreen(
                                    dc,
                                    &bmp,
                                    LyricContent::Text(greeting),
                                    &self.xiaoyu_wave_cache,
                                    is_outgoing,
                                    xy.chat_wave_elapsed,
                                    tone,
                                    0.95 * xiaoyu_compact_text_alpha,
                                    center_x,
                                    LYRIC_BLUR_LANE_H * 0.5,
                                    0.0,
                                ) {
                                    prepared_xiaoyu_blur =
                                        Some((bmp, WAVE_BLUR_SIGMA, bmp_w_dip));
                                }
                            }
                        }
                    }
                }
            }
        }

        // ========== ③ 内容绘制闭包 ==========
        // 把「内容」抽成闭包，是因为它要画两遍：模糊源离屏一次、主目标一次。
        // Draw the same layout in both modes. Only the enabled mode sends the content through
        // the blur effect, so it keeps the shared header and stable title measurement.
        let paint_content = |renderer: &mut Self| {
            if let Some(notif) = toast {
                renderer.draw_toast_content(dc, cfg, notif, pill);
                return;
            }
            if let Some(ref header) = side_header {
                renderer.draw_side_media_header(
                    dc,
                    cfg,
                    media,
                    spectrum_levels,
                    header,
                    panel_opacity,
                    cover_transition,
                    has_lyric,
                );
                if let Some(lane) =
                    side_lyric_lane.filter(|lane| lane.w >= 32.0 && has_lyric && lyric_alpha > 0.01)
                {
                    let tone = if cfg.is_dark_effective() { 0.97 } else { 0.09 };
                    let clip = header.lyric_clip.d2d();
                    renderer.draw_lyric_lane(
                        dc,
                        lyrics,
                        kin_out,
                        kin_in,
                        prepared_lyric_out.as_ref(),
                        prepared_lyric_in.as_ref(),
                        lane,
                        clip,
                        tone,
                        lyric_alpha,
                    );
                }
            } else if let Some(ref header) = header {
                renderer.draw_media_header(
                    dc,
                    cfg,
                    media,
                    spectrum_levels,
                    header,
                    slide_pill,
                    metadata,
                    cover_transition,
                    lyrics,
                    kin_out,
                    kin_in,
                    prepared_lyric_out.as_ref(),
                    prepared_lyric_in.as_ref(),
                );
            } else if let Some(xy) = xiaoyu {
                // Single continuous Xiaoyu glides & scales seamlessly across compact <-> expanded
                // inside `paint_content` so Gaussian transition blur wraps it uniformly with zero flash!
                let is_dark = cfg.is_dark_effective();
                renderer
                    .xiaoyu_renderer
                    .draw(dc, &renderer.solid_brush, xy, is_dark, 1.0);
                let compact_text_alpha = xiaoyu_compact_text_alpha;
                if compact_text_alpha > 0.01 {
                    renderer.draw_xiaoyu_compact_greeting(
                        dc,
                        cfg,
                        pill,
                        xy,
                        compact_text_alpha,
                        prepared_xiaoyu_blur.as_ref(),
                    );
                }
            } else {
                let compact_alpha = (1.0 - panel_opacity) * (1.0 - smoothstep(0.38, 0.82, morph_t));
                if !side_mode && compact_alpha > 0.01 && cfg.idle_content == IdleContent::Time {
                    renderer.draw_idle_clock(dc, cfg, pill, compact_alpha);
                }
            }
            if panel_opacity > 0.01 {
                renderer.draw_expanded_content(
                    dc,
                    cfg,
                    media,
                    slide_pill,
                    panel_opacity,
                    hover_target,
                    pressed_target,
                    seek_preview,
                    xiaoyu,
                    idle_expanded_width,
                );
                if media.has_session {
                    renderer.draw_session_pager_bars(
                        dc,
                        cfg,
                        slide_pill,
                        panel_opacity,
                        hover_target,
                        pressed_target,
                    );
                }
            }
        };

        // ========== ④ 形态过渡的整幅模糊 ==========
        // 只有 sigma > 0 时才多付一次离屏 + 一次高斯模糊；否则直接走主目标。
        unsafe {
            let mut blurred_source = None;
            if sigma > 0.0
                && (media.has_session
                    || (!side_mode && cfg.idle_content == IdleContent::Time)
                    || xiaoyu.is_some()
                    || panel_opacity > 0.01)
            {
                if self.blur_effect.is_none() {
                    self.blur_effect = gpu.create_gaussian_blur_effect(dc).ok();
                }
                if self.offscreen_content.is_none() && self.blur_effect.is_some() {
                    let size = main_target.GetPixelSize();
                    self.offscreen_content = gpu
                        .create_offscreen_bitmap(dc, size.width, size.height, self.dpi)
                        .ok();
                }
                if let Some(bitmap) = self.offscreen_content.clone() {
                    dc.SetTarget(&bitmap);
                    dc.BeginDraw();
                    dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                    dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                    dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
                    paint_content(self);
                    if dc.EndDraw(None, None).is_ok() {
                        blurred_source = Some(bitmap);
                    }
                }
            }

            // ========== ⑤ 主交换链：壳体 → 裁剪 → 内容 → 描边 ==========
            // Main SwapChain Pass
            dc.SetTarget(main_target);
            dc.BeginDraw();
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            if !liquid_glass_prepass {
                dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
            }

            // 轮廓裁剪：若合成器已裁好胶囊形状就跳过；否则用圆角几何（或侧边复合几何）
            // 推入一个几何遮罩图层，让后续所有绘制都被限制在轮廓内。
            // Let the compositor apply one antialiased silhouette to the completed
            // backdrop and swap chain. The Direct2D fallback uses the same shape.
            let padding = 2.0 * 96.0 / self.dpi;
            let outline_bounds = self.layout.outline_bounds();
            let fill = D2D_RECT_F {
                left: outline_bounds.x - padding,
                top: outline_bounds.y - padding,
                right: outline_bounds.x + outline_bounds.w + padding,
                bottom: outline_bounds.y + outline_bounds.h + padding,
            };
            let mut clip = None;
            if !compositor_clips_pill {
                let key = (
                    pill.x.to_bits(),
                    pill.y.to_bits(),
                    pill.w.to_bits(),
                    pill.h.to_bits(),
                    corner_r.to_bits(),
                );
                let geometry = if side_mode {
                    side_geometry.cloned()
                } else {
                    if key != self.cached_clip_key || self.cached_clip_geo.is_none() {
                        self.cached_clip_geo = build_rounded_rect_geometry(dc, pill, corner_r).ok();
                        self.cached_clip_key = key;
                    }
                    self.cached_clip_geo.clone().map(Into::into)
                };
                if let Some(geometry) = geometry {
                    let params = geometry_clip(fill, geometry, 1.0);
                    dc.PushLayer(&params, None);
                    clip = Some(params);
                }
            }

            // 背景 / 亚克力层：按材质填充壳体，并叠加封面取色光晕。
            self.draw_pill_shell(
                dc,
                cfg,
                pill,
                corner_r,
                fill,
                clip.is_some() || compositor_clips_pill,
                liquid_glass_prepass,
                media.has_session,
                side_header.as_ref().map(|header| D2D_POINT_2F {
                    x: header.art.x + header.art.w * 0.5,
                    y: header.art.y + header.art.h * 0.5,
                }),
            );

            // 内容层：分页滑动的透明度包一层 layer；有模糊源则画模糊版，否则直接画清晰版。
            if page_opacity > 0.005 {
                let pushed_opacity = page_opacity < 0.995;
                if pushed_opacity {
                    let params = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: fill,
                        opacity: page_opacity.clamp(0.0, 1.0),
                        ..Default::default()
                    };
                    dc.PushLayer(&params, None);
                }
                let drew_blur = blurred_source
                    .as_ref()
                    .is_some_and(|source| self.composite_blurred_bitmap(dc, source, sigma));
                if !drew_blur {
                    paint_content(self);
                }
                if pushed_opacity {
                    dc.PopLayer();
                }
                if drew_blur {
                    self.morph_blur_last_used_at = Instant::now();
                }
                if prepared_lyric_out.is_some()
                    || prepared_lyric_in.is_some()
                    || prepared_xiaoyu_blur.is_some()
                {
                    self.lyric_blur_last_used_at = Instant::now();
                }
            }

            // 收尾：亚克力描边。Direct2D 描边以路径为中心，这里把外缘对齐到胶囊轮廓，
            // 因此只画出内半侧（侧边形态用几何描边，宽度加倍来补偿被裁掉的一半）。
            if cfg.material == GlassMaterial::Acrylic
                && cfg.acrylic_border
                && cfg.acrylic_border_opacity_percent > 0
            {
                // Direct2D centers the stroke on its path. Keep its outer edge on
                // the pill silhouette shared by the compositor and HWND region.
                let width = 1.25 * 96.0 / self.dpi;
                let inset = width * 0.5;
                let radius = (corner_r.min(pill.w * 0.5).min(pill.h * 0.5) - inset).max(0.0);
                let outline = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: pill.x + inset,
                        top: pill.y + inset,
                        right: pill.x + pill.w - inset,
                        bottom: pill.y + pill.h - inset,
                    },
                    radiusX: radius,
                    radiusY: radius,
                };
                let opacity = cfg.acrylic_border_opacity_percent as f32 / 100.0;
                self.solid_brush.SetColor(&rgba(1.0, 1.0, 1.0, opacity));
                if let Some(geometry) = side_geometry {
                    // The silhouette clip keeps only the inner half of this stroke.
                    dc.DrawGeometry(geometry, &self.solid_brush, width * 2.0, None);
                } else if !side_mode {
                    dc.DrawRoundedRectangle(&outline, &self.solid_brush, width, None);
                }
            }

            if let Some(mut params) = clip {
                dc.PopLayer();
                std::mem::ManuallyDrop::drop(&mut params.geometricMask);
            }

            let _ = dc.EndDraw(None, None);
        }
    }

    /// Composites a pre-rendered offscreen GPU bitmap through the Gaussian blur effect.
    fn composite_blurred_bitmap(
        &self,
        dc: &ID2D1DeviceContext5,
        source: &ID2D1Bitmap1,
        sigma: f32,
    ) -> bool {
        unsafe {
            let Some(effect) = &self.blur_effect else { return false };
            effect.SetInput(0, source, true);
            let _ = set_effect_f32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                sigma,
            );
            let _ = set_effect_u32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32,
                D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED.0 as u32,
            );
            let _ = set_effect_u32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32,
                D2D1_BORDER_MODE_SOFT.0 as u32,
            );

            let Ok(output) = effect.GetOutput() else {
                return false;
            };
            dc.DrawImage(
                &output,
                None,
                None,
                D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            true
        }
    }

    /// Paints the themed pill surface and optional album-cover glow.
    #[allow(clippy::too_many_arguments)]
    fn draw_pill_shell(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        pill: Rect,
        radius: f32,
        fill: D2D_RECT_F,
        clipped: bool,
        liquid_glass_prepass: bool,
        has_media: bool,
        side_cover_center: Option<D2D_POINT_2F>,
    ) {
        let is_dark = cfg.is_dark_effective();
        unsafe {
            let fill_shell = |brush: &ID2D1Brush| {
                if clipped {
                    dc.FillRectangle(&fill, brush);
                } else {
                    dc.FillRoundedRectangle(
                        &D2D1_ROUNDED_RECT {
                            rect: pill.d2d(),
                            radiusX: radius,
                            radiusY: radius,
                        },
                        brush,
                    );
                }
            };

            match cfg.material {
                GlassMaterial::Solid => {
                    let solid_a = cfg.solid_opacity.clamp(0.05, 1.0);
                    if is_dark {
                        self.solid_brush.SetColor(&rgba(0.055, 0.055, 0.065, solid_a));
                    } else {
                        self.solid_brush.SetColor(&rgba(0.955, 0.955, 0.965, solid_a));
                    }
                    fill_shell(&self.solid_brush);
                }
                GlassMaterial::Acrylic => {
                    let base_a = (cfg.glass_opacity * 0.80).clamp(0.30, 0.90);
                    if is_dark {
                        self.solid_brush
                            .SetColor(&rgba(0.065, 0.065, 0.078, base_a));
                    } else {
                        self.solid_brush
                            .SetColor(&rgba(0.955, 0.960, 0.970, base_a));
                    }
                    fill_shell(&self.solid_brush);
                }
                GlassMaterial::LiquidGlass => {
                    if !liquid_glass_prepass {
                        let a = if cfg.liquid_glass_bg_enabled {
                            cfg.liquid_glass_bg_opacity.max(0.24)
                        } else {
                            0.18
                        };
                        if is_dark {
                            self.solid_brush.SetColor(&rgba(0.04, 0.045, 0.055, a));
                        } else {
                            self.solid_brush.SetColor(&rgba(0.96, 0.97, 0.99, a));
                        }
                        fill_shell(&self.solid_brush);
                    }
                }
            }

            // Optional subtle album cover ambient glow inside the pill
            if has_media && cfg.accent_from_cover && !cfg.performance_mode {
                let [ar, ag, ab] = self.target_accent_rgb;
                let glow_alpha = if is_dark {
                    match cfg.material {
                        GlassMaterial::Acrylic => 0.16,
                        GlassMaterial::Solid => 0.13,
                        GlassMaterial::LiquidGlass => 0.11,
                    }
                } else {
                    0.12
                };
                let key = [ar, ag, ab, glow_alpha].map(f32::to_bits);
                if self.background_glow.as_ref().is_none_or(|(cached, _)| *cached != key) {
                    let stops = [
                        D2D1_GRADIENT_STOP { position: 0.0, color: rgba(ar, ag, ab, glow_alpha) },
                        D2D1_GRADIENT_STOP { position: 1.0, color: rgba(ar, ag, ab, 0.0) },
                    ];
                    self.background_glow = make_radial_brush(
                        dc, 0.0, 0.0, 1.0, 1.0, &stops,
                    ).ok().map(|brush| (key, brush));
                }
                if let Some((_, brush)) = &self.background_glow {
                    brush.SetOpacity(1.0 - self.cover_glow_transition);
                    brush.SetCenter(side_cover_center.unwrap_or(D2D_POINT_2F {
                        x: pill.x + 48.0,
                        y: pill.y + pill.h * 0.45,
                    }));
                    brush.SetRadiusX(pill.w * 0.50);
                    brush.SetRadiusY(pill.h * 0.90);
                    fill_shell(brush);
                }
            } else {
                self.background_glow = None;
            }
        }
    }
    /// 空闲时钟：居中绘制当前时间，透明度跟随紧凑态淡入淡出。
    fn draw_idle_clock(&self, dc: &ID2D1DeviceContext5, cfg: &AppConfig, pill: Rect, alpha: f32) {
        let (clock, _) = current_local_time_strings(cfg.use_24h_time);
        let tone = if cfg.is_dark_effective() { 0.96 } else { 0.09 };
        let center_x = pill.x + pill.w * 0.5;
        unsafe {
            self.solid_brush
                .SetColor(&rgba(tone, tone, tone, 0.95 * alpha));
        }
        draw_text(
            dc,
            &clock,
            &self.fmt_idle_time,
            D2D_RECT_F {
                left: center_x - 500.0,
                top: pill.y,
                right: center_x + 500.0,
                bottom: pill.y + pill.h,
            },
            &self.solid_brush,
        );
    }

    /// 紧凑态的小语问候语：静止时直绘，进出场时按字符波浪绘制（可复用预渲染模糊层）。
    #[allow(clippy::too_many_arguments)]
    fn draw_xiaoyu_compact_greeting(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        pill: Rect,
        frame: &XiaoyuFrame,
        alpha: f32,
        prepared_blur: Option<&(ID2D1Bitmap1, f32, f32)>,
    ) {
        let Some(greeting) = frame.greeting else {
            return;
        };
        if frame.chat_wave == XiaoyuChatWave::None || alpha <= 0.01 {
            return;
        }
        let is_dark = cfg.is_dark_effective();
        let tone = if is_dark { 0.96 } else { 0.09 };
        let start_x = pill.x + 42.0;
        let lane_right = (pill.x + pill.w - 8.0).max(start_x + 1.0);
        let center_y = pill.y + pill.h * 0.5;

        unsafe {
            dc.PushAxisAlignedClip(
                &D2D_RECT_F {
                    left: pill.x + 36.0,
                    top: pill.y,
                    right: lane_right,
                    bottom: pill.y + pill.h,
                },
                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        match frame.chat_wave {
            XiaoyuChatWave::None => {}
            XiaoyuChatWave::Holding => {
                unsafe {
                    self.solid_brush
                        .SetColor(&rgba(tone, tone, tone, 0.95 * alpha));
                }
                if self.cached_xiaoyu_greeting != greeting {
                    self.cached_xiaoyu_greeting = greeting;
                    self.cached_xiaoyu_greeting_utf16.clear();
                    self.cached_xiaoyu_greeting_utf16
                        .extend(greeting.encode_utf16());
                }
                draw_text_utf16_no_snap(
                    dc,
                    &self.cached_xiaoyu_greeting_utf16,
                    &self.fmt_compact_lyric_leading,
                    D2D_RECT_F {
                        left: start_x,
                        top: pill.y + LYRIC_TEXT_OPTICAL_Y_OFFSET,
                        right: start_x + 2000.0,
                        bottom: pill.y + pill.h + LYRIC_TEXT_OPTICAL_Y_OFFSET,
                    },
                    &self.solid_brush,
                );
            }
            XiaoyuChatWave::Entering | XiaoyuChatWave::Exiting => {
                let is_outgoing = frame.chat_wave == XiaoyuChatWave::Exiting;
                let center_x = start_x + self.xiaoyu_wave_cache.total_width * 0.5;
                let drew_blur = if let Some((bmp, blur_sigma, bmp_w_dip)) = prepared_blur {
                    Self::composite_lyric_blurred(
                        self.lyric_blur_effect_in.as_ref(),
                        dc,
                        bmp,
                        *blur_sigma,
                        *bmp_w_dip,
                        start_x - LYRIC_BLUR_PAD_X,
                        center_y - LYRIC_BLUR_LANE_H * 0.5,
                    )
                } else {
                    false
                };
                let pass = if drew_blur {
                    WaveBlurPass::CrispOnly
                } else {
                    WaveBlurPass::All
                };
                self.draw_lyric_wave_slot(
                    dc,
                    LyricContent::Text(greeting),
                    &self.xiaoyu_wave_cache,
                    is_outgoing,
                    frame.chat_wave_elapsed,
                    tone,
                    0.95 * alpha,
                    center_x,
                    center_y,
                    0.0,
                    pass,
                );
            }
        }

        unsafe {
            dc.PopAxisAlignedClip();
        }
    }

    /// 把单个歌词槽渲染到离屏位图，供稍后经高斯模糊合成；返回是否成功结束绘制。
    #[allow(clippy::too_many_arguments)]
    fn render_lyric_slot_to_offscreen(
        &self,
        dc: &ID2D1DeviceContext5,
        target: &ID2D1Bitmap1,
        slot: LyricContent<'_>,
        tone: f32,
        alpha: f32,
        center_x: f32,
        center_y: f32,
        countdown_remaining: f32,
    ) -> bool {
        unsafe {
            dc.SetTarget(target);
            dc.BeginDraw();
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
            self.draw_lyric_slot_direct(dc, slot, tone, alpha, center_x, center_y, countdown_remaining);
            dc.EndDraw(None, None).is_ok()
        }
    }

    /// 在给定中心点直绘一个歌词槽：文本用 DirectWrite 无对齐吸附绘制，倒计时交给圆点绘制。
    #[allow(clippy::too_many_arguments)]
    fn draw_lyric_slot_direct(
        &self,
        dc: &ID2D1DeviceContext5,
        slot: LyricContent<'_>,
        tone: f32,
        alpha: f32,
        center_x: f32,
        center_y: f32,
        countdown_remaining: f32,
    ) {
        if alpha <= 0.005 {
            return;
        }
        match slot {
            LyricContent::Empty => {}
            LyricContent::Text(text) => {
                unsafe {
                    self.solid_brush.SetColor(&rgba(tone, tone, tone, alpha));
                }
                let text_cy = center_y + LYRIC_TEXT_OPTICAL_Y_OFFSET;
                let cached = self.cached_lyric_text == text;
                let half_width = if cached {
                    (self.cached_lyric_width * 0.5 + 2.0).max(3000.0)
                } else {
                    3000.0
                };
                let rect = D2D_RECT_F {
                    left: center_x - half_width,
                    top: text_cy - 8.5,
                    right: center_x + half_width,
                    bottom: text_cy + 8.5,
                };
                if cached {
                    draw_text_utf16_no_snap(
                        dc,
                        &self.cached_lyric_utf16,
                        &self.fmt_compact_lyric,
                        rect,
                        &self.solid_brush,
                    );
                } else {
                    draw_text_no_snap(dc, text, &self.fmt_compact_lyric, rect, &self.solid_brush);
                }
            }
            LyricContent::Countdown => {
                self.draw_ktv_countdown_dots(dc, tone, alpha, center_x, center_y, countdown_remaining);
            }
        }
    }

    /// Draws KTV-style 3-dot vocal entry countdown (`● ● ●` -> `● ● ○` -> `● ○ ○`).
    fn draw_ktv_countdown_dots(
        &self,
        dc: &ID2D1DeviceContext5,
        tone: f32,
        alpha: f32,
        center_x: f32,
        center_y: f32,
        remaining_secs: f32,
    ) {
        let window = crate::lyrics::COUNTDOWN_WINDOW_SECS as f32;
        let beat = (window / 3.0).max(0.1);
        let spacing = 10.5_f32;
        let base_r = 2.6_f32;

        // Dots 0, 1, 2 represent 1s, 2s, 3s remaining (extinguishing smoothly right-to-left: 3 -> 2 -> 1 -> SING)
        for i in 0..3 {
            let dot_end = (i as f32) * beat;
            let dot_start = dot_end + beat;
            // Lit while remaining_secs > dot_end; smoothly dims during its beat or stays bright until its turn
            let (dot_alpha, scale) = if remaining_secs >= dot_start {
                // Waiting beat (still fully lit)
                (0.92, 1.0)
            } else if remaining_secs > dot_end {
                // Active countdown beat: gentle rhythmic pulse then smooth fade
                let local_p = clamp01((dot_start - remaining_secs) / beat);
                let pulse = 1.0 + 0.16 * (1.0 - local_p).powi(2);
                let fade = lerp(0.96, 0.24, smoothstep(0.60, 1.0, local_p));
                (fade, pulse)
            } else {
                // Already counted down (soft dimmed dot)
                (0.22, 0.86)
            };

            let x = center_x + ((i as f32) - 1.0) * spacing;
            let r = base_r * scale;
            unsafe {
                self.solid_brush
                    .SetColor(&rgba(tone, tone, tone, alpha * dot_alpha));
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x, y: center_y },
                        radiusX: r,
                        radiusY: r,
                    },
                    &self.solid_brush,
                );
            }
        }
    }

    /// Pre-renders the blurred portion of a per-character wave onto a dedicated offscreen bitmap.
    #[allow(clippy::too_many_arguments)]
    fn render_lyric_wave_to_offscreen(
        &self,
        dc: &ID2D1DeviceContext5,
        target: &ID2D1Bitmap1,
        slot: LyricContent<'_>,
        cache: &CachedWaveLayout,
        is_outgoing: bool,
        elapsed: f32,
        tone: f32,
        base_alpha: f32,
        center_x: f32,
        center_y: f32,
        countdown_remaining: f32,
    ) -> bool {
        unsafe {
            dc.SetTarget(target);
            dc.BeginDraw();
            dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
            let drew_any = self.draw_lyric_wave_slot(
                dc,
                slot,
                cache,
                is_outgoing,
                elapsed,
                tone,
                base_alpha,
                center_x,
                center_y,
                countdown_remaining,
                WaveBlurPass::BlurOnly,
            );
            dc.EndDraw(None, None).is_ok() && drew_any
        }
    }

    /// Renders a staggered per-character spring ribbon (SlideWave / SlideWaveBlur) for outgoing or incoming lyrics/dots.
    /// Returns true if at least one character or dot was drawn.
    #[allow(clippy::too_many_arguments)]
    fn draw_lyric_wave_slot(
        &self,
        dc: &ID2D1DeviceContext5,
        slot: LyricContent<'_>,
        cache: &CachedWaveLayout,
        is_outgoing: bool,
        elapsed: f32,
        tone: f32,
        base_alpha: f32,
        center_x: f32,
        center_y: f32,
        countdown_remaining: f32,
        pass: WaveBlurPass,
    ) -> bool {
        if base_alpha <= 0.005 {
            return false;
        }
        let mut drew_any = false;
        match slot {
            LyricContent::Empty => {}
            LyricContent::Text(_) => {
                let count = cache.clusters.len();
                if count == 0 {
                    return false;
                }
                let start_x = center_x - cache.total_width * 0.5;
                let text_cy = center_y + LYRIC_TEXT_OPTICAL_Y_OFFSET;
                for (i, cluster) in cache.clusters.iter().enumerate() {
                    let (dy, char_alpha, blur_w) = if is_outgoing {
                        wave_char_outgoing(elapsed, i, count)
                    } else {
                        wave_char_incoming(elapsed, i, count)
                    };
                    let pass_w = match pass {
                        WaveBlurPass::All => 1.0,
                        WaveBlurPass::CrispOnly => 1.0 - blur_w,
                        WaveBlurPass::BlurOnly => blur_w,
                    };
                    let final_a = base_alpha * char_alpha * pass_w;
                    if final_a <= 0.006 {
                        continue;
                    }
                    let slice = &cache.wide[cluster.utf16_start..cluster.utf16_end];
                    // Skip whitespace-only clusters (no visible ink)
                    if slice.iter().all(|&u| u == b' ' as u16 || u == 0x3000) {
                        continue;
                    }
                    unsafe {
                        self.solid_brush.SetColor(&rgba(tone, tone, tone, final_a));
                    }
                    draw_text_utf16_no_snap(
                        dc,
                        slice,
                        &self.fmt_compact_lyric_leading,
                        D2D_RECT_F {
                            left: start_x + cluster.x_offset,
                            top: text_cy - 8.5 + dy,
                            right: start_x + cluster.x_offset + cluster.width + 8.0,
                            bottom: text_cy + 8.5 + dy,
                        },
                        &self.solid_brush,
                    );
                    drew_any = true;
                }
            }
            LyricContent::Countdown => {
                let window = crate::lyrics::COUNTDOWN_WINDOW_SECS as f32;
                let beat = (window / 3.0).max(0.1);
                let spacing = 10.5_f32;
                let base_r = 2.6_f32;
                for i in 0..3 {
                    let (dy, dot_wave_a, blur_w) = if is_outgoing {
                        wave_char_outgoing(elapsed, i, 3)
                    } else {
                        wave_char_incoming(elapsed, i, 3)
                    };
                    let pass_w = match pass {
                        WaveBlurPass::All => 1.0,
                        WaveBlurPass::CrispOnly => 1.0 - blur_w,
                        WaveBlurPass::BlurOnly => blur_w,
                    };
                    let dot_end = (i as f32) * beat;
                    let dot_start = dot_end + beat;
                    let (dot_alpha, scale) = if countdown_remaining >= dot_start {
                        (0.92, 1.0)
                    } else if countdown_remaining > dot_end {
                        let local_p = clamp01((dot_start - countdown_remaining) / beat);
                        let pulse = 1.0 + 0.16 * (1.0 - local_p).powi(2);
                        let fade = lerp(0.96, 0.24, smoothstep(0.60, 1.0, local_p));
                        (fade, pulse)
                    } else {
                        (0.22, 0.86)
                    };
                    let final_a = base_alpha * dot_wave_a * dot_alpha * pass_w;
                    if final_a <= 0.006 {
                        continue;
                    }
                    let x = center_x + ((i as f32) - 1.0) * spacing;
                    let r = base_r * scale;
                    unsafe {
                        self.solid_brush.SetColor(&rgba(tone, tone, tone, final_a));
                        dc.FillEllipse(
                            &D2D1_ELLIPSE {
                                point: D2D_POINT_2F { x, y: center_y + dy },
                                radiusX: r,
                                radiusY: r,
                            },
                            &self.solid_brush,
                        );
                    }
                    drew_any = true;
                }
            }
        }
        drew_any
    }

    /// 把模糊层合成回主目标：只取实际宽度，避免整块二次幂位图参与模糊采样。
    fn composite_lyric_blurred(
        effect: Option<&ID2D1Effect>,
        dc: &ID2D1DeviceContext5,
        source: &ID2D1Bitmap1,
        sigma: f32,
        src_w_dip: f32,
        dest_x: f32,
        dest_y: f32,
    ) -> bool {
        unsafe {
            let Some(effect) = effect else { return false };
            effect.SetInput(0, source, true);
            let _ = set_effect_f32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                sigma,
            );
            let _ = set_effect_u32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32,
                D2D1_GAUSSIANBLUR_OPTIMIZATION_SPEED.0 as u32,
            );
            let _ = set_effect_u32(
                effect,
                D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32,
                D2D1_BORDER_MODE_HARD.0 as u32,
            );
            let Ok(output) = effect.GetOutput() else {
                return false;
            };
            // Restrict Gaussian blur shader dispatch strictly to the active lyric width
            // instead of blurring the entire power-of-two backing bitmap.
            let src_rect = D2D_RECT_F {
                left: 0.0,
                top: 0.0,
                right: src_w_dip,
                bottom: LYRIC_BLUR_LANE_H,
            };
            let target_pt = D2D_POINT_2F { x: dest_x, y: dest_y };
            dc.DrawImage(
                &output,
                Some(&target_pt),
                Some(&src_rect),
                D2D1_INTERPOLATION_MODE_LINEAR,
                D2D1_COMPOSITE_MODE_SOURCE_OVER,
            );
            true
        }
    }

    /// 横向岛屿的媒体头：封面、可视化条、紧凑歌词轨、标题与艺术家，全部按 morph 插值。
    #[allow(clippy::too_many_arguments)]
    fn draw_media_header(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        spectrum_levels: [f32; SPECTRUM_BANDS],
        header: &MediaHeader,
        pill: Rect,
        metadata: &str,
        cover_transition: f32,
        lyrics: LyricRenderState<'_>,
        kin_out: LyricLayerKinematics,
        kin_in: LyricLayerKinematics,
        blurred_lyric_out: Option<&(ID2D1Bitmap1, f32, f32)>,
        blurred_lyric_in: Option<&(ID2D1Bitmap1, f32, f32)>,
    ) {
        let is_dark = cfg.is_dark_effective();
        let t = header.progress;
        self.draw_album_art(
            dc,
            header.art,
            lerp(COMPACT_ART_RADIUS, 16.0, t),
            header.cover_opacity(media.is_playing, cover_transition),
            is_dark,
        );

        if cfg.show_visualizer {
            self.draw_visualizer(
                dc,
                header.visualizer.x,
                header.visualizer.y,
                header.visualizer.w,
                lerp(COMPACT_VIZ_H, 14.0, t),
                media.is_playing,
                spectrum_levels,
                1.0,
                is_dark,
            );
        }

        let tone = if is_dark { 0.97 } else { 0.09 };
        let lyric_active =
            !lyrics.current.is_empty() || (lyrics.transitioning && !lyrics.outgoing.is_empty());
        let compact_lyric_alpha = if lyric_active {
            1.0 - smoothstep(0.04, 0.36, t)
        } else {
            0.0
        };

        // Compact-only real-time synced lyric / KTV countdown (NEVER shown in expanded state!)
        if compact_lyric_alpha > 0.01 {
            let lane_left = header.art.x + header.art.w + LYRIC_GAP_LEFT;
            let lane_right = if cfg.show_visualizer {
                header.visualizer.x - LYRIC_GAP_RIGHT_VIZ
            } else {
                pill.x + pill.w - LYRIC_GAP_RIGHT_PLAIN
            };
            if lane_right > lane_left + 1.0 {
                // Keep soft blur halo strictly between album art and visualizer
                let clip_left = header.art.x + header.art.w + 1.5;
                let clip_right = if cfg.show_visualizer {
                    header.visualizer.x - 1.5
                } else {
                    pill.x + pill.w - 2.0
                };
                let clip_rect = D2D_RECT_F {
                    left: clip_left,
                    top: pill.y + 1.0,
                    right: clip_right.max(clip_left + 1.0),
                    bottom: pill.y + pill.h - 1.0,
                };
                let lane = Rect {
                    x: lane_left,
                    y: pill.y,
                    w: lane_right - lane_left,
                    h: 28.0,
                };
                self.draw_lyric_lane(
                    dc,
                    lyrics,
                    kin_out,
                    kin_in,
                    blurred_lyric_out,
                    blurred_lyric_in,
                    lane,
                    clip_rect,
                    tone,
                    compact_lyric_alpha,
                );
            }
        }

        // Song title:
        // Lock expanded title's DirectWrite layout box to the CONSTANT settled `expanded_title_lane`
        // so spring bounce/overshoot NEVER flip-flops "..." truncation ("一二三四" <-> "一二三...").
        let title_str = media.title.trim();
        if !title_str.is_empty() && header.title.w > 0.0 {
            let expanded_layout_w = header.expanded_title_lane / 1.2;
            let title_clip = D2D_RECT_F {
                left: header.title.x,
                top: pill.y + 1.0,
                right: header.title.x + header.title.w,
                bottom: pill.y + pill.h - 1.0,
            };
            if lyric_active {
                let exp_alpha = smoothstep(0.18, 0.56, t);
                if exp_alpha > 0.01 {
                    let scale = header.title_scale;
                    unsafe {
                        dc.PushAxisAlignedClip(&title_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                        self.solid_brush
                            .SetColor(&rgba(tone, tone, tone, 0.97 * exp_alpha));
                        let transform = Matrix3x2 {
                            M11: scale,
                            M22: scale,
                            M31: header.title.x,
                            M32: header.title.y,
                            ..Matrix3x2::identity()
                        };
                        dc.SetTransform(&transform);
                        draw_text(
                            dc,
                            title_str,
                            &self.fmt_compact_title,
                            D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: expanded_layout_w,
                                bottom: 17.0,
                            },
                            &self.solid_brush,
                        );
                        dc.SetTransform(&identity_matrix());
                        dc.PopAxisAlignedClip();
                    }
                }
            } else {
                // Non-lyric mode: crossfade compact full title <-> fixed-width expanded title if title
                // overflows expanded lane, eliminating any mid-morph ellipsis flip-flop.
                let will_ellipsize_in_expanded = self.cached_title_text == title_str
                    && self.cached_title_width * 1.2 > header.expanded_title_lane - 1.0;
                let scale = header.title_scale;
                unsafe {
                    dc.PushAxisAlignedClip(&title_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                    let transform = Matrix3x2 {
                        M11: scale,
                        M22: scale,
                        M31: header.title.x,
                        M32: header.title.y,
                        ..Matrix3x2::identity()
                    };
                    dc.SetTransform(&transform);
                    if will_ellipsize_in_expanded && cfg.show_compact_title {
                        let compact_alpha = 1.0 - smoothstep(0.06, 0.36, t);
                        let exp_alpha = smoothstep(0.16, 0.48, t);
                        if compact_alpha > 0.01 {
                            self.solid_brush
                                .SetColor(&rgba(tone, tone, tone, 0.97 * compact_alpha));
                            draw_text(
                                dc,
                                title_str,
                                &self.fmt_compact_title,
                                D2D_RECT_F {
                                    left: 0.0,
                                    top: 0.0,
                                    right: (self.cached_title_width + 4.0).max(expanded_layout_w),
                                    bottom: 17.0,
                                },
                                &self.solid_brush,
                            );
                        }
                        if exp_alpha > 0.01 {
                            self.solid_brush
                                .SetColor(&rgba(tone, tone, tone, 0.97 * exp_alpha));
                            draw_text(
                                dc,
                                title_str,
                                &self.fmt_compact_title,
                                D2D_RECT_F {
                                    left: 0.0,
                                    top: 0.0,
                                    right: expanded_layout_w,
                                    bottom: 17.0,
                                },
                                &self.solid_brush,
                            );
                        }
                    } else {
                        let title_opacity = if cfg.show_compact_title {
                            1.0
                        } else {
                            smoothstep(0.18, 0.70, t)
                        };
                        if title_opacity > 0.01 {
                            self.solid_brush
                                .SetColor(&rgba(tone, tone, tone, 0.97 * title_opacity));
                            draw_text(
                                dc,
                                title_str,
                                &self.fmt_compact_title,
                                D2D_RECT_F {
                                    left: 0.0,
                                    top: 0.0,
                                    right: expanded_layout_w.max(header.title.w / scale),
                                    bottom: 17.0,
                                },
                                &self.solid_brush,
                            );
                        }
                    }
                    dc.SetTransform(&identity_matrix());
                    dc.PopAxisAlignedClip();
                }
            }
        }

        let artist_alpha = smoothstep(0.48, 0.92, t);
        if artist_alpha > 0.01 && !metadata.is_empty() && header.title.w > 0.0 {
            let color = if is_dark {
                rgba(0.76, 0.78, 0.84, 0.90 * artist_alpha)
            } else {
                rgba(0.34, 0.36, 0.42, 0.94 * artist_alpha)
            };
            let artist_clip = D2D_RECT_F {
                left: header.title.x,
                top: header.title.y + header.title.h,
                right: header.title.x + header.title.w,
                bottom: header.title.y + header.title.h + 16.0,
            };
            unsafe {
                dc.PushAxisAlignedClip(&artist_clip, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                self.solid_brush.SetColor(&color);
                draw_text(
                    dc,
                    metadata,
                    &self.fmt_exp_artist,
                    D2D_RECT_F {
                        left: header.title.x,
                        top: header.title.y + header.title.h,
                        right: header.title.x + header.expanded_title_lane,
                        bottom: header.title.y + header.title.h + 16.0,
                    },
                    &self.solid_brush,
                );
                dc.PopAxisAlignedClip();
            }
        }
    }

    /// 侧边（贴屏）形态的媒体头：封面与可视化条各占一行角位，无歌词时用歌名填充歌词轨。
    #[allow(clippy::too_many_arguments)]
    fn draw_side_media_header(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        levels: [f32; SPECTRUM_BANDS],
        header: &SideMediaHeader,
        alpha: f32,
        cover_transition: f32,
        has_lyric: bool,
    ) {
        let dark = cfg.is_dark_effective();
        self.draw_album_art(
            dc,
            header.art,
            COMPACT_ART_RADIUS,
            lerp(
                if media.is_playing { 1.0 } else { 0.65 },
                1.0,
                header.progress,
            ) * (1.0 - 0.25 * cover_transition),
            dark,
        );
        if cfg.show_visualizer {
            self.draw_visualizer(
                dc,
                header.viz.x,
                header.viz.y,
                header.viz.w,
                header.viz.h,
                media.is_playing,
                levels,
                1.0,
                dark,
            );
        }
        if !has_lyric && alpha > 0.01 && header.lyric_clip.w >= 12.0 {
            let tone = if dark { 0.97 } else { 0.09 };
            unsafe {
                self.solid_brush
                    .SetColor(&rgba(tone, tone, tone, 0.97 * alpha));
            }
            draw_text_no_snap(
                dc,
                media.title.trim(),
                &self.fmt_compact_lyric,
                header.lyric_clip.d2d(),
                &self.solid_brush,
            );
        }
    }

    /// 歌词轨道绘制：优先合成预渲染模糊层 + 清晰层，未预渲染时回落到直绘。
    ///
    /// 三种分支：波浪模式、普通过渡（离场/入场各一层）、静止单行。
    #[allow(clippy::too_many_arguments)]
    fn draw_lyric_lane(
        &self,
        dc: &ID2D1DeviceContext5,
        lyrics: LyricRenderState<'_>,
        kin_out: LyricLayerKinematics,
        kin_in: LyricLayerKinematics,
        blurred_lyric_out: Option<&(ID2D1Bitmap1, f32, f32)>,
        blurred_lyric_in: Option<&(ID2D1Bitmap1, f32, f32)>,
        lane: Rect,
        clip_rect: D2D_RECT_F,
        tone: f32,
        alpha: f32,
    ) {
        let lane_left = lane.x;
        let lane_center_x = lane.x + lane.w * 0.5;
        let incoming_x = lane_center_x + lyrics.horizontal_offset;
        let lane_center_y = lane.y + lane.h * 0.5;
        unsafe {
            dc.PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }

        if lyrics.transitioning
            && matches!(
                lyrics.transition_mode,
                LyricTransition::SlideWave | LyricTransition::SlideWaveBlur
            )
        {
            if !lyrics.outgoing.is_empty() {
                let drew_blur = lyrics.transition_mode == LyricTransition::SlideWaveBlur
                    && blurred_lyric_out.is_some_and(|(bmp, s, src_w)| {
                        Self::composite_lyric_blurred(
                            self.lyric_blur_effect_out.as_ref(),
                            dc,
                            bmp,
                            *s,
                            *src_w,
                            lane_left - LYRIC_BLUR_PAD_X,
                            lane.y,
                        )
                    });
                let pass = if drew_blur {
                    WaveBlurPass::CrispOnly
                } else {
                    WaveBlurPass::All
                };
                self.draw_lyric_wave_slot(
                    dc,
                    lyrics.outgoing,
                    &self.wave_out_cache,
                    true,
                    lyrics.elapsed_secs,
                    tone,
                    0.97 * alpha,
                    lane_center_x,
                    lane_center_y,
                    lyrics.countdown_remaining,
                    pass,
                );
            }
            if !lyrics.current.is_empty() {
                let drew_blur = lyrics.transition_mode == LyricTransition::SlideWaveBlur
                    && blurred_lyric_in.is_some_and(|(bmp, s, src_w)| {
                        Self::composite_lyric_blurred(
                            self.lyric_blur_effect_in.as_ref(),
                            dc,
                            bmp,
                            *s,
                            *src_w,
                            lane_left - LYRIC_BLUR_PAD_X,
                            lane.y,
                        )
                    });
                let pass = if drew_blur {
                    WaveBlurPass::CrispOnly
                } else {
                    WaveBlurPass::All
                };
                self.draw_lyric_wave_slot(
                    dc,
                    lyrics.current,
                    &self.wave_in_cache,
                    false,
                    lyrics.elapsed_secs,
                    tone,
                    0.97 * alpha,
                    incoming_x,
                    lane_center_y,
                    lyrics.countdown_remaining,
                    pass,
                );
            }
        } else if lyrics.transitioning {
            if !lyrics.outgoing.is_empty() && kin_out.alpha > 0.008 {
                let drew_blur = blurred_lyric_out.is_some_and(|(bmp, s, src_w)| {
                    Self::composite_lyric_blurred(
                        self.lyric_blur_effect_out.as_ref(),
                        dc,
                        bmp,
                        *s,
                        *src_w,
                        lane_left - LYRIC_BLUR_PAD_X,
                        lane.y,
                    )
                });
                if !drew_blur {
                    self.draw_lyric_slot_direct(
                        dc,
                        lyrics.outgoing,
                        tone,
                        0.97 * alpha * kin_out.alpha,
                        lane_center_x,
                        lane_center_y + kin_out.dy,
                        lyrics.countdown_remaining,
                    );
                }
            }
            if !lyrics.current.is_empty() && kin_in.alpha > 0.008 {
                let drew_blur = blurred_lyric_in.is_some_and(|(bmp, s, src_w)| {
                    Self::composite_lyric_blurred(
                        self.lyric_blur_effect_in.as_ref(),
                        dc,
                        bmp,
                        *s,
                        *src_w,
                        lane_left - LYRIC_BLUR_PAD_X,
                        lane.y,
                    )
                });
                if !drew_blur {
                    self.draw_lyric_slot_direct(
                        dc,
                        lyrics.current,
                        tone,
                        0.97 * alpha * kin_in.alpha,
                        incoming_x,
                        lane_center_y + kin_in.dy,
                        lyrics.countdown_remaining,
                    );
                }
            }
        } else if !lyrics.current.is_empty() {
            self.draw_lyric_slot_direct(
                dc,
                lyrics.current,
                tone,
                0.97 * alpha,
                incoming_x,
                lane_center_y,
                lyrics.countdown_remaining,
            );
        }

        unsafe {
            dc.PopAxisAlignedClip();
        }
    }

    /// 多会话分页指示条：贴在胶囊左右边缘，随悬停/按压变宽变亮。
    #[allow(clippy::too_many_arguments)]
    fn draw_session_pager_bars(
        &self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        pill: Rect,
        panel_opacity: f32,
        hover_target: HitTarget,
        pressed_target: HitTarget,
    ) {
        let is_dark = cfg.is_dark_effective();
        let draw_bar = |left_side: bool, active_rect: Rect, target: HitTarget| {
            if active_rect.w <= 0.0 {
                return;
            }
            let is_hov = hover_target == target;
            let is_press = pressed_target == target;
            let bw = if is_press { 2.8 } else if is_hov { 3.2 } else { 2.5 };
            let bh = if is_press { 11.0 } else if is_hov { 15.0 } else { 13.0 };
            let bx = if left_side {
                pill.x + 4.0
            } else {
                pill.x + pill.w - 4.0 - bw
            };
            let by = pill.y + (pill.h - bh) * 0.5;
            let alpha =
                (if is_press { 0.92 } else if is_hov { 0.82 } else { 0.36 }) * panel_opacity;
            let col = if is_dark {
                rgba(1.0, 1.0, 1.0, alpha)
            } else {
                rgba(0.08, 0.08, 0.12, alpha)
            };
            unsafe {
                self.solid_brush.SetColor(&col);
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: bx,
                            top: by,
                            right: bx + bw,
                            bottom: by + bh,
                        },
                        radiusX: bw * 0.5,
                        radiusY: bw * 0.5,
                    },
                    &self.solid_brush,
                );
            }
        };
        draw_bar(true, self.layout.btn_page_prev, HitTarget::PrevSession);
        draw_bar(false, self.layout.btn_page_next, HitTarget::NextSession);
    }

    /// 展开面板内容：空闲卡片或「音量/进度条 + 传输按钮 + 设置」。
    ///
    /// 所有控件位置都来自 `self.layout`，再用 `dx` 补偿分页滑动位移，
    /// 这样绘制与命中始终对齐（命中用的是未滑动的布局）。
    #[allow(clippy::too_many_arguments)]
    fn draw_expanded_content(
        &mut self,
        dc: &ID2D1DeviceContext5,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        pill: Rect,
        alpha: f32,
        hover: HitTarget,
        pressed: HitTarget,
        seek_preview: Option<f32>,
        xiaoyu: Option<&XiaoyuFrame>,
        idle_expanded_width: f32,
    ) {
        let is_dark = cfg.is_dark_effective();
        let side_mode = self.layout.side_shape.is_some();
        let fg_primary = if is_dark {
            rgba(0.97, 0.97, 0.98, 0.97 * alpha)
        } else {
            rgba(0.09, 0.09, 0.11, 0.97 * alpha)
        };
        let fg_secondary = if is_dark {
            rgba(0.76, 0.78, 0.84, 0.76 * alpha)
        } else {
            rgba(0.34, 0.36, 0.42, 0.82 * alpha)
        };
        let icon_hex = if is_dark { 0xF4F4F5 } else { 0x18181B };

        if !media.has_session {
            // --- Expanded Idle Quick Card (adaptive width for Xiaoyu so both lines never truncate) ---
            if let Some(xy) = xiaoyu {
                let headline = xy
                    .expanded_greeting
                    .or(xy.greeting)
                    .unwrap_or_else(|| xy.expression.expanded_title_zh());
                if side_mode {
                    unsafe {
                        self.solid_brush.SetColor(&fg_primary);
                    }
                    draw_text_no_snap(
                        dc,
                        headline,
                        &self.fmt_compact_title,
                        D2D_RECT_F {
                            left: pill.x + 43.0,
                            top: pill.y,
                            right: self.layout.btn_settings.x - 5.0,
                            bottom: pill.y + pill.h,
                        },
                        &self.solid_brush,
                    );
                } else {
                    let subline = current_xiaoyu_subline(cfg.use_24h_time);
                    // Lock text layout lane to target expanded width so spring bounce never triggers `...`
                    let locked_lane_w = (idle_expanded_width - 78.0 - 52.0).max(170.0);
                    let text_left = pill.x + 78.0;
                    let text_right = text_left + locked_lane_w;
                    let mid_y = pill.y + pill.h * 0.5;
                    unsafe {
                        self.solid_brush.SetColor(&fg_primary);
                        let r1 = D2D_RECT_F {
                            left: text_left,
                            top: mid_y - 21.0,
                            right: text_right,
                            bottom: mid_y + 1.0,
                        };
                        draw_text(dc, headline, &self.fmt_exp_title, r1, &self.solid_brush);

                        self.solid_brush.SetColor(&fg_secondary);
                        let r2 = D2D_RECT_F {
                            left: text_left,
                            top: mid_y + 3.0,
                            right: text_right,
                            bottom: mid_y + 21.0,
                        };
                        draw_text(dc, &subline, &self.fmt_idle_sub, r2, &self.solid_brush);
                    }
                }
            } else if !side_mode {
                let (time_str, date_str) = current_local_time_strings(cfg.use_24h_time);
                unsafe {
                    self.solid_brush.SetColor(&fg_primary);
                    let r1 = D2D_RECT_F {
                        left: pill.x + 18.0,
                        top: pill.y + 13.0,
                        right: pill.x + pill.w - 48.0,
                        bottom: pill.y + 34.0,
                    };
                    draw_text(dc, &time_str, &self.fmt_exp_title, r1, &self.solid_brush);

                    self.solid_brush.SetColor(&fg_secondary);
                    let r2 = D2D_RECT_F {
                        left: pill.x + 18.0,
                        top: pill.y + 35.0,
                        right: pill.x + pill.w - 48.0,
                        bottom: pill.y + 53.0,
                    };
                    draw_text(
                        dc,
                        &format!("{} · 等待媒体播放", date_str),
                        &self.fmt_idle_sub,
                        r2,
                        &self.solid_brush,
                    );
                }
            }
            unsafe {
                // Icon-only circular settings button on right
                let sb = self.layout.btn_settings;
                let bg_a = match (
                    hover == HitTarget::BtnSettings,
                    pressed == HitTarget::BtnSettings,
                ) {
                    (_, true) => 0.22,
                    (true, false) => 0.14,
                    _ => 0.07,
                };
                let btn_bg = if is_dark {
                    rgba(1.0, 1.0, 1.0, bg_a * alpha)
                } else {
                    rgba(0.0, 0.0, 0.0, bg_a * alpha)
                };
                self.solid_brush.SetColor(&btn_bg);
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F {
                            x: sb.x + sb.w * 0.5,
                            y: sb.y + sb.h * 0.5,
                        },
                        radiusX: sb.h * 0.5,
                        radiusY: sb.h * 0.5,
                    },
                    &self.solid_brush,
                );
            }
            let sb = self.layout.btn_settings;
            self.svg.draw(
                dc,
                IconKind::Settings,
                sb.x + sb.w * 0.5,
                sb.y + sb.h * 0.5,
                if side_mode { 11.0 } else { 14.5 },
                icon_hex,
                if hover == HitTarget::BtnSettings {
                    0.98 * alpha
                } else {
                    0.76 * alpha
                },
            );
            return;
        }

        let [ar, ag, ab] = self.accent_rgb;
        let dx = pill.x - self.layout.pill.x;
        let shift = |r: Rect| Rect { x: r.x + dx, ..r };

        let sb = shift(self.layout.btn_settings);
        unsafe {
            let gear_bg = match (
                hover == HitTarget::BtnSettings,
                pressed == HitTarget::BtnSettings,
            ) {
                (_, true) => 0.22,
                (true, false) => 0.14,
                _ => 0.06,
            };
            let bg_c = if is_dark {
                rgba(1.0, 1.0, 1.0, gear_bg * alpha)
            } else {
                rgba(0.0, 0.0, 0.0, gear_bg * alpha)
            };
            self.solid_brush.SetColor(&bg_c);
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F {
                        x: sb.x + sb.w * 0.5,
                        y: sb.y + sb.h * 0.5,
                    },
                    radiusX: sb.w.min(sb.h) * 0.5,
                    radiusY: sb.w.min(sb.h) * 0.5,
                },
                &self.solid_brush,
            );
        }
        self.svg.draw(
            dc,
            IconKind::Settings,
            sb.x + sb.w * 0.5,
            sb.y + sb.h * 0.5,
            13.5,
            icon_hex,
            if hover == HitTarget::BtnSettings {
                0.98 * alpha
            } else {
                0.68 * alpha
            },
        );

        // 4. Interactive Timeline Progress Bar + Timestamps
        let pb = shift(self.layout.progress_bar);
        let has_timeline = media.has_timeline();
        let can_seek = has_timeline && media.can_seek;
        let seek_preview = seek_preview.filter(|_| can_seek);
        let is_prog_hover = can_seek && (hover == HitTarget::ProgressBar || seek_preview.is_some());
        let bar_h = if is_prog_hover { 5.5 } else { 3.8 };
        let bar_y = pb.y + (pb.h - bar_h) * 0.5;
        let ratio = seek_preview.unwrap_or_else(|| media.progress_ratio());
        let fill_w = (pb.w * ratio).clamp(0.0, pb.w);

        unsafe {
            let track_c = if is_dark {
                rgba(1.0, 1.0, 1.0, 0.16 * alpha)
            } else {
                rgba(0.0, 0.0, 0.0, 0.12 * alpha)
            };
            self.solid_brush.SetColor(&track_c);
            dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: pb.x,
                        top: bar_y,
                        right: pb.x + pb.w,
                        bottom: bar_y + bar_h,
                    },
                    radiusX: bar_h * 0.5,
                    radiusY: bar_h * 0.5,
                },
                &self.solid_brush,
            );

            if fill_w > 1.0 {
                self.solid_brush.SetColor(&rgba(ar, ag, ab, 0.95 * alpha));
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: pb.x,
                            top: bar_y,
                            right: pb.x + fill_w,
                            bottom: bar_y + bar_h,
                        },
                        radiusX: bar_h * 0.5,
                        radiusY: bar_h * 0.5,
                    },
                    &self.solid_brush,
                );
            }

            if is_prog_hover {
                let kx = pb.x + fill_w;
                let ky = bar_y + bar_h * 0.5;
                self.solid_brush.SetColor(&fg_primary);
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: kx, y: ky },
                        radiusX: 4.8,
                        radiusY: 4.8,
                    },
                    &self.solid_brush,
                );
            }

            let cur_secs = if let Some(sr) = seek_preview {
                (sr as f64) * media.duration_secs
            } else {
                media.live_position_secs()
            };
            let duration_label;
            let (right_s, right_format) = if has_timeline {
                duration_label = format_mmss(media.duration_secs);
                (duration_label.as_str(), &self.fmt_time_right)
            } else {
                ("未提供歌曲进度", &self.fmt_timeline_unavailable)
            };
            let time_color = if is_dark {
                rgba(0.86, 0.87, 0.90, 0.96 * alpha)
            } else {
                rgba(0.27, 0.29, 0.33, 0.99 * alpha)
            };
            self.solid_brush.SetColor(&time_color);
            let row_y = pill.y + pill.h * 0.5;
            let (left_label, right_label) = if side_mode {
                let left = D2D_RECT_F {
                    left: pb.x - SIDE_TIME_LANE,
                    top: row_y,
                    right: pb.x - 4.0,
                    bottom: row_y + SIDE_ROW_H,
                };
                let right = if has_timeline {
                    let right_x = pb.x + pb.w;
                    D2D_RECT_F {
                        left: right_x + 4.0,
                        right: right_x + SIDE_TIME_LANE - 4.0,
                        ..left
                    }
                } else {
                    D2D_RECT_F {
                        left: pb.x - SIDE_NO_TIMELINE_LANE,
                        right: pb.x - 5.0,
                        ..left
                    }
                };
                (left, right)
            } else {
                let left = D2D_RECT_F {
                    left: pb.x,
                    top: pb.y + 6.0,
                    right: pb.x + 56.0,
                    bottom: pb.y + 20.0,
                };
                let right = D2D_RECT_F {
                    left: left.right,
                    right: pb.x + pb.w,
                    ..left
                };
                (left, right)
            };
            if !side_mode || has_timeline {
                draw_text(
                    dc,
                    &format_mmss(cur_secs),
                    &self.fmt_time_left,
                    left_label,
                    &self.solid_brush,
                );
            }
            draw_text(dc, right_s, right_format, right_label, &self.solid_brush);
        }

        // 5. Transport Buttons: Previous | Play/Pause | Next
        self.draw_transport_button(
            dc,
            shift(self.layout.btn_prev),
            IconKind::SkipPrev,
            if side_mode { 15.5 } else { 22.0 },
            hover == HitTarget::BtnPrev,
            pressed == HitTarget::BtnPrev,
            alpha,
            is_dark,
        );
        self.draw_transport_button(
            dc,
            shift(self.layout.btn_play),
            if media.is_playing {
                IconKind::Pause
            } else {
                IconKind::Play
            },
            if side_mode { 20.0 } else { 28.0 },
            hover == HitTarget::BtnPlayPause,
            pressed == HitTarget::BtnPlayPause,
            alpha,
            is_dark,
        );
        self.draw_transport_button(
            dc,
            shift(self.layout.btn_next),
            IconKind::SkipNext,
            if side_mode { 15.5 } else { 22.0 },
            hover == HitTarget::BtnNext,
            pressed == HitTarget::BtnNext,
            alpha,
            is_dark,
        );
    }

    /// 传输按钮：只画图标，按压缩放 0.91、悬停放大 1.05，形成轻微触感反馈。
    #[allow(clippy::too_many_arguments)]
    fn draw_transport_button(
        &mut self,
        dc: &ID2D1DeviceContext5,
        rect: Rect,
        icon: IconKind,
        icon_size: f32,
        hovered: bool,
        pressed: bool,
        alpha: f32,
        is_dark: bool,
    ) {
        let cx = rect.x + rect.w * 0.5;
        let cy = rect.y + rect.h * 0.5;
        let scale = if pressed {
            0.91
        } else if hovered {
            1.05
        } else {
            1.0
        };
        self.svg.draw(
            dc,
            icon,
            cx,
            cy,
            icon_size * scale,
            if is_dark { 0xF4F4F5 } else { 0x18181B },
            0.98 * alpha,
        );
    }

    /// 封面：有封面就按正方形裁切 + 圆角遮罩绘制，否则画一个占位圆角块。
    ///
    /// 圆角几何按 1/8 DIP 量化后缓存；尺寸不变时复用它，省掉每帧重建几何。
    fn draw_album_art(
        &mut self,
        dc: &ID2D1DeviceContext5,
        rect: Rect,
        radius: f32,
        alpha: f32,
        is_dark: bool,
    ) {
        unsafe {
            let rr = D2D1_ROUNDED_RECT {
                rect: rect.d2d(),
                radiusX: radius,
                radiusY: radius,
            };
            if let Some(ref bmp) = self.album_art {
                let art_key = (
                    (rect.x * 8.0).round() as i32,
                    (rect.y * 8.0).round() as i32,
                    (rect.w * 8.0).round() as i32,
                    (rect.h * 8.0).round() as i32,
                    (radius * 8.0).round() as i32,
                );
                if art_key != self.cached_art_clip_key || self.cached_art_clip_geo.is_none() {
                    self.cached_art_clip_geo = build_rounded_rect_geometry(dc, rect, radius).ok();
                    self.cached_art_clip_key = art_key;
                }
                if let Some(ref geo) = self.cached_art_clip_geo {
                    let mut params = rounded_clip(rect, geo, alpha);
                    let size = bmp.GetSize();
                    let source = square_crop(size.width, size.height);
                    dc.PushLayer(&params, None);
                    dc.DrawBitmap(
                        bmp,
                        Some(&rect.d2d()),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        Some(&source),
                        None,
                    );
                    dc.PopLayer();
                    std::mem::ManuallyDrop::drop(&mut params.geometricMask);
                    return;
                }
            }
            let tone = if is_dark { 1.0 } else { 0.0 };
            self.solid_brush.SetColor(&rgba(tone, tone, tone, 0.07));
            dc.FillRoundedRectangle(&rr, &self.solid_brush);
            self.solid_brush.SetColor(&rgba(tone, tone, tone, 0.12));
            dc.DrawRoundedRectangle(&rr, &self.solid_brush, 0.7, None);
        }
    }

    /// Draws 5 real-time WASAPI FFT sampled frequency bars (left = lowest bass, right = highest treble).
    #[allow(clippy::too_many_arguments)]
    fn draw_visualizer(
        &self,
        dc: &ID2D1DeviceContext5,
        x: f32,
        cy: f32,
        width: f32,
        max_h: f32,
        is_playing: bool,
        levels: [f32; SPECTRUM_BANDS],
        alpha: f32,
        is_dark: bool,
    ) {
        let [ar, ag, ab] = self.accent_rgb;
        let bar_count = SPECTRUM_BANDS;
        let bar_w = 2.2;
        let gap = (width - bar_w * (bar_count as f32)) / ((bar_count - 1) as f32);

        unsafe {
            for (i, &lvl) in levels.iter().enumerate() {
                let h = if is_playing {
                    (2.4 + lvl.clamp(0.0, 1.0) * (max_h - 2.4)).clamp(2.4, max_h)
                } else {
                    2.4
                };
                let bx = x + (i as f32) * (bar_w + gap);
                let mix = (i as f32) / ((bar_count - 1) as f32);
                let (r, g, b) = if is_dark {
                    (
                        lerp(ar, (ar + 0.25).min(1.0), mix),
                        lerp(ag, (ag + 0.10).min(1.0), mix),
                        lerp(ab, 1.0, mix * 0.5),
                    )
                } else {
                    (ar * 0.78, ag * 0.78, ab * 0.78)
                };
                self.solid_brush.SetColor(&rgba(
                    r,
                    g,
                    b,
                    if is_playing {
                        0.96 * alpha
                    } else {
                        0.45 * alpha
                    },
                ));
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: bx,
                            top: cy - h * 0.5,
                            right: bx + bar_w,
                            bottom: cy + h * 0.5,
                        },
                        radiusX: bar_w * 0.5,
                        radiusY: bar_w * 0.5,
                    },
                    &self.solid_brush,
                );
            }
        }
    }
}

/// 秒数格式化为 `mm:ss`，负数按 0 处理。
fn format_mmss(secs: f64) -> String {
    let total = secs.max(0.0).round() as u64;
    let m = total / 60;
    let s = total % 60;
    format!("{:02}:{:02}", m, s)
}

/// 读取本地时间，返回 `(紧凑时钟串, 日期 + 星期串)`，遵循 12/24 小时制设置。
fn current_local_time_strings(use_24h: bool) -> (String, String) {
    let st = unsafe { GetLocalTime() };
    let compact = if use_24h {
        format!(
            "{}月{}日 {:02}:{:02}",
            st.wMonth, st.wDay, st.wHour, st.wMinute
        )
    } else {
        let h12 = match st.wHour % 12 {
            0 => 12,
            h => h,
        };
        let meridiem = if st.wHour < 12 { "AM" } else { "PM" };
        format!(
            "{}月{}日 {:02}:{:02} {}",
            st.wMonth, st.wDay, h12, st.wMinute, meridiem
        )
    };
    let week = match st.wDayOfWeek {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        _ => "周六",
    };
    let date = format!("{}月{}日 {}", st.wMonth, st.wDay, week);
    (compact, date)
}

/// Clean non-duplicated local date + weekday + clock subline for Xiaoyu's expanded idle card.
pub(super) fn current_xiaoyu_subline(use_24h: bool) -> String {
    let st = unsafe { GetLocalTime() };
    let week = match st.wDayOfWeek {
        0 => "周日",
        1 => "周一",
        2 => "周二",
        3 => "周三",
        4 => "周四",
        5 => "周五",
        _ => "周六",
    };
    if use_24h {
        format!(
            "{}月{}日 {} · {:02}:{:02}",
            st.wMonth, st.wDay, week, st.wHour, st.wMinute
        )
    } else {
        let h12 = match st.wHour % 12 {
            0 => 12,
            h => h,
        };
        let meridiem = if st.wHour < 12 { "AM" } else { "PM" };
        format!(
            "{}月{}日 {} · {:02}:{:02} {}",
            st.wMonth, st.wDay, week, h12, st.wMinute, meridiem
        )
    }
}

/// UTF-16 文本绘制，禁用字形吸附（NO_SNAP）。
///
/// 吸附会把字形对齐到整数像素，滑动/弹簧动画就会出现逐像素跳格；关闭后按亚像素定位，
/// 动画才是平滑的。代价是静止时略糊，因此静态文本仍走 `draw_text`。
fn draw_text_utf16_no_snap(
    dc: &ID2D1DeviceContext5,
    wide: &[u16],
    fmt: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    unsafe {
        let rt: &ID2D1RenderTarget = dc;
        rt.DrawText(
            wide,
            fmt,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP | D2D1_DRAW_TEXT_OPTIONS_NO_SNAP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// `&str` 版本的 NO_SNAP 绘制：短文本用栈上缓冲编码，超长才退化为堆分配。
fn draw_text_no_snap(
    dc: &ID2D1DeviceContext5,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let mut inline = [0u16; 128];
    let long;
    let wide = if text.len() > inline.len() {
        long = text.encode_utf16().collect::<Vec<_>>();
        long.as_slice()
    } else {
        let mut len = 0;
        for unit in text.encode_utf16() {
            inline[len] = unit;
            len += 1;
        }
        &inline[..len]
    };
    draw_text_utf16_no_snap(dc, wide, fmt, rect, brush);
}

/// 静态文本的标准绘制路径（保留字形吸附，文字更锐利）。
fn draw_text(
    dc: &ID2D1DeviceContext5,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: D2D_RECT_F,
    brush: &ID2D1SolidColorBrush,
) {
    let mut inline = [0u16; 128];
    let long;
    let wide = if text.len() > inline.len() {
        long = text.encode_utf16().collect::<Vec<_>>();
        long.as_slice()
    } else {
        let mut len = 0;
        for unit in text.encode_utf16() {
            inline[len] = unit;
            len += 1;
        }
        &inline[..len]
    };
    unsafe {
        let rt: &ID2D1RenderTarget = dc;
        rt.DrawText(
            wide,
            fmt,
            &rect,
            brush,
            D2D1_DRAW_TEXT_OPTIONS_CLIP,
            DWRITE_MEASURING_MODE_NATURAL,
        );
    }
}

/// 从设备上下文工厂创建圆角矩形几何；每次调用都是新对象，需要调用方自行缓存。
fn build_rounded_rect_geometry(
    dc: &ID2D1DeviceContext5,
    rect: Rect,
    r: f32,
) -> windows::core::Result<windows::Win32::Graphics::Direct2D::ID2D1RoundedRectangleGeometry> {
    unsafe {
        let factory = dc.GetFactory()?;
        let rr = D2D1_ROUNDED_RECT {
            rect: rect.d2d(),
            radiusX: r,
            radiusY: r,
        };
        factory.CreateRoundedRectangleGeometry(&rr)
    }
}

/// 以圆角矩形几何做遮罩的 `geometry_clip` 便捷封装。
fn rounded_clip(
    rect: Rect,
    geometry: &windows::Win32::Graphics::Direct2D::ID2D1RoundedRectangleGeometry,
    opacity: f32,
) -> D2D1_LAYER_PARAMETERS1 {
    geometry_clip(rect.d2d(), geometry.clone().into(), opacity)
}

/// 构造「几何遮罩 + 不透明度」的图层参数，是全局唯一的裁剪入口。
///
/// Direct2D 只借用遮罩几何、不持有引用，所以字段用 `ManuallyDrop` 包裹以避免这里释放；
/// 调用方必须按 `PushLayer` → 绘制 → `PopLayer` → `ManuallyDrop::drop(geometricMask)`
/// 的固定顺序收尾，否则引用计数泄漏、几何永不回收。
fn geometry_clip(
    bounds: D2D_RECT_F,
    geometry: ID2D1Geometry,
    opacity: f32,
) -> D2D1_LAYER_PARAMETERS1 {
    D2D1_LAYER_PARAMETERS1 {
        contentBounds: bounds,
        geometricMask: std::mem::ManuallyDrop::new(Some(geometry)),
        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
        maskTransform: identity_matrix(),
        opacity,
        opacityBrush: std::mem::ManuallyDrop::new(None),
        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
    }
}

/// 创建径向渐变画刷；半径下限取 1.0，避免 D2D 拒绝零半径参数。
fn make_radial_brush(
    dc: &ID2D1DeviceContext5,
    cx: f32,
    cy: f32,
    rx: f32,
    ry: f32,
    stops: &[D2D1_GRADIENT_STOP],
) -> windows::core::Result<ID2D1RadialGradientBrush> {
    unsafe {
        let rt: &ID2D1RenderTarget = dc;
        let coll =
            rt.CreateGradientStopCollection(stops, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
        let props = D2D1_RADIAL_GRADIENT_BRUSH_PROPERTIES {
            center: D2D_POINT_2F { x: cx, y: cy },
            gradientOriginOffset: D2D_POINT_2F { x: 0.0, y: 0.0 },
            radiusX: rx.max(1.0),
            radiusY: ry.max(1.0),
        };
        dc.CreateRadialGradientBrush(&props, None, &coll)
    }
}

/// 单位变换；凡是 `SetTransform` 过的绘制（标题缩放）结束后都必须还原成它。
fn identity_matrix() -> Matrix3x2 {
    Matrix3x2::identity()
}

/// 设置模糊 effect 的浮点属性（如标准差 sigma）。
unsafe fn set_effect_f32(effect: &ID2D1Effect, prop: u32, val: f32) -> windows::core::Result<()> {
    effect.SetValue(
        prop,
        windows::Win32::Graphics::Direct2D::D2D1_PROPERTY_TYPE_FLOAT,
        &val.to_le_bytes(),
    )
}

/// 设置模糊 effect 的无符号整型属性（如优化级别、边界模式）。
unsafe fn set_effect_u32(effect: &ID2D1Effect, prop: u32, val: u32) -> windows::core::Result<()> {
    effect.SetValue(
        prop,
        windows::Win32::Graphics::Direct2D::D2D1_PROPERTY_TYPE_UINT32,
        &val.to_le_bytes(),
    )
}
