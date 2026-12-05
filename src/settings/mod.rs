//! 设置窗口：自绘 Fluent 2 / 玻璃风格的设置界面。
//!
//! 整个 UI 由一组强类型枚举驱动（SettingsTab / ControlId / DropdownKind /
//! ResetField），用枚举代替字符串 ID，编译期即可保证控件标识唯一、拼写错误
//! 与漏处理都会被编译器捕获；窗口按需创建，关闭后由 Drop 释放窗口与交换链资源。

pub mod components;

use std::time::{Duration, Instant};

use windows::core::{w, Result};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext5, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM,
    DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMSBT_TRANSIENTWINDOW,
    DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_UNKNOWN;
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain1, DXGI_PRESENT, DXGI_SWAP_CHAIN_FLAG};
use windows::Win32::UI::Controls::MARGINS;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetSystemMetrics, GetWindowRect, IsIconic, KillTimer,
    LoadCursorW, LoadIconW, RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer, ShowWindow,
    HCURSOR, IDC_ARROW, IDC_HAND, SM_CXSCREEN, SM_CYSCREEN, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
    WNDCLASSEXW, SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER, WS_EX_NOREDIRECTIONBITMAP, WS_POPUP,
    WS_VISIBLE,
};

use crate::config::{
    AppConfig, CollapseTrigger, ExpandTrigger, GlassMaterial, IdleContent, IslandPosition,
    LyricSource, LyricSourceMode, LyricTransition, SideIdleContent, ThemeMode, ToastSound,
    ACRYLIC_BLUR_MAX, ACRYLIC_BLUR_MIN, ACRYLIC_BORDER_OPACITY_STEP, ACRYLIC_TINT_OPACITY_MAX,
    ACRYLIC_TINT_OPACITY_MIN, LIQUID_GLASS_BG_OPACITY_MAX, LIQUID_GLASS_BG_OPACITY_MIN,
    LIQUID_GLASS_REFRACTION_MAX, LIQUID_GLASS_REFRACTION_MIN, LIQUID_GLASS_SPECULAR_MAX,
    LIQUID_GLASS_SPECULAR_MIN, MAX_SPRING_BOUNCE,
};
use crate::gfx::backdrop::{
    set_win10_swca_acrylic, CompositionHost, WindowSwapChainComposition,
};
use crate::gfx::svg::{IconKind, SvgIconCache};
use crate::gfx::{get_process_memory_mb, rgba, windows_version, GpuContext};
use crate::island::renderer::Rect;
use crate::logger;
use crate::physics::clamp01;
use crate::settings::components::{
    draw_action_button, draw_card, draw_danger_button, draw_dropdown, draw_dropdown_disabled,
    draw_dropdown_popup, draw_feature_tag, draw_material_card, draw_reset_icon_btn,
    draw_setting_row_header, draw_slider, draw_stepper_button, draw_text_s, draw_toggle, fill_rr,
    stroke_rr, Theme,
};
use crate::smtc::MediaSnapshot;

/// 设置窗口的设计宽度（DIP，即 96 DPI 下的逻辑像素）。
pub const SETTINGS_W_DIP: f32 = 760.0;
/// 设置窗口的设计高度（DIP）。
pub const SETTINGS_H_DIP: f32 = 564.0;
/// 「性能与关于」页遥测刷新定时器使用的 WM_TIMER 标识。
pub const SETTINGS_TELEMETRY_TIMER_ID: usize = 10;

// ===== 枚举定义区：以强类型枚举替代字符串 ID 驱动整份 UI =====

/// 左侧导航栏的五个页面；判别值固定，用于稳定标识各页面。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General = 4,
    Appearance = 0,
    Media = 1,
    Layout = 2,
    About = 3,
}

/// 下拉框种类；每种对应一组固定选项，以及「配置字段 <-> 选中下标」的双向映射。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DropdownKind {
    ThemeMode,
    AcrylicBorderOpacity,
    ManualScale,
    ExpandTrigger,
    CollapseTrigger,
    IdleContent,
    SideIdleContent,
    TimeFormat,
    ToastSound,
    ToastVolume,
    IslandPosition,
    SmtcSession,
    LyricSourceMode,
    LyricManualSource,
    LyricTransition,
}

/// 下拉框的行为实现：选项文案、读取当前下标、按下标写回配置。
impl DropdownKind {
    /// 返回该下拉框的全部候选文案（顺序与配置值一一对应）。
    fn options(self) -> &'static [&'static str] {
        match self {
            Self::ThemeMode => &["自动跟随系统", "深色", "浅色"],
            Self::AcrylicBorderOpacity => &[
                "0%", "10%", "20%", "30%", "40%", "50%", "60%", "70%", "80%", "90%", "100%",
            ],
            Self::ManualScale => &["100%", "125%", "150%", "175%", "200%", "225%", "250%"],
            Self::ExpandTrigger => &["悬停展开", "点击展开"],
            Self::CollapseTrigger => &["离开后收缩", "点击岛外收缩"],
            Self::IdleContent => &["日期与时间", "纯空白胶囊", "小雨助手"],
            Self::SideIdleContent => &["小雨助手", "空白"],
            Self::TimeFormat => &["24 小时制", "12 小时制"],
            Self::ToastSound => &["Telegram", "清脆", "柔和", "静音"],
            Self::ToastVolume => &["10%", "25%", "50%", "75%", "100%"],
            Self::IslandPosition => &["顶部", "底部", "屏幕左边", "屏幕右边"],
            Self::SmtcSession => &["暂无活跃会话"],
            Self::LyricSourceMode => &["自动选择", "手动选择"],
            Self::LyricManualSource => &["QQ 音乐", "网易云音乐", "LRCLIB", "酷狗音乐", "酷我音乐"],
            Self::LyricTransition => &[
                "向上滑入滑出 + 模糊",
                "向上位移滑入滑出",
                "模糊过渡",
                "上滑位移 + 逐字滑入滑出",
                "上滑位移 + 逐字 + 模糊",
            ],
        }
    }

    /// 由当前配置反推应高亮的下标；配置值非法时回落到 0。
    fn selected_index(self, cfg: &AppConfig) -> usize {
        match self {
            Self::ThemeMode => match cfg.theme_mode {
                ThemeMode::Auto => 0,
                ThemeMode::Dark => 1,
                ThemeMode::Light => 2,
            },
            Self::AcrylicBorderOpacity => {
                (cfg.acrylic_border_opacity_percent / ACRYLIC_BORDER_OPACITY_STEP) as usize
            }
            Self::ManualScale => match cfg.manual_scale_percent {
                125 => 1,
                150 => 2,
                175 => 3,
                200 => 4,
                225 => 5,
                250 => 6,
                _ => 0,
            },
            Self::ExpandTrigger => {
                if cfg.expand_trigger == ExpandTrigger::Hover { 0 } else { 1 }
            }
            Self::CollapseTrigger => {
                if cfg.collapse_trigger == CollapseTrigger::Leave { 0 } else { 1 }
            }
            Self::IdleContent => match cfg.idle_content {
                IdleContent::Time => 0,
                IdleContent::Blank => 1,
                IdleContent::Xiaoyu => 2,
            },
            Self::SideIdleContent => usize::from(cfg.side_idle_content == SideIdleContent::Blank),
            Self::TimeFormat => {
                if cfg.use_24h_time { 0 } else { 1 }
            }
            Self::ToastSound => match cfg.toast_sound {
                ToastSound::Telegram => 0,
                ToastSound::Crisp => 1,
                ToastSound::Gentle => 2,
                ToastSound::Mute => 3,
            },
            Self::ToastVolume => match cfg.toast_volume_percent {
                10 => 0,
                25 => 1,
                75 => 3,
                100 => 4,
                _ => 2,
            },
            Self::IslandPosition => IslandPosition::OPTIONS
                .iter()
                .position(|&position| position == cfg.island_position)
                .unwrap_or(0),
            Self::SmtcSession => 0,
            Self::LyricSourceMode => {
                if cfg.lyrics_source_mode == LyricSourceMode::Auto { 0 } else { 1 }
            }
            Self::LyricManualSource => match cfg.lyrics_manual_source {
                LyricSource::QqMusic => 0,
                LyricSource::Netease => 1,
                LyricSource::LrcLib => 2,
                LyricSource::Kugou => 3,
                LyricSource::Kuwo => 4,
            },
            Self::LyricTransition => match cfg.effective_lyric_transition() {
                LyricTransition::SlideBlur => 0,
                LyricTransition::Slide => 1,
                LyricTransition::Blur => 2,
                LyricTransition::SlideWave => 3,
                LyricTransition::SlideWaveBlur => 4,
            },
        }
    }

    /// 把选中的下标写回配置，返回是否真的发生了变化（用于决定是否重绘/落盘）。
    /// 处于性能模式或材质不匹配等禁用场景时返回 false 且不改动配置。
    fn apply_index(self, idx: usize, cfg: &mut AppConfig) -> bool {
        match self {
            Self::ThemeMode => {
                let v = match idx {
                    1 => ThemeMode::Dark,
                    2 => ThemeMode::Light,
                    _ => ThemeMode::Auto,
                };
                if cfg.theme_mode != v {
                    cfg.theme_mode = v;
                    return true;
                }
            }
            Self::AcrylicBorderOpacity => {
                if cfg.material != GlassMaterial::Acrylic || idx >= self.options().len() {
                    return false;
                }
                let percent = idx as u32 * ACRYLIC_BORDER_OPACITY_STEP;
                if cfg.acrylic_border_opacity_percent != percent {
                    cfg.acrylic_border_opacity_percent = percent;
                    return true;
                }
            }
            Self::ManualScale => {
                let pcts = [100u32, 125, 150, 175, 200, 225, 250];
                let v = pcts.get(idx).copied().unwrap_or(100);
                if cfg.manual_scale_percent != v {
                    cfg.manual_scale_percent = v;
                    return true;
                }
            }
            Self::ExpandTrigger => {
                let v = if idx == 0 { ExpandTrigger::Hover } else { ExpandTrigger::Click };
                if cfg.expand_trigger != v {
                    cfg.expand_trigger = v;
                    return true;
                }
            }
            Self::CollapseTrigger => {
                let v = if idx == 0 { CollapseTrigger::Leave } else { CollapseTrigger::ClickOutside };
                if cfg.collapse_trigger != v {
                    cfg.collapse_trigger = v;
                    return true;
                }
            }
            Self::IdleContent => {
                let v = match idx {
                    0 => IdleContent::Time,
                    1 => IdleContent::Blank,
                    _ => IdleContent::Xiaoyu,
                };
                if cfg.idle_content != v {
                    cfg.idle_content = v;
                    return true;
                }
            }
            Self::TimeFormat => {
                let v = idx == 0;
                if cfg.use_24h_time != v {
                    cfg.use_24h_time = v;
                    return true;
                }
            }
            Self::SideIdleContent => {
                let v = match idx {
                    0 => SideIdleContent::Xiaoyu,
                    1 => SideIdleContent::Blank,
                    _ => return false,
                };
                if cfg.side_idle_content != v {
                    cfg.side_idle_content = v;
                    return true;
                }
            }
            Self::ToastSound => {
                let v = match idx {
                    1 => ToastSound::Crisp,
                    2 => ToastSound::Gentle,
                    3 => ToastSound::Mute,
                    _ => ToastSound::Telegram,
                };
                if cfg.toast_sound != v {
                    cfg.toast_sound = v;
                    crate::toast::play_toast_sound(cfg.toast_sound, cfg.toast_volume_percent);
                    return true;
                }
            }
            Self::ToastVolume => {
                let vols = [10u32, 25, 50, 75, 100];
                let v = vols.get(idx).copied().unwrap_or(50);
                if cfg.toast_volume_percent != v {
                    cfg.toast_volume_percent = v;
                    crate::toast::play_toast_sound(cfg.toast_sound, cfg.toast_volume_percent);
                    return true;
                }
            }
            Self::IslandPosition => {
                let Some(&v) = IslandPosition::OPTIONS.get(idx) else {
                    return false;
                };
                if cfg.island_position != v {
                    cfg.island_position = v;
                    return true;
                }
            }
            Self::SmtcSession => {}
            Self::LyricSourceMode => {
                let v = if idx == 0 {
                    LyricSourceMode::Auto
                } else {
                    LyricSourceMode::Manual
                };
                if cfg.lyrics_source_mode != v {
                    cfg.lyrics_source_mode = v;
                    return true;
                }
            }
            Self::LyricManualSource => {
                let v = match idx {
                    1 => LyricSource::Netease,
                    2 => LyricSource::LrcLib,
                    3 => LyricSource::Kugou,
                    4 => LyricSource::Kuwo,
                    _ => LyricSource::QqMusic,
                };
                if cfg.lyrics_manual_source != v {
                    cfg.lyrics_manual_source = v;
                    return true;
                }
            }
            Self::LyricTransition => {
                if cfg.performance_mode {
                    return false;
                }
                let v = match idx {
                    1 => LyricTransition::Slide,
                    2 => LyricTransition::Blur,
                    3 => LyricTransition::SlideWave,
                    4 => LyricTransition::SlideWaveBlur,
                    _ => LyricTransition::SlideBlur,
                };
                if cfg.lyric_transition != v {
                    cfg.lyric_transition = v;
                    return true;
                }
            }
        }
        false
    }
}

/// 可被单独「恢复默认」的设置字段；每个枚举值对应一组配置项。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetField {
    StartAtSignIn,
    HideInFullscreen,
    HideFromCapture,
    AutoCheckUpdates,
    ToastEnabled,
    ToastSound,
    ToastVolume,
    PerformanceMode,
    BlurStrength,
    GlassOpacity,
    AcrylicBorder,
    LiquidGlassBg,
    LiquidGlassSpecular,
    LiquidGlassRefraction,
    SolidOpacity,
    TransitionBlur,
    CoverAccent,
    ThemeMode,
    AutoScale,
    ManualScale,
    CompactTitle,
    SmtcAutoSelect,
    SmtcManualSession,
    Visualizer,
    ShowIdle,
    IdleContent,
    LyricsEnabled,
    LyricsOffset,
    LyricSourceMode,
    LyricManualSource,
    LyricTransition,
    ExpandTrigger,
    CollapseTrigger,
    ExpandDelay,
    CollapseDelay,
    IslandPosition,
    TopOffset,
    BottomOffset,
    ExpandedWidth,
    SpringStiffness,
    SpringBounce,
}

/// 「恢复默认」的行为实现：判断是否偏离默认值、以及写回默认值。
impl ResetField {
    /// 判断该字段当前值是否偏离默认值；偏离时才显示重置按钮为可用态。
    fn is_modified(self, cfg: &AppConfig) -> bool {
        let def = AppConfig::default();
        match self {
            Self::StartAtSignIn => crate::desktop::starts_at_sign_in(),
            Self::HideInFullscreen => cfg.hide_in_fullscreen,
            Self::HideFromCapture => cfg.hide_from_capture,
            Self::AutoCheckUpdates => cfg.auto_check_updates != def.auto_check_updates,
            Self::ToastEnabled => cfg.toast_enabled != def.toast_enabled,
            Self::ToastSound => cfg.toast_sound != def.toast_sound,
            Self::ToastVolume => cfg.toast_volume_percent != def.toast_volume_percent,
            Self::PerformanceMode => cfg.performance_mode != def.performance_mode,
            Self::BlurStrength => cfg.blur_strength != def.blur_strength,
            Self::GlassOpacity => cfg.glass_opacity != def.glass_opacity,
            Self::AcrylicBorder => {
                cfg.acrylic_border != def.acrylic_border
                    || cfg.acrylic_border_opacity_percent != def.acrylic_border_opacity_percent
            }
            Self::LiquidGlassBg => {
                cfg.liquid_glass_bg_enabled != def.liquid_glass_bg_enabled
                    || (cfg.liquid_glass_bg_opacity - def.liquid_glass_bg_opacity).abs() > 0.005
            }
            Self::LiquidGlassSpecular => {
                cfg.liquid_glass_specular_enabled != def.liquid_glass_specular_enabled
                    || (cfg.liquid_glass_specular_strength - def.liquid_glass_specular_strength)
                        .abs()
                        > 0.005
            }
            Self::LiquidGlassRefraction => {
                cfg.liquid_glass_refraction_enabled != def.liquid_glass_refraction_enabled
                    || (cfg.liquid_glass_refraction_strength
                        - def.liquid_glass_refraction_strength)
                        .abs()
                        > 0.005
            }
            Self::SolidOpacity => (cfg.solid_opacity - def.solid_opacity).abs() > 0.005,
            Self::TransitionBlur => cfg.transition_blur != def.transition_blur,
            Self::CoverAccent => cfg.accent_from_cover != def.accent_from_cover,
            Self::ThemeMode => cfg.theme_mode != def.theme_mode,
            Self::AutoScale => cfg.auto_scale != def.auto_scale,
            Self::ManualScale => cfg.manual_scale_percent != def.manual_scale_percent,
            Self::CompactTitle => cfg.show_compact_title != def.show_compact_title,
            Self::SmtcAutoSelect => cfg.smtc_auto_select != def.smtc_auto_select,
            Self::SmtcManualSession => cfg.smtc_manual_source_id != def.smtc_manual_source_id,
            Self::Visualizer => cfg.show_visualizer != def.show_visualizer,
            Self::ShowIdle => cfg.show_when_idle != def.show_when_idle,
            Self::IdleContent => {
                if cfg.island_position.is_side() {
                    cfg.side_idle_content != def.side_idle_content
                } else {
                    cfg.idle_content != def.idle_content || cfg.use_24h_time != def.use_24h_time
                }
            }
            Self::LyricsEnabled => cfg.lyrics_enabled != def.lyrics_enabled,
            Self::LyricsOffset => (cfg.lyrics_offset_secs - def.lyrics_offset_secs).abs() > 0.01,
            Self::LyricSourceMode => cfg.lyrics_source_mode != def.lyrics_source_mode,
            Self::LyricManualSource => cfg.lyrics_manual_source != def.lyrics_manual_source,
            Self::LyricTransition => {
                !cfg.performance_mode && cfg.lyric_transition != def.lyric_transition
            }
            Self::ExpandTrigger => cfg.expand_trigger != def.expand_trigger,
            Self::CollapseTrigger => cfg.collapse_trigger != def.collapse_trigger,
            Self::ExpandDelay => cfg.expand_delay_ms != def.expand_delay_ms,
            Self::CollapseDelay => cfg.collapse_delay_ms != def.collapse_delay_ms,
            Self::IslandPosition => cfg.island_position != def.island_position,
            Self::TopOffset => (cfg.top_offset - def.top_offset).abs() > 0.1,
            Self::BottomOffset => (cfg.bottom_offset - def.bottom_offset).abs() > 0.1,
            Self::ExpandedWidth => (cfg.expanded_width - def.expanded_width).abs() > 0.1,
            Self::SpringStiffness => (cfg.spring_stiffness - def.spring_stiffness).abs() > 0.1,
            Self::SpringBounce => cfg.spring_bounce != def.spring_bounce,
        }
    }

    /// 将该字段恢复为默认值，返回是否发生了改动。
    fn reset(self, cfg: &mut AppConfig) -> bool {
        if !self.is_modified(cfg) {
            return false;
        }
        let def = AppConfig::default();
        match self {
            Self::StartAtSignIn | Self::HideFromCapture => return false,
            Self::HideInFullscreen => cfg.hide_in_fullscreen = false,
            Self::AutoCheckUpdates => cfg.auto_check_updates = def.auto_check_updates,
            Self::ToastEnabled => cfg.toast_enabled = def.toast_enabled,
            Self::ToastSound => cfg.toast_sound = def.toast_sound,
            Self::ToastVolume => cfg.toast_volume_percent = def.toast_volume_percent,
            Self::PerformanceMode => cfg.performance_mode = def.performance_mode,
            Self::BlurStrength => cfg.blur_strength = def.blur_strength,
            Self::GlassOpacity => cfg.glass_opacity = def.glass_opacity,
            Self::AcrylicBorder => {
                cfg.acrylic_border = def.acrylic_border;
                cfg.acrylic_border_opacity_percent = def.acrylic_border_opacity_percent;
            }
            Self::LiquidGlassBg => {
                cfg.liquid_glass_bg_enabled = def.liquid_glass_bg_enabled;
                cfg.liquid_glass_bg_opacity = def.liquid_glass_bg_opacity;
            }
            Self::LiquidGlassSpecular => {
                cfg.liquid_glass_specular_enabled = def.liquid_glass_specular_enabled;
                cfg.liquid_glass_specular_strength = def.liquid_glass_specular_strength;
            }
            Self::LiquidGlassRefraction => {
                cfg.liquid_glass_refraction_enabled = def.liquid_glass_refraction_enabled;
                cfg.liquid_glass_refraction_strength = def.liquid_glass_refraction_strength;
            }
            Self::SolidOpacity => cfg.solid_opacity = def.solid_opacity,
            Self::TransitionBlur => cfg.transition_blur = def.transition_blur,
            Self::CoverAccent => cfg.accent_from_cover = def.accent_from_cover,
            Self::ThemeMode => cfg.theme_mode = def.theme_mode,
            Self::AutoScale => cfg.auto_scale = def.auto_scale,
            Self::ManualScale => cfg.manual_scale_percent = def.manual_scale_percent,
            Self::CompactTitle => cfg.show_compact_title = def.show_compact_title,
            Self::SmtcAutoSelect => cfg.smtc_auto_select = def.smtc_auto_select,
            Self::SmtcManualSession => cfg.smtc_manual_source_id = def.smtc_manual_source_id,
            Self::Visualizer => cfg.show_visualizer = def.show_visualizer,
            Self::ShowIdle => cfg.show_when_idle = def.show_when_idle,
            Self::IdleContent => {
                if cfg.island_position.is_side() {
                    cfg.side_idle_content = def.side_idle_content;
                } else {
                    cfg.idle_content = def.idle_content;
                    cfg.use_24h_time = def.use_24h_time;
                }
            }
            Self::LyricsEnabled => cfg.lyrics_enabled = def.lyrics_enabled,
            Self::LyricsOffset => cfg.lyrics_offset_secs = def.lyrics_offset_secs,
            Self::LyricSourceMode => cfg.lyrics_source_mode = def.lyrics_source_mode,
            Self::LyricManualSource => cfg.lyrics_manual_source = def.lyrics_manual_source,
            Self::LyricTransition => {
                if cfg.performance_mode {
                    return false;
                }
                cfg.lyric_transition = def.lyric_transition;
            }
            Self::ExpandTrigger => cfg.expand_trigger = def.expand_trigger,
            Self::CollapseTrigger => cfg.collapse_trigger = def.collapse_trigger,
            Self::ExpandDelay => cfg.expand_delay_ms = def.expand_delay_ms,
            Self::CollapseDelay => cfg.collapse_delay_ms = def.collapse_delay_ms,
            Self::IslandPosition => cfg.island_position = def.island_position,
            Self::TopOffset => cfg.top_offset = def.top_offset,
            Self::BottomOffset => cfg.bottom_offset = def.bottom_offset,
            Self::ExpandedWidth => cfg.expanded_width = def.expanded_width,
            Self::SpringStiffness => cfg.spring_stiffness = def.spring_stiffness,
            Self::SpringBounce => cfg.spring_bounce = def.spring_bounce,
        }
        true
    }
}

/// 所有可交互控件的稳定标识；命中测试与事件分发都依靠它而非字符串 ID。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlId {
    TitleBar,
    BtnMinimize,
    BtnClose,
    Nav(SettingsTab),
    MaterialCard(GlassMaterial),
    ToggleStartAtSignIn,
    ToggleHideInFullscreen,
    ToggleHideFromCapture,
    ToggleAutoCheckUpdates,
    BtnCheckUpdates,
    ToggleToastEnabled,
    TogglePerformanceMode,
    SliderBlur,
    SliderOpacity,
    SliderSolidOpacity,
    SliderLiquidGlassBgOpacity,
    SliderLiquidGlassSpecular,
    SliderLiquidGlassRefraction,
    ToggleAcrylicBorder,
    ToggleLiquidGlassBg,
    ToggleLiquidGlassSpecular,
    ToggleLiquidGlassRefraction,
    ToggleTransitionBlur,
    ToggleCoverAccent,
    ToggleAutoScale,
    ToggleCompactTitle,
    ToggleSmtcAutoSelect,
    ToggleVisualizer,
    ToggleShowIdle,
    ToggleLyricsEnabled,
    BtnLyricOffsetMinus,
    BtnLyricOffsetPlus,
    Dropdown(DropdownKind),
    DropdownOption(DropdownKind, usize),
    ResetParam(ResetField),
    SliderExpandDelay,
    SliderCollapseDelay,
    SliderTopOffset,
    SliderExpandedWidth,
    SliderStiffness,
    SliderBounce,
    BtnOpenRepo,
    BtnOpenHomepage,
    BtnOpenBlog,
    BtnOpenConfigDir,
    BtnOpenLogFile,
    BtnResetDefaults,
}

/// 每帧重建的命中矩形：控件 ID 与其 DIP 坐标范围。
#[derive(Debug, Clone, Copy)]
struct HitZone {
    id: ControlId,
    rect: Rect,
}

/// 一次输入事件对宿主窗口的语义化结果，由调用方决定后续处理。
#[derive(Debug, Clone, Copy)]
pub enum SettingsAction {
    None,
    ConfigChanged,
    StartDragTitleBar,
    CloseRequested,
    CheckUpdates,
}

// ===== 窗口状态：设置窗口句柄、GPU 资源与交互状态 =====

/// 设置窗口的全部运行时状态：窗口/交换链、文本格式、命中区缓存与交互标志。
/// On-demand modern Fluent 2 / Glass Settings Window.
/// Completely destroyed when closed -> 0 bytes resident RAM when idle!
pub struct SettingsWindow {
    pub hwnd: HWND,
    dpi: f32,
    cursor_arrow: HCURSOR,
    cursor_hand: HCURSOR,
    swap_chain: IDXGISwapChain1,
    dc: ID2D1DeviceContext5,
    target_bitmap: Option<ID2D1Bitmap1>,
    general_error: Option<&'static str>,
    _comp: WindowSwapChainComposition,
    svg: SvgIconCache,

    fmt_brand: IDWriteTextFormat,
    fmt_page_title: IDWriteTextFormat,
    fmt_section: IDWriteTextFormat,
    fmt_row_title: IDWriteTextFormat,
    fmt_row_sub: IDWriteTextFormat,
    fmt_nav: IDWriteTextFormat,
    fmt_badge: IDWriteTextFormat,
    fmt_tag: IDWriteTextFormat,
    fmt_stat_val: IDWriteTextFormat,
    fmt_btn: IDWriteTextFormat,

    active_tab: SettingsTab,
    scroll_y: f32,
    max_scroll_y: f32,
    zones: Vec<HitZone>,
    hovered: Option<ControlId>,
    dragging_slider: Option<ControlId>,
    open_dropdown: Option<(DropdownKind, Rect)>,
    smtc_session_choices: Vec<(String, String)>,
    reset_confirm_pending: bool,
    last_dark_applied: bool,
    last_activity_at: Instant,
    last_tele_ws_tenth: u32,
    last_tele_priv_tenth: u32,
    last_tele_fps: u32,
}

impl SettingsWindow {
    /// 按需创建设置窗口：注册窗口类、依 DPI 定尺寸、建交换链与 D2D 设备上下文，
    /// 并预先创建所有文本格式。调用方需保证 GPU/合成宿主仍然有效。
    pub fn create(
        gpu: &GpuContext,
        comp_host: &CompositionHost,
        cfg: &AppConfig,
        wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    ) -> Result<Self> {
        unsafe {
            let hinst = windows::Win32::System::LibraryLoader::GetModuleHandleW(None)?;
            let class_name = w!("Wacisland_Settings_Class");
            let hicon = LoadIconW(hinst, windows::core::PCWSTR(1 as *const u16)).unwrap_or_default();
            let cursor_arrow = LoadCursorW(None, IDC_ARROW)?;
            let cursor_hand = LoadCursorW(None, IDC_HAND)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                hIcon: hicon,
                hIconSm: hicon,
                hCursor: cursor_arrow,
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            let scr_w = GetSystemMetrics(SM_CXSCREEN);
            let scr_h = GetSystemMetrics(SM_CYSCREEN);

            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP,
                class_name,
                w!("Wacisland 设置"),
                WS_POPUP | WS_VISIBLE,
                (scr_w - SETTINGS_W_DIP as i32) / 2,
                (scr_h - SETTINGS_H_DIP as i32) / 2,
                SETTINGS_W_DIP as i32,
                SETTINGS_H_DIP as i32,
                None,
                None,
                hinst,
                None,
            )?;

            let dpi = (GetDpiForWindow(hwnd) as f32).max(96.0);
            let scale = dpi / 96.0;
            let w_px = (SETTINGS_W_DIP * scale).round() as i32;
            let h_px = (SETTINGS_H_DIP * scale).round() as i32;
            let x = (scr_w - w_px) / 2;
            let y = (scr_h - h_px) / 2;

            windows::Win32::UI::WindowsAndMessaging::SetWindowPos(
                hwnd,
                None,
                x,
                y,
                w_px,
                h_px,
                windows::Win32::UI::WindowsAndMessaging::SWP_NOZORDER,
            )?;

            let swap_chain = gpu.create_composition_swap_chain(w_px as u32, h_px as u32)?;
            let dc = gpu.create_device_context(dpi)?;
            let target_bitmap = gpu.bind_swap_chain_target(&dc, &swap_chain, dpi)?;
            let comp = WindowSwapChainComposition::new(
                comp_host,
                hwnd,
                &swap_chain,
                w_px as f32,
                h_px as f32,
                dpi,
            )?;
            let is_dark = cfg.is_dark_effective();
            apply_window_glass_frame(hwnd, is_dark, comp.has_host_backdrop);

            let font = "Microsoft YaHei UI";
            let display_font = windows_version().ui_display_font();
            let text_font = windows_version().ui_text_font();
            let fmt_brand = gpu.create_text_format(
                display_font,
                14.5,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_page_title = gpu.create_text_format(
                font,
                18.0,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_section = gpu.create_text_format(
                font,
                12.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_row_title = gpu.create_text_format(
                font,
                12.8,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_row_sub = gpu.create_text_format(
                font,
                11.2,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_nav = gpu.create_text_format(
                font,
                12.5,
                DWRITE_FONT_WEIGHT_MEDIUM,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_badge = gpu.create_text_format(
                text_font,
                10.8,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_tag = gpu.create_text_format(
                font,
                10.2,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;
            let fmt_stat_val = gpu.create_text_format(
                display_font,
                18.0,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;
            let fmt_btn = gpu.create_text_format(
                font,
                12.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                false,
            )?;

            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);

            Ok(Self {
                hwnd,
                dpi,
                cursor_arrow,
                cursor_hand,
                swap_chain,
                dc,
                target_bitmap: Some(target_bitmap),
                general_error: None,
                _comp: comp,
                svg: SvgIconCache::new(),
                fmt_brand,
                fmt_page_title,
                fmt_section,
                fmt_row_title,
                fmt_row_sub,
                fmt_nav,
                fmt_badge,
                fmt_tag,
                fmt_stat_val,
                fmt_btn,
                active_tab: SettingsTab::Appearance,
                scroll_y: 0.0,
                max_scroll_y: 0.0,
                zones: Vec::with_capacity(64),
                hovered: None,
                dragging_slider: None,
                open_dropdown: None,
                smtc_session_choices: Vec::new(),
                reset_confirm_pending: false,
                last_dark_applied: is_dark,
                last_activity_at: Instant::now(),
                last_tele_ws_tenth: 0,
                last_tele_priv_tenth: 0,
                last_tele_fps: 0,
            })
        }
    }

    /// 响应 DPI 变化：释放目标位图、重设交换链缓冲并按新 DPI 重排窗口。
    /// 注意 DC 必须先在 ResizeBuffers 之前解除目标，否则交换链会被占用而失败。
    pub fn resize_for_dpi(&mut self, gpu: &GpuContext, dpi: u32, suggested: Option<RECT>) {
        let dpi = dpi as f32;
        if dpi <= 0.0 || (self.dpi == dpi && self.target_bitmap.is_some()) {
            return;
        }
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                return;
            }
            let w = (SETTINGS_W_DIP * dpi / 96.0).round() as i32;
            let h = (SETTINGS_H_DIP * dpi / 96.0).round() as i32;
            let mut rect = suggested.unwrap_or_default();
            if suggested.is_none() && GetWindowRect(self.hwnd, &mut rect).is_err() {
                return;
            }

            self.dc.SetTarget(None);
            self.target_bitmap = None;
            let resized = self.swap_chain.ResizeBuffers(
                0, w as u32, h as u32, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0),
            ).is_ok();
            if resized {
                self.dpi = dpi;
                self.dc.SetDpi(dpi, dpi);
                self._comp.resize(w as f32, h as f32, dpi);
                let _ = SetWindowPos(self.hwnd, None, rect.left, rect.top, w, h, SWP_NOACTIVATE | SWP_NOZORDER);
                self.hovered = None;
            }
            self.target_bitmap = gpu.bind_swap_chain_target(&self.dc, &self.swap_chain, self.dpi).ok();
        }
    }

    /// 把窗口提到前台（最小化时先还原），并刷新活跃时间戳以推迟空闲裁剪。
    pub fn focus(&mut self) {
        self.last_activity_at = Instant::now();
        unsafe {
            if IsIconic(self.hwnd).as_bool() {
                let _ = ShowWindow(self.hwnd, SW_RESTORE);
            } else {
                let _ = ShowWindow(self.hwnd, SW_SHOW);
            }
            let _ = SetForegroundWindow(self.hwnd);
        }
    }

    /// 判断当前是否适合做空闲资源裁剪：最小化、或已无交互且静置 3 秒以上。
    /// 拖拽滑杆或下拉框展开期间坚决不裁，避免交互中丢失 GPU 中间状态。
    pub fn is_idle_for_trim(&self) -> bool {
        if unsafe { IsIconic(self.hwnd).as_bool() } {
            return true;
        }
        self.dragging_slider.is_none()
            && self.open_dropdown.is_none()
            && self.last_activity_at.elapsed() >= Duration::from_secs(3)
    }

// ===== 事件处理：把原始鼠标输入翻译成「语义动作 + 是否重绘」 =====

    /// 处理滚轮滚动：每 120 的倍数折算 44 DIP，返回是否需要重绘。
    /// 滚动会顺带关闭已展开的下拉框，避免浮层跟随内容错位。
    pub fn on_mouse_wheel(&mut self, delta: i16) -> bool {
        if self.max_scroll_y <= 0.5 {
            return false;
        }
        let step = -(delta as f32 / 120.0) * 44.0;
        let next = (self.scroll_y + step).clamp(0.0, self.max_scroll_y);
        if (next - self.scroll_y).abs() > 0.1 {
            self.scroll_y = next;
            self.open_dropdown = None;
            self.last_activity_at = Instant::now();
            true
        } else {
            false
        }
    }

    /// 「媒体与待机」页依赖实时 SMTC 快照，只有在该页才需要外部刷新媒体状态。
    pub fn needs_media_refresh(&self) -> bool {
        self.active_tab == SettingsTab::Media
    }

    /// 判断遥测数值是否变化到值得重绘（FPS 变化、私有内存浮动 ≥3 或工作集上涨）。
    /// 只在「性能与关于」页且窗口未最小化时才有意义，其余情况直接返回 false。
    pub fn should_render_telemetry(&self, current_fps: f32) -> bool {
        if self.active_tab != SettingsTab::About || unsafe { IsIconic(self.hwnd).as_bool() } {
            return false;
        }
        let (ws_mb, priv_mb) = get_process_memory_mb();
        let ws_tenth = (ws_mb * 10.0).round().max(0.0) as u32;
        let priv_tenth = (priv_mb * 10.0).round().max(0.0) as u32;
        let fps_i = current_fps.round().max(0.0) as u32;
        if fps_i != self.last_tele_fps || priv_tenth.abs_diff(self.last_tele_priv_tenth) >= 3 {
            return true;
        }
        // Avoid observer-effect redraw loops when idle trimming lowers working set.
        ws_tenth > self.last_tele_ws_tenth + 10
    }

    /// 同步遥测定时器：仅在关于页开启 2 秒定时器，切走后立即关闭以免空转唤醒。
    fn sync_telemetry_timer(&self) {
        unsafe {
            if self.active_tab == SettingsTab::About {
                SetTimer(self.hwnd, SETTINGS_TELEMETRY_TIMER_ID, 2000, None);
            } else {
                let _ = KillTimer(self.hwnd, SETTINGS_TELEMETRY_TIMER_ID);
            }
        }
    }

    /// 依据当前悬停控件切换系统光标（可点击控件用小手，其余用箭头）。
    pub fn apply_cursor(&self) {
        let pointer = matches!(
            self.hovered,
            Some(
                ControlId::Nav(_)
                    | ControlId::MaterialCard(_)
                    | ControlId::ToggleToastEnabled
                    | ControlId::TogglePerformanceMode
                    | ControlId::ToggleAutoCheckUpdates
                    | ControlId::BtnCheckUpdates
                    | ControlId::ToggleTransitionBlur
                    | ControlId::ToggleAcrylicBorder
                    | ControlId::ToggleLiquidGlassBg
                    | ControlId::ToggleLiquidGlassSpecular
                    | ControlId::ToggleLiquidGlassRefraction
                    | ControlId::ToggleCoverAccent
                    | ControlId::ToggleAutoScale
                    | ControlId::ToggleCompactTitle
                    | ControlId::ToggleSmtcAutoSelect
                    | ControlId::ToggleVisualizer
                    | ControlId::ToggleShowIdle
                    | ControlId::ToggleLyricsEnabled
                    | ControlId::BtnLyricOffsetMinus
                    | ControlId::BtnLyricOffsetPlus
                    | ControlId::Dropdown(_)
                    | ControlId::DropdownOption(_, _)
                    | ControlId::ResetParam(_)
                    | ControlId::SliderBlur
                    | ControlId::SliderOpacity
                    | ControlId::SliderSolidOpacity
                    | ControlId::SliderLiquidGlassBgOpacity
                    | ControlId::SliderLiquidGlassSpecular
                    | ControlId::SliderLiquidGlassRefraction
                    | ControlId::SliderExpandDelay
                    | ControlId::SliderCollapseDelay
                    | ControlId::SliderTopOffset
                    | ControlId::SliderExpandedWidth
                    | ControlId::SliderStiffness
                    | ControlId::SliderBounce
                    | ControlId::BtnOpenRepo
                    | ControlId::BtnOpenHomepage
                    | ControlId::BtnOpenBlog
                    | ControlId::BtnOpenConfigDir
                    | ControlId::BtnOpenLogFile
                    | ControlId::BtnResetDefaults
                    | ControlId::BtnMinimize
                    | ControlId::BtnClose
            )
        );
        unsafe {
            SetCursor(if pointer {
                self.cursor_hand
            } else {
                self.cursor_arrow
            });
        }
    }

    /// 反向遍历命中区（后绘制者在上层）找到鼠标下的控件。
    fn hit_test(&self, lx: f32, ly: f32) -> Option<ControlId> {
        for z in self.zones.iter().rev() {
            if z.rect.contains(lx, ly) {
                return Some(z.id);
            }
        }
        None
    }

    /// 取某个控件已登记的命中矩形；用于把下拉锚点或滑杆轨道定位到绘制位置。
    fn slider_rect(&self, id: ControlId) -> Option<Rect> {
        self.zones
            .iter()
            .find(|z| z.id == id)
            .map(|z| z.rect)
    }

    /// 处理鼠标移动：先把物理像素换算为 DIP，再更新悬停或拖拽滑杆的数值。
    ///
    /// 返回值 `(SettingsAction, bool)` = （语义动作，是否需要重绘）。
    /// 由调用方负责把动作落实（如保存配置、通知灵动岛重绘），
    /// 本方法只做判定，避免在输入回调里直接操作宿主窗口状态。
    pub fn on_mouse_move(
        &mut self,
        x_px: i32,
        y_px: i32,
        cfg: &mut AppConfig,
    ) -> (SettingsAction, bool) {
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;

        if let Some(sid) = self.dragging_slider {
            self.last_activity_at = Instant::now();
            if let Some(r) = self.slider_rect(sid) {
                let ratio = clamp01((lx - r.x) / r.w.max(1.0));
                if apply_slider_ratio(sid, ratio, cfg) {
                    return (SettingsAction::ConfigChanged, true);
                }
            }
            return (SettingsAction::None, false);
        }

        let new_h = self.hit_test(lx, ly);
        if new_h != self.hovered {
            self.hovered = new_h;
            self.last_activity_at = Instant::now();
            return (SettingsAction::None, true);
        }
        (SettingsAction::None, false)
    }

    /// 处理左键按下：按命中控件分派出开关切换、下拉选择、滑杆起拖等语义动作。
    ///
    /// 返回 `SettingsAction` 交给宿主决定后续行为；点击落空时顺手收起浮层与
    /// 「恢复默认」的二次确认，避免残留状态。下拉选项在弹出层中优先处理。
    pub fn on_lbutton_down(
        &mut self, x_px: i32, y_px: i32, cfg: &mut AppConfig, island: HWND,
    ) -> SettingsAction {
        self.last_activity_at = Instant::now();
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;
        let Some(hit) = self.hit_test(lx, ly) else {
            self.open_dropdown = None;
            self.reset_confirm_pending = false;
            return SettingsAction::None;
        };

        if hit != ControlId::BtnResetDefaults {
            self.reset_confirm_pending = false;
        }

        // If a dropdown popup is open, handle option selection or dismiss first
        if let ControlId::DropdownOption(kind, idx) = hit {
            self.open_dropdown = None;
            if kind == DropdownKind::SmtcSession {
                if let Some((source_id, label)) = self.smtc_session_choices.get(idx) {
                    if !cfg.smtc_manual_source_id.eq_ignore_ascii_case(source_id) {
                        cfg.smtc_manual_source_id = source_id.clone();
                        cfg.save();
                        logger::info("SETTINGS", &format!("Manual SMTC session -> {} ({})", label, source_id));
                        return SettingsAction::ConfigChanged;
                    }
                }
                return SettingsAction::None;
            }
            if kind.apply_index(idx, cfg) {
                cfg.save();
                logger::info(
                    "SETTINGS",
                    &format!("Dropdown {:?} -> {}", kind, kind.options()[idx]),
                );
                return SettingsAction::ConfigChanged;
            }
            return SettingsAction::None;
        }
        if let ControlId::Dropdown(kind) = hit {
            if matches!(self.open_dropdown, Some((k, _)) if k == kind) {
                self.open_dropdown = None;
            } else if let Some(anchor) = self.slider_rect(hit) {
                self.open_dropdown = Some((kind, anchor));
            }
            return SettingsAction::None;
        }
        if self.open_dropdown.is_some() {
            self.open_dropdown = None;
            return SettingsAction::None;
        }

        match hit {
            ControlId::TitleBar => SettingsAction::StartDragTitleBar,
            ControlId::BtnMinimize => {
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_MINIMIZE);
                }
                SettingsAction::None
            }
            ControlId::BtnClose => SettingsAction::CloseRequested,
            ControlId::BtnCheckUpdates => SettingsAction::CheckUpdates,
            ControlId::ToggleAutoCheckUpdates => {
                cfg.auto_check_updates = !cfg.auto_check_updates;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::Nav(tab) => {
                self.open_dropdown = None;
                self.active_tab = tab;
                self.scroll_y = 0.0;
                self.max_scroll_y = 0.0;
                self.sync_telemetry_timer();
                SettingsAction::None
            }
            ControlId::MaterialCard(mat) => {
                if cfg.material != mat {
                    cfg.material = mat;
                    cfg.save();
                    logger::info("SETTINGS", &format!("Material changed -> {:?}", mat));
                    return SettingsAction::ConfigChanged;
                }
                SettingsAction::None
            }
            ControlId::ToggleStartAtSignIn | ControlId::ResetParam(ResetField::StartAtSignIn) => {
                if hit == ControlId::ResetParam(ResetField::StartAtSignIn)
                    && !crate::desktop::starts_at_sign_in()
                {
                    return SettingsAction::None;
                }
                let enabled = hit == ControlId::ToggleStartAtSignIn
                    && !crate::desktop::starts_at_sign_in();
                if let Err(err) = crate::desktop::set_start_at_sign_in(enabled) {
                    logger::warn("SETTINGS", &format!("Could not update sign-in startup: {err}"));
                    self.general_error = Some("无法更新开机自启，请检查启动项权限和程序路径长度。");
                } else {
                    self.general_error = None;
                }
                SettingsAction::None
            }
            ControlId::ToggleHideInFullscreen => {
                cfg.hide_in_fullscreen = !cfg.hide_in_fullscreen;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleHideFromCapture | ControlId::ResetParam(ResetField::HideFromCapture) => {
                let enabled = hit == ControlId::ToggleHideFromCapture && !cfg.hide_from_capture;
                let effective = enabled || cfg.material == GlassMaterial::LiquidGlass;
                if let Err(err) = crate::desktop::exclude_from_capture(island, effective) {
                    logger::warn("SETTINGS", &format!("Could not update capture exclusion: {err}"));
                    self.general_error = Some(if crate::desktop::supports_capture_exclusion() {
                        "无法更新截图隐藏，Windows 未能更改此窗口的捕获设置。"
                    } else {
                        "截图隐藏需要 Windows 10 2004 或更高版本。"
                    });
                    return SettingsAction::None;
                }
                self.general_error = None;
                cfg.hide_from_capture = enabled;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleToastEnabled => {
                cfg.toast_enabled = !cfg.toast_enabled;
                logger::info(
                    "SETTINGS",
                    &format!("Toast notifications -> {}", cfg.toast_enabled),
                );
                SettingsAction::ConfigChanged
            }
            ControlId::TogglePerformanceMode => {
                cfg.performance_mode = !cfg.performance_mode;
                cfg.save();
                logger::info(
                    "SETTINGS",
                    &format!("Performance mode -> {}", cfg.performance_mode),
                );
                SettingsAction::ConfigChanged
            }
            ControlId::SliderBlur
            | ControlId::SliderOpacity
            | ControlId::SliderSolidOpacity
            | ControlId::SliderLiquidGlassBgOpacity
            | ControlId::SliderLiquidGlassSpecular
            | ControlId::SliderLiquidGlassRefraction
            | ControlId::SliderExpandDelay
            | ControlId::SliderCollapseDelay
            | ControlId::SliderTopOffset
            | ControlId::SliderExpandedWidth
            | ControlId::SliderStiffness
            | ControlId::SliderBounce => {
                self.dragging_slider = Some(hit);
                unsafe {
                    SetCapture(self.hwnd);
                }
                if let Some(r) = self.slider_rect(hit) {
                    let ratio = clamp01((lx - r.x) / r.w.max(1.0));
                    if apply_slider_ratio(hit, ratio, cfg) {
                        return SettingsAction::ConfigChanged;
                    }
                }
                SettingsAction::None
            }
            ControlId::ToggleAcrylicBorder => {
                cfg.acrylic_border = !cfg.acrylic_border;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleLiquidGlassBg => {
                cfg.liquid_glass_bg_enabled = !cfg.liquid_glass_bg_enabled;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleLiquidGlassSpecular => {
                cfg.liquid_glass_specular_enabled = !cfg.liquid_glass_specular_enabled;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleLiquidGlassRefraction => {
                cfg.liquid_glass_refraction_enabled = !cfg.liquid_glass_refraction_enabled;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleTransitionBlur => {
                cfg.transition_blur = !cfg.transition_blur;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleCoverAccent => {
                cfg.accent_from_cover = !cfg.accent_from_cover;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleAutoScale => {
                cfg.auto_scale = !cfg.auto_scale;
                cfg.save();
                logger::info(
                    "SETTINGS",
                    &format!("Auto scale -> {} (manual={}%)", cfg.auto_scale, cfg.manual_scale_percent),
                );
                SettingsAction::ConfigChanged
            }
            ControlId::ResetParam(field) => {
                if field.reset(cfg) {
                    cfg.save();
                    logger::info("SETTINGS", &format!("Reset parameter {:?}", field));
                    return SettingsAction::ConfigChanged;
                }
                SettingsAction::None
            }
            ControlId::ToggleSmtcAutoSelect => {
                cfg.smtc_auto_select = !cfg.smtc_auto_select;
                if !cfg.smtc_auto_select && cfg.smtc_manual_source_id.is_empty() {
                    if let Some((first_id, _)) = self.smtc_session_choices.first() {
                        cfg.smtc_manual_source_id = first_id.clone();
                    }
                }
                logger::info("SETTINGS", &format!("SMTC auto select -> {}", cfg.smtc_auto_select));
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleCompactTitle => {
                cfg.show_compact_title = !cfg.show_compact_title;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleVisualizer => {
                cfg.show_visualizer = !cfg.show_visualizer;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleShowIdle => {
                cfg.show_when_idle = !cfg.show_when_idle;
                cfg.save();
                SettingsAction::ConfigChanged
            }
            ControlId::ToggleLyricsEnabled => {
                cfg.lyrics_enabled = !cfg.lyrics_enabled;
                cfg.save();
                logger::info("SETTINGS", &format!("Lyrics enabled -> {}", cfg.lyrics_enabled));
                SettingsAction::ConfigChanged
            }
            ControlId::BtnLyricOffsetMinus => {
                cfg.lyrics_offset_secs -= 0.1;
                cfg.sanitize();
                cfg.save();
                logger::info("SETTINGS", &format!("Lyrics offset -> {:.1}s", cfg.lyrics_offset_secs));
                SettingsAction::ConfigChanged
            }
            ControlId::BtnLyricOffsetPlus => {
                cfg.lyrics_offset_secs += 0.1;
                cfg.sanitize();
                cfg.save();
                logger::info("SETTINGS", &format!("Lyrics offset -> {:.1}s", cfg.lyrics_offset_secs));
                SettingsAction::ConfigChanged
            }
            ControlId::Dropdown(_) | ControlId::DropdownOption(_, _) => SettingsAction::None,
            ControlId::BtnOpenRepo => {
                open_url("https://github.com/GEORGEWWWU/Wacisland");
                SettingsAction::None
            }
            ControlId::BtnOpenHomepage => {
                open_url("https://georgewu.top");
                SettingsAction::None
            }
            ControlId::BtnOpenBlog => {
                open_url("https://blog.georgewu.top");
                SettingsAction::None
            }
            ControlId::BtnOpenConfigDir => {
                if let Some(dir) = AppConfig::config_path().parent() {
                    let wide = windows::core::HSTRING::from(dir.as_os_str());
                    unsafe {
                        ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOW);
                    }
                }
                SettingsAction::None
            }
            ControlId::BtnOpenLogFile => {
                let path = logger::log_path();
                let wide = windows::core::HSTRING::from(path.as_os_str());
                unsafe {
                    ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOW);
                }
                SettingsAction::None
            }
            ControlId::BtnResetDefaults => {
                if !self.reset_confirm_pending {
                    self.reset_confirm_pending = true;
                    return SettingsAction::None;
                }
                self.reset_confirm_pending = false;
                if crate::desktop::starts_at_sign_in() {
                    if let Err(err) = crate::desktop::set_start_at_sign_in(false) {
                        logger::warn("SETTINGS", &format!("Could not reset sign-in startup: {err}"));
                        self.general_error = Some("无法恢复开机自启设置，请检查 Windows 启动项权限。");
                        self.active_tab = SettingsTab::General;
                        self.sync_telemetry_timer();
                        return SettingsAction::None;
                    }
                }
                if cfg.hide_from_capture || cfg.material == GlassMaterial::LiquidGlass {
                    if let Err(err) = crate::desktop::exclude_from_capture(island, false) {
                        logger::warn("SETTINGS", &format!("Could not reset capture exclusion: {err}"));
                        self.general_error = Some("无法恢复截图隐藏，Windows 未能更改此窗口的捕获设置。");
                        self.active_tab = SettingsTab::General;
                        self.sync_telemetry_timer();
                        return SettingsAction::None;
                    }
                }
                self.general_error = None;
                *cfg = AppConfig::default();
                cfg.save();
                logger::info("SETTINGS", "Reset all settings to defaults (double-confirmed)");
                SettingsAction::ConfigChanged
            }
        }
    }

    /// 处理左键抬起：结束滑杆拖拽、释放鼠标捕获并落盘本次拖动结果。
    pub fn on_lbutton_up(&mut self, cfg: &AppConfig) -> bool {
        if self.dragging_slider.take().is_some() {
            self.last_activity_at = Instant::now();
            unsafe {
                let _ = ReleaseCapture();
            }
            cfg.save();
            return true;
        }
        false
    }

// ===== 绘制：每帧重建命中区，按当前标签页绘制内容再用 D2D 提交 =====

    /// 绘制一帧：清理命中区、画窗口底色与左侧导航、按活动页绘制内容，
    /// 最后绘制浮层下拉框并 Present。所有尺寸都以 DIP 表示，D2D 依 DPI 自动缩放。
    pub fn render(
        &mut self,
        gpu: &GpuContext,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        current_fps: f32,
    ) {
        if unsafe { IsIconic(self.hwnd).as_bool() } {
            return;
        }
        self.resize_for_dpi(gpu, unsafe { GetDpiForWindow(self.hwnd) }, None);
        let Some(target_bitmap) = &self.target_bitmap else { return };
        let is_dark = cfg.is_dark_effective();
        if is_dark != self.last_dark_applied {
            apply_window_glass_frame(self.hwnd, is_dark, self._comp.has_host_backdrop);
            self.last_dark_applied = is_dark;
        }

        let theme = Theme::from_dark(is_dark);
        self.zones.clear();

        let (ws_mb, priv_mb) = get_process_memory_mb();
        self.last_tele_ws_tenth = (ws_mb * 10.0).round().max(0.0) as u32;
        self.last_tele_priv_tenth = (priv_mb * 10.0).round().max(0.0) as u32;
        self.last_tele_fps = current_fps.round().max(0.0) as u32;

        unsafe {
            self.dc.SetTarget(target_bitmap);
            self.dc.BeginDraw();
            self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            self.dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            self.dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));

            // Translucent Acrylic glass overlay tint (crisp 8dp rounded on Win10)
            let win_r = if windows_version().is_win11() { 0.0 } else { 8.0 };
            fill_rr(
                &self.dc,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: SETTINGS_W_DIP,
                    h: SETTINGS_H_DIP,
                },
                win_r,
                theme.window_tint,
            );

            // --- Compact Left Navigation Rail (172 dp) ---
            let rail_w = 172.0;
            fill_rr(
                &self.dc,
                Rect {
                    x: 0.0,
                    y: 0.0,
                    w: rail_w,
                    h: SETTINGS_H_DIP,
                },
                0.0,
                theme.rail_bg,
            );
            // Vertical hairline separator
            fill_rr(
                &self.dc,
                Rect {
                    x: rail_w,
                    y: 0.0,
                    w: 1.0,
                    h: SETTINGS_H_DIP,
                },
                0.0,
                theme.divider,
            );

            // Draggable top titlebar hit zone
            self.zones.push(HitZone {
                id: ControlId::TitleBar,
                rect: Rect {
                    x: 0.0,
                    y: 0.0,
                    w: SETTINGS_W_DIP - 80.0,
                    h: 40.0,
                },
            });

            // Compact Brand Header inside rail
            let brand_box = Rect {
                x: 14.0,
                y: 16.0,
                w: 28.0,
                h: 28.0,
            };
            fill_rr(&self.dc, brand_box, 6.0, theme.active_bg);
            stroke_rr(&self.dc, brand_box, 6.0, 1.0, theme.card_border);
            self.svg.draw(
                &self.dc,
                IconKind::Brand,
                brand_box.x + 14.0,
                brand_box.y + 14.0,
                18.0,
                theme.accent_hex,
                1.0,
            );
            draw_text_s(
                &self.dc,
                "Wacisland",
                &self.fmt_brand,
                Rect {
                    x: 50.0,
                    y: 14.0,
                    w: 112.0,
                    h: 18.0,
                },
                theme.text_primary,
            );
            draw_text_s(
                &self.dc,
                concat!("v", env!("CARGO_PKG_VERSION"), " · Native"),
                &self.fmt_row_sub,
                Rect {
                    x: 50.0,
                    y: 31.0,
                    w: 112.0,
                    h: 14.0,
                },
                theme.text_muted,
            );

            // Nav items (tight 32dp rows, 5dp radius)
            let nav_items = [
                (SettingsTab::General, IconKind::Settings, "通用设置"),
                (SettingsTab::Appearance, IconKind::Sparkles, "外观与材质"),
                (SettingsTab::Media, IconKind::Music, "媒体与待机"),
                (SettingsTab::Layout, IconKind::Sliders, "布局与交互"),
                (SettingsTab::About, IconKind::Cpu, "性能与关于"),
            ];
            for (i, (tab, icon, label)) in nav_items.iter().enumerate() {
                let nr = Rect {
                    x: 8.0,
                    y: 62.0 + (i as f32) * 36.0,
                    w: rail_w - 16.0,
                    h: 32.0,
                };
                self.zones.push(HitZone {
                    id: ControlId::Nav(*tab),
                    rect: nr,
                });
                let active = self.active_tab == *tab;
                let hovered = self.hovered == Some(ControlId::Nav(*tab));
                if active {
                    fill_rr(&self.dc, nr, 5.0, theme.active_bg);
                    fill_rr(
                        &self.dc,
                        Rect {
                            x: nr.x + 1.5,
                            y: nr.y + 8.0,
                            w: 2.5,
                            h: 16.0,
                        },
                        1.25,
                        theme.accent,
                    );
                } else if hovered {
                    fill_rr(&self.dc, nr, 5.0, theme.hover_bg);
                }
                self.svg.draw(
                    &self.dc,
                    *icon,
                    nr.x + 18.0,
                    nr.y + nr.h * 0.5,
                    14.5,
                    if active {
                        theme.icon_primary
                    } else {
                        theme.icon_muted
                    },
                    if active { 1.0 } else { 0.85 },
                );
                draw_text_s(
                    &self.dc,
                    label,
                    &self.fmt_nav,
                    Rect {
                        x: nr.x + 34.0,
                        y: nr.y,
                        w: nr.w - 40.0,
                        h: nr.h,
                    },
                    if active {
                        theme.text_primary
                    } else {
                        theme.text_secondary
                    },
                );
            }

            // Compact Bottom Telemetry Card on Rail
            let tele = Rect {
                x: 8.0,
                y: SETTINGS_H_DIP - 54.0,
                w: rail_w - 16.0,
                h: 44.0,
            };
            draw_card(&self.dc, tele, &theme);
            fill_rr(
                &self.dc,
                Rect {
                    x: tele.x + 10.0,
                    y: tele.y + 11.0,
                    w: 6.0,
                    h: 6.0,
                },
                3.0,
                rgba(0.18, 0.80, 0.48, 0.95),
            );
            draw_text_s(
                &self.dc,
                &format!("内存 {:.1} MB", ws_mb),
                &self.fmt_section,
                Rect {
                    x: tele.x + 21.0,
                    y: tele.y + 6.0,
                    w: tele.w - 26.0,
                    h: 16.0,
                },
                theme.text_primary,
            );
            draw_text_s(
                &self.dc,
                if gpu.is_hardware {
                    "GPU 硬件加速"
                } else {
                    "WARP 回退"
                },
                &self.fmt_row_sub,
                Rect {
                    x: tele.x + 10.0,
                    y: tele.y + 23.0,
                    w: tele.w - 16.0,
                    h: 15.0,
                },
                theme.text_muted,
            );

            // --- Window Caption Buttons (Top-Right, crisp 5dp) ---
            let min_r = Rect {
                x: SETTINGS_W_DIP - 74.0,
                y: 8.0,
                w: 32.0,
                h: 26.0,
            };
            let close_r = Rect {
                x: SETTINGS_W_DIP - 38.0,
                y: 8.0,
                w: 32.0,
                h: 26.0,
            };
            self.zones.push(HitZone {
                id: ControlId::BtnMinimize,
                rect: min_r,
            });
            self.zones.push(HitZone {
                id: ControlId::BtnClose,
                rect: close_r,
            });

            if self.hovered == Some(ControlId::BtnMinimize) {
                fill_rr(&self.dc, min_r, 5.0, theme.hover_bg);
            }
            self.svg.draw(
                &self.dc,
                IconKind::Minimize,
                min_r.x + 16.0,
                min_r.y + 13.0,
                13.0,
                theme.icon_primary,
                0.85,
            );

            let close_hov = self.hovered == Some(ControlId::BtnClose);
            if close_hov {
                fill_rr(&self.dc, close_r, 5.0, rgba(0.86, 0.22, 0.26, 0.92));
            }
            self.svg.draw(
                &self.dc,
                IconKind::Close,
                close_r.x + 16.0,
                close_r.y + 13.0,
                13.0,
                if close_hov { 0xFFFFFF } else { theme.icon_primary },
                0.92,
            );

            // --- Right Content Area (tight 18dp horizontal inset) ---
            let content_x = rail_w + 18.0;
            let content_w = SETTINGS_W_DIP - content_x - 18.0;

            match self.active_tab {
                SettingsTab::General => {
                    self.max_scroll_y = 0.0;
                    self.scroll_y = 0.0;
                    self.render_general_tab(content_x, content_w, cfg, &theme);
                }
                SettingsTab::Appearance => {
                    self.max_scroll_y = 0.0;
                    self.scroll_y = 0.0;
                    self.render_appearance_tab(content_x, content_w, cfg, &theme);
                }
                SettingsTab::Media => {
                    self.render_media_tab(content_x, content_w, cfg, media, &theme);
                }
                SettingsTab::Layout => {
                    self.max_scroll_y = 0.0;
                    self.scroll_y = 0.0;
                    self.render_layout_tab(content_x, content_w, cfg, &theme);
                }
                SettingsTab::About => {
                    self.max_scroll_y = 0.0;
                    self.scroll_y = 0.0;
                    self.render_about_tab(
                        content_x,
                        content_w,
                        gpu,
                        cfg,
                        ws_mb,
                        priv_mb,
                        current_fps,
                        &theme,
                    );
                }
            }

            // Render active floating dropdown popup LAST so it layers above all cards & intercepts clicks
            if let Some((kind, anchor)) = self.open_dropdown {
                let dynamic_labels: Vec<&str> = if kind == DropdownKind::SmtcSession {
                    if self.smtc_session_choices.is_empty() {
                        vec!["暂无活跃会话"]
                    } else {
                        self.smtc_session_choices
                            .iter()
                            .map(|(_, label)| label.as_str())
                            .collect()
                    }
                } else {
                    Vec::new()
                };
                let options: &[&str] = if kind == DropdownKind::SmtcSession {
                    &dynamic_labels
                } else {
                    kind.options()
                };
                let selected_idx = if kind == DropdownKind::SmtcSession {
                    self.smtc_session_choices
                        .iter()
                        .position(|(id, _)| id.eq_ignore_ascii_case(&cfg.smtc_manual_source_id))
                        .unwrap_or(0)
                } else {
                    kind.selected_index(cfg)
                };
                let item_h = if kind == DropdownKind::AcrylicBorderOpacity {
                    // Fit all eleven values above the appearance row without covering its trigger.
                    23.0
                } else {
                    28.0
                };
                let popup_h = options.len() as f32 * item_h + 6.0;
                let py = if anchor.y + anchor.h + 4.0 + popup_h <= SETTINGS_H_DIP - 8.0 {
                    anchor.y + anchor.h + 4.0
                } else {
                    (anchor.y - popup_h - 4.0).max(8.0)
                };
                let popup_rect = Rect {
                    x: anchor.x,
                    y: py,
                    w: anchor.w,
                    h: popup_h,
                };
                let hov_idx = match self.hovered {
                    Some(ControlId::DropdownOption(k, idx)) if k == kind => Some(idx),
                    _ => None,
                };
                draw_dropdown_popup(
                    &self.dc,
                    &mut self.svg,
                    popup_rect,
                    options,
                    item_h,
                    selected_idx,
                    hov_idx,
                    &theme,
                    &self.fmt_nav,
                );
                for i in 0..options.len() {
                    self.zones.push(HitZone {
                        id: ControlId::DropdownOption(kind, i),
                        rect: Rect {
                            x: popup_rect.x + 3.0,
                            y: popup_rect.y + 3.0 + (i as f32) * item_h,
                            w: popup_rect.w - 6.0,
                            h: item_h,
                        },
                    });
                }
            }

            let _ = self.dc.EndDraw(None, None);
            // Non-blocking Present(0, 0): DWM composites on VSync without stalling UI input
            let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
            // Detach target between event-driven frames so idle GPU trimming can release scratch state
            self.dc.SetTarget(None);
        }
    }

// ===== 各标签页绘制 =====

    /// 绘制「通用设置」页：开机自启、性能模式、更新检查与系统通知。
    fn render_general_tab(&mut self, cx: f32, cw: f32, cfg: &AppConfig, theme: &Theme) {
        draw_text_s(
            &self.dc, "通用设置", &self.fmt_page_title,
            Rect { x: cx, y: 16.0, w: cw, h: 24.0 }, theme.text_primary,
        );
        let row_h = 46.0;
        let card = Rect { x: cx, y: 52.0, w: cw, h: row_h * 4.0 };
        draw_card(&self.dc, card, theme);
        let rows = [
            (
                IconKind::Brand, "开机自启", "登录 Windows 后自动启动 Wacisland",
                ControlId::ToggleStartAtSignIn, ResetField::StartAtSignIn,
                crate::desktop::starts_at_sign_in(),
            ),
            (
                IconKind::Cpu, "性能模式",
                "开启后节能降帧并跳过离屏模糊",
                ControlId::TogglePerformanceMode, ResetField::PerformanceMode, cfg.performance_mode,
            ),
            (
                IconKind::Layers, "全屏时隐藏", "全屏游戏、视频或独占全屏期间隐藏灵动岛，退出全屏后恢复",
                ControlId::ToggleHideInFullscreen, ResetField::HideInFullscreen, cfg.hide_in_fullscreen,
            ),
            (
                IconKind::Eye, "截图时隐藏",
                if crate::desktop::supports_capture_exclusion() {
                    "从 Windows 屏幕捕获画面中排除灵动岛，桌面上仍可操作"
                } else {
                    "需要 Windows 10 2004 或更高版本"
                },
                ControlId::ToggleHideFromCapture, ResetField::HideFromCapture, cfg.hide_from_capture,
            ),
        ];
        for (i, (icon, title, description, control, reset, enabled)) in rows.into_iter().enumerate() {
            let row = Rect { y: card.y + row_h * i as f32, h: row_h, ..card };
            if i > 0 {
                self.draw_divider(card.x + 12.0, row.y, card.w - 24.0, theme);
            }
            draw_setting_row_header(
                &self.dc, &mut self.svg, row, icon, title, description,
                theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
            );
            let toggle = Rect { x: row.x + row.w - 78.0, y: row.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
            self.zones.push(HitZone { id: control, rect: toggle });
            draw_toggle(&self.dc, toggle, enabled, self.hovered == Some(control), theme);
            self.push_reset_btn(row, reset, cfg, theme);
        }

        let update_card = Rect { x: cx, y: card.y + card.h + 12.0, w: cw, h: row_h };
        draw_card(&self.dc, update_card, theme);
        let toggle = Rect {
            x: update_card.x + update_card.w - 78.0,
            y: update_card.y + (row_h - 20.0) * 0.5,
            w: 38.0,
            h: 20.0,
        };
        let button = Rect {
            x: toggle.x - 112.0,
            y: update_card.y + (row_h - 28.0) * 0.5,
            w: 100.0,
            h: 28.0,
        };
        draw_setting_row_header(
            &self.dc, &mut self.svg, update_card, IconKind::Layers, "启动时自动检查更新",
            "发现新版时弹窗提示", theme, &self.fmt_row_title, &self.fmt_row_sub,
            update_card.x + update_card.w - button.x + 10.0,
        );
        self.zones.push(HitZone { id: ControlId::BtnCheckUpdates, rect: button });
        draw_action_button(
            &self.dc, &mut self.svg, button, IconKind::Reset, "检查更新", false,
            self.hovered == Some(ControlId::BtnCheckUpdates), theme, &self.fmt_btn,
        );
        self.zones.push(HitZone { id: ControlId::ToggleAutoCheckUpdates, rect: toggle });
        draw_toggle(&self.dc, toggle, cfg.auto_check_updates, self.hovered == Some(ControlId::ToggleAutoCheckUpdates), theme);
        self.push_reset_btn(update_card, ResetField::AutoCheckUpdates, cfg, theme);

        // Collapse the notification rows when their master toggle is off.
        let toast_rows = if !cfg.toast_enabled {
            1.0
        } else if cfg.toast_sound == ToastSound::Mute {
            2.0
        } else {
            3.0
        };
        let card2 = Rect { x: cx, y: update_card.y + update_card.h + 12.0, w: cw, h: row_h * toast_rows };
        draw_card(&self.dc, card2, theme);

        let tr0 = Rect { x: card2.x, y: card2.y, w: card2.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, tr0, IconKind::Sparkles,
            "系统通知",
            "在灵动岛上以紧凑卡片显示 Windows 系统通知",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let tt0 = Rect { x: tr0.x + tr0.w - 78.0, y: tr0.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        self.zones.push(HitZone { id: ControlId::ToggleToastEnabled, rect: tt0 });
        draw_toggle(&self.dc, tt0, cfg.toast_enabled, self.hovered == Some(ControlId::ToggleToastEnabled), theme);
        self.push_reset_btn(tr0, ResetField::ToastEnabled, cfg, theme);

        if cfg.toast_enabled {
            self.draw_divider(card2.x + 12.0, card2.y + row_h, card2.w - 24.0, theme);

            let tr1 = Rect { x: card2.x, y: card2.y + row_h, w: card2.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, tr1, IconKind::Music,
                "通知提示音",
                "收到系统通知时播放的提示音",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
            );
            let dd_sound = Rect { x: tr1.x + tr1.w - 172.0, y: tr1.y + (row_h - 26.0) * 0.5, w: 132.0, h: 26.0 };
            self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::ToastSound), rect: dd_sound });
            draw_dropdown(
                &self.dc, &mut self.svg, dd_sound,
                DropdownKind::ToastSound.options()[DropdownKind::ToastSound.selected_index(cfg)],
                matches!(self.open_dropdown, Some((DropdownKind::ToastSound, _))),
                self.hovered == Some(ControlId::Dropdown(DropdownKind::ToastSound)),
                theme, &self.fmt_nav,
            );
            self.push_reset_btn(tr1, ResetField::ToastSound, cfg, theme);

            if cfg.toast_sound != ToastSound::Mute {
                self.draw_divider(card2.x + 12.0, card2.y + row_h * 2.0, card2.w - 24.0, theme);

                let tr2 = Rect { x: card2.x, y: card2.y + row_h * 2.0, w: card2.w, h: row_h };
                draw_setting_row_header(
                    &self.dc, &mut self.svg, tr2, IconKind::Sliders,
                    "提示音音量",
                    "调节系统通知提示音的播放音量",
                    theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
                );
                let dd_vol = Rect { x: tr2.x + tr2.w - 172.0, y: tr2.y + (row_h - 26.0) * 0.5, w: 132.0, h: 26.0 };
                self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::ToastVolume), rect: dd_vol });
                draw_dropdown(
                    &self.dc, &mut self.svg, dd_vol,
                    DropdownKind::ToastVolume.options()[DropdownKind::ToastVolume.selected_index(cfg)],
                    matches!(self.open_dropdown, Some((DropdownKind::ToastVolume, _))),
                    self.hovered == Some(ControlId::Dropdown(DropdownKind::ToastVolume)),
                    theme, &self.fmt_nav,
                );
                self.push_reset_btn(tr2, ResetField::ToastVolume, cfg, theme);
            }
        }

        if let Some(error) = self.general_error {
            draw_text_s(
                &self.dc, error, &self.fmt_row_title,
                Rect { x: cx, y: card2.y + card2.h + 10.0, w: cw, h: 22.0 }, theme.text_primary,
            );
        }
    }

    /// 绘制「外观与材质」页：材质预览卡与随材质变化的滑杆/开关行。
    /// 行的数量随所选材质与自动缩放开关动态增减，卡片高度据此重算。
    fn render_appearance_tab(&mut self, cx: f32, cw: f32, cfg: &AppConfig, theme: &Theme) {
        draw_text_s(
            &self.dc,
            "外观与材质",
            &self.fmt_page_title,
            Rect {
                x: cx,
                y: 16.0,
                w: cw,
                h: 24.0,
            },
            theme.text_primary,
        );
        draw_text_s(
            &self.dc,
            "Direct2D 1.3 + Windows.UI.Composition 原生 GPU 合成管线",
            &self.fmt_row_sub,
            Rect {
                x: cx,
                y: 42.0,
                w: cw,
                h: 16.0,
            },
            theme.text_muted,
        );

        // 3 Compact Material Preview Cards: Solid | Acrylic | LiquidGlass
        let gap = 10.0;
        let card_w = (cw - gap * 2.0) / 3.0;
        let mats = [
            GlassMaterial::Solid,
            GlassMaterial::Acrylic,
            GlassMaterial::LiquidGlass,
        ];
        for (i, mat) in mats.iter().enumerate() {
            let r = Rect {
                x: cx + (i as f32) * (card_w + gap),
                y: 66.0,
                w: card_w,
                h: 102.0,
            };
            self.zones.push(HitZone {
                id: ControlId::MaterialCard(*mat),
                rect: r,
            });
            draw_material_card(
                &self.dc,
                &mut self.svg,
                r,
                *mat,
                cfg.material == *mat,
                self.hovered == Some(ControlId::MaterialCard(*mat)),
                theme,
                &self.fmt_row_title,
                &self.fmt_row_sub,
            );
        }

        // Material controls, theme and island scaling.
        let is_acrylic = cfg.material == GlassMaterial::Acrylic;
        let is_liquid_glass = cfg.material == GlassMaterial::LiquidGlass;
        let is_solid = cfg.material == GlassMaterial::Solid;
        let border_opacity_kind = DropdownKind::AcrylicBorderOpacity;
        if !is_acrylic && matches!(self.open_dropdown, Some((kind, _)) if kind == border_opacity_kind) {
            self.open_dropdown = None;
        }
        let row_h = 44.0;
        let material_rows = match cfg.material {
            GlassMaterial::Acrylic => 3.0,
            GlassMaterial::LiquidGlass => 3.0,
            GlassMaterial::Solid => 1.0,
        };
        let scale_rows = if cfg.auto_scale { 0.0 } else { 1.0 };
        let row_count = material_rows + 4.0 + scale_rows;
        let card = Rect {
            x: cx,
            y: 176.0,
            w: cw,
            h: row_h * row_count,
        };
        draw_card(&self.dc, card, theme);
        let mut idx = 0.0;

        if is_acrylic {
            let r1 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, r1, IconKind::Layers,
                "亚克力模糊强度",
                "调节桌面实时高斯模糊半径",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
            );
            let s1 = Rect { x: r1.x + r1.w - 226.0, y: r1.y + (row_h - 24.0) * 0.5, w: 128.0, h: 24.0 };
            self.zones.push(HitZone { id: ControlId::SliderBlur, rect: s1 });
            draw_slider(
                &self.dc, s1,
                (cfg.blur_strength - ACRYLIC_BLUR_MIN) / (ACRYLIC_BLUR_MAX - ACRYLIC_BLUR_MIN),
                &format!("{:.0} px", cfg.blur_strength),
                self.hovered == Some(ControlId::SliderBlur),
                self.dragging_slider == Some(ControlId::SliderBlur),
                theme, &self.fmt_badge,
            );
            self.push_reset_btn(r1, ResetField::BlurStrength, cfg, theme);
            idx += 1.0;

            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
            let r2 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, r2, IconKind::Eye,
                "亚克力着墨浓度",
                "平衡背景通透度与前景文字的清晰对比度",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
            );
            let s2 = Rect { x: r2.x + r2.w - 226.0, y: r2.y + (row_h - 24.0) * 0.5, w: 128.0, h: 24.0 };
            self.zones.push(HitZone { id: ControlId::SliderOpacity, rect: s2 });
            draw_slider(
                &self.dc, s2,
                (cfg.glass_opacity - ACRYLIC_TINT_OPACITY_MIN)
                    / (ACRYLIC_TINT_OPACITY_MAX - ACRYLIC_TINT_OPACITY_MIN),
                &format!("{:.0}%", cfg.glass_opacity * 100.0),
                self.hovered == Some(ControlId::SliderOpacity),
                self.dragging_slider == Some(ControlId::SliderOpacity),
                theme, &self.fmt_badge,
            );
            self.push_reset_btn(r2, ResetField::GlassOpacity, cfg, theme);
            idx += 1.0;

            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
            let border_row = Rect {
                x: card.x,
                y: card.y + row_h * idx,
                w: card.w,
                h: row_h,
            };
            draw_setting_row_header(
                &self.dc,
                &mut self.svg,
                border_row,
                IconKind::Layers,
                "亚克力边框",
                "调节灵动岛白色描边的透明度",
                theme,
                &self.fmt_row_title,
                &self.fmt_row_sub,
                168.0,
            );
            let border_toggle = Rect {
                x: border_row.x + border_row.w - 78.0,
                y: border_row.y + (row_h - 20.0) * 0.5,
                w: 38.0,
                h: 20.0,
            };
            let opacity_dropdown = Rect {
                x: border_toggle.x - 8.0 - 72.0,
                y: border_row.y + (row_h - 26.0) * 0.5,
                w: 72.0,
                h: 26.0,
            };
            let opacity_control = ControlId::Dropdown(border_opacity_kind);
            self.zones.push(HitZone {
                id: opacity_control,
                rect: opacity_dropdown,
            });
            draw_dropdown(
                &self.dc,
                &mut self.svg,
                opacity_dropdown,
                border_opacity_kind.options()[border_opacity_kind.selected_index(cfg)],
                matches!(self.open_dropdown, Some((kind, _)) if kind == border_opacity_kind),
                self.hovered == Some(opacity_control),
                theme,
                &self.fmt_nav,
            );
            self.zones.push(HitZone {
                id: ControlId::ToggleAcrylicBorder,
                rect: border_toggle,
            });
            draw_toggle(
                &self.dc,
                border_toggle,
                cfg.acrylic_border,
                self.hovered == Some(ControlId::ToggleAcrylicBorder),
                theme,
            );
            self.push_reset_btn(border_row, ResetField::AcrylicBorder, cfg, theme);
            idx += 1.0;
        } else if is_liquid_glass {
            let lg_rows = [
                (
                    IconKind::Eye,
                    "背景叠层",
                    "调节暗/浅色背景叠层透明度",
                    cfg.liquid_glass_bg_enabled,
                    (cfg.liquid_glass_bg_opacity - LIQUID_GLASS_BG_OPACITY_MIN)
                        / (LIQUID_GLASS_BG_OPACITY_MAX - LIQUID_GLASS_BG_OPACITY_MIN),
                    format!("{:.0}%", cfg.liquid_glass_bg_opacity * 100.0),
                    ControlId::SliderLiquidGlassBgOpacity,
                    ControlId::ToggleLiquidGlassBg,
                    ResetField::LiquidGlassBg,
                ),
                (
                    IconKind::Sparkles,
                    "上下高光",
                    "开启并调节顶部主高光与底部次高光",
                    cfg.liquid_glass_specular_enabled,
                    (cfg.liquid_glass_specular_strength - LIQUID_GLASS_SPECULAR_MIN)
                        / (LIQUID_GLASS_SPECULAR_MAX - LIQUID_GLASS_SPECULAR_MIN),
                    format!("{:.0}%", cfg.liquid_glass_specular_strength * 100.0),
                    ControlId::SliderLiquidGlassSpecular,
                    ControlId::ToggleLiquidGlassSpecular,
                    ResetField::LiquidGlassSpecular,
                ),
                (
                    IconKind::Layers,
                    "内边缘折射",
                    "开启并调节胶囊内边缘真实折射强度",
                    cfg.liquid_glass_refraction_enabled,
                    (cfg.liquid_glass_refraction_strength - LIQUID_GLASS_REFRACTION_MIN)
                        / (LIQUID_GLASS_REFRACTION_MAX - LIQUID_GLASS_REFRACTION_MIN),
                    format!("{:.0}%", cfg.liquid_glass_refraction_strength * 100.0),
                    ControlId::SliderLiquidGlassRefraction,
                    ControlId::ToggleLiquidGlassRefraction,
                    ResetField::LiquidGlassRefraction,
                ),
            ];
            for (i, (icon, title, sub, enabled, ratio, badge, slider_id, toggle_id, reset_field)) in
                lg_rows.into_iter().enumerate()
            {
                if i > 0 {
                    self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
                }
                let row = Rect {
                    x: card.x,
                    y: card.y + row_h * idx,
                    w: card.w,
                    h: row_h,
                };
                let right_reserve = if enabled { 258.0 } else { 88.0 };
                draw_setting_row_header(
                    &self.dc,
                    &mut self.svg,
                    row,
                    icon,
                    title,
                    sub,
                    theme,
                    &self.fmt_row_title,
                    &self.fmt_row_sub,
                    right_reserve,
                );
                if enabled {
                    let sr = Rect {
                        x: row.x + row.w - 250.0,
                        y: row.y + (row_h - 24.0) * 0.5,
                        w: 104.0,
                        h: 24.0,
                    };
                    self.zones.push(HitZone {
                        id: slider_id,
                        rect: sr,
                    });
                    draw_slider(
                        &self.dc,
                        sr,
                        ratio,
                        &badge,
                        self.hovered == Some(slider_id),
                        self.dragging_slider == Some(slider_id),
                        theme,
                        &self.fmt_badge,
                    );
                }
                let tr = Rect {
                    x: row.x + row.w - 78.0,
                    y: row.y + (row_h - 20.0) * 0.5,
                    w: 38.0,
                    h: 20.0,
                };
                self.zones.push(HitZone {
                    id: toggle_id,
                    rect: tr,
                });
                draw_toggle(
                    &self.dc,
                    tr,
                    enabled,
                    self.hovered == Some(toggle_id),
                    theme,
                );
                self.push_reset_btn(row, reset_field, cfg, theme);
                idx += 1.0;
            }
        } else if is_solid {
            let rs = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, rs, IconKind::Eye,
                "背景透明度",
                "调节实体纯色背景图层的透明度",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
            );
            let ss = Rect { x: rs.x + rs.w - 226.0, y: rs.y + (row_h - 24.0) * 0.5, w: 128.0, h: 24.0 };
            self.zones.push(HitZone { id: ControlId::SliderSolidOpacity, rect: ss });
            draw_slider(
                &self.dc, ss, (cfg.solid_opacity - 0.05) / 0.95,
                &format!("{:.0}%", cfg.solid_opacity * 100.0),
                self.hovered == Some(ControlId::SliderSolidOpacity),
                self.dragging_slider == Some(ControlId::SliderSolidOpacity),
                theme, &self.fmt_badge,
            );
            self.push_reset_btn(rs, ResetField::SolidOpacity, cfg, theme);
            idx += 1.0;
        }

        if idx > 0.0 {
            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        }
        let r3 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r3, IconKind::Sparkles,
            "展开与切歌模糊过渡",
            "形态切换时启用 GPU 高斯模糊淡入淡出效果",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t3 = Rect { x: r3.x + r3.w - 78.0, y: r3.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        self.zones.push(HitZone { id: ControlId::ToggleTransitionBlur, rect: t3 });
        draw_toggle(&self.dc, t3, cfg.transition_blur, self.hovered == Some(ControlId::ToggleTransitionBlur), theme);
        self.push_reset_btn(r3, ResetField::TransitionBlur, cfg, theme);
        idx += 1.0;

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r4 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r4, IconKind::Music,
            "封面流光取色",
            "仅将专辑封面的主色用于灵动岛背景流光",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t4 = Rect { x: r4.x + r4.w - 78.0, y: r4.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        self.zones.push(HitZone { id: ControlId::ToggleCoverAccent, rect: t4 });
        draw_toggle(&self.dc, t4, cfg.accent_from_cover, self.hovered == Some(ControlId::ToggleCoverAccent), theme);
        self.push_reset_btn(r4, ResetField::CoverAccent, cfg, theme);
        idx += 1.0;

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r5 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r5, IconKind::Settings,
            "主题外观",
            "灵动岛与设置窗口同步浅色、深色或跟随系统",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
        );
        let dd_theme = Rect { x: r5.x + r5.w - 172.0, y: r5.y + (row_h - 26.0) * 0.5, w: 132.0, h: 26.0 };
        self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::ThemeMode), rect: dd_theme });
        draw_dropdown(
            &self.dc, &mut self.svg, dd_theme,
            DropdownKind::ThemeMode.options()[DropdownKind::ThemeMode.selected_index(cfg)],
            matches!(self.open_dropdown, Some((DropdownKind::ThemeMode, _))),
            self.hovered == Some(ControlId::Dropdown(DropdownKind::ThemeMode)),
            theme, &self.fmt_nav,
        );
        self.push_reset_btn(r5, ResetField::ThemeMode, cfg, theme);
        idx += 1.0;

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r6 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r6, IconKind::Sliders,
            "灵动岛自动缩放",
            "开启时自动适配当前屏幕 DPI；关闭后可手动指定 Windows DPI 缩放比例",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t6 = Rect { x: r6.x + r6.w - 78.0, y: r6.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        self.zones.push(HitZone { id: ControlId::ToggleAutoScale, rect: t6 });
        draw_toggle(&self.dc, t6, cfg.auto_scale, self.hovered == Some(ControlId::ToggleAutoScale), theme);
        self.push_reset_btn(r6, ResetField::AutoScale, cfg, theme);
        idx += 1.0;

        if !cfg.auto_scale {
            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
            let r7 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, r7, IconKind::Layers,
                "灵动岛手动缩放",
                "手动指定 Windows DPI 缩放百分比",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
            );
            let dd_scale = Rect { x: r7.x + r7.w - 172.0, y: r7.y + (row_h - 26.0) * 0.5, w: 132.0, h: 26.0 };
            self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::ManualScale), rect: dd_scale });
            draw_dropdown(
                &self.dc, &mut self.svg, dd_scale,
                DropdownKind::ManualScale.options()[DropdownKind::ManualScale.selected_index(cfg)],
                matches!(self.open_dropdown, Some((DropdownKind::ManualScale, _))),
                self.hovered == Some(ControlId::Dropdown(DropdownKind::ManualScale)),
                theme, &self.fmt_nav,
            );
            self.push_reset_btn(r7, ResetField::ManualScale, cfg, theme);
        }
    }

    /// 绘制「媒体与待机」页：歌词系统、SMTC 会话选择与待机内容配置。
    /// 内容超出可视区时启用裁剪与滚动，命中区按裁剪后的矩形登记。
    fn render_media_tab(
        &mut self,
        cx: f32,
        cw: f32,
        cfg: &AppConfig,
        media: &MediaSnapshot,
        theme: &Theme,
    ) {
        draw_text_s(
            &self.dc, "媒体与待机", &self.fmt_page_title,
            Rect { x: cx, y: 16.0, w: cw, h: 24.0 }, theme.text_primary,
        );
        draw_text_s(
            &self.dc, "原生 WinRT SMTC 媒体监听、待机胶囊与实时同步歌词配置", &self.fmt_row_sub,
            Rect { x: cx, y: 42.0, w: cw, h: 16.0 }, theme.text_muted,
        );

        let row_h = 44.0;
        let media_rows = 4.0
            + (if cfg.smtc_auto_select { 0.0 } else { 1.0 })
            + (if cfg.show_when_idle { 1.0 } else { 0.0 });
        let lyric_rows = if !cfg.lyrics_enabled {
            1.0
        } else if cfg.lyrics_source_mode == LyricSourceMode::Manual {
            5.0
        } else {
            4.0
        };

        let view_top = 62.0;
        let view_bottom = SETTINGS_H_DIP - 8.0;
        let view_h = view_bottom - view_top;
        let content_total_h = 4.0 + row_h * lyric_rows + 12.0 + row_h * media_rows + 12.0;
        self.max_scroll_y = (content_total_h - view_h).max(0.0);
        self.scroll_y = self.scroll_y.clamp(0.0, self.max_scroll_y);

        let clip_rect = D2D_RECT_F {
            left: cx - 6.0,
            top: view_top,
            right: SETTINGS_W_DIP,
            bottom: SETTINGS_H_DIP,
        };
        unsafe {
            self.dc
                .PushAxisAlignedClip(&clip_rect, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
        }

        let push_zone_clipped = |zones: &mut Vec<HitZone>, id: ControlId, rect: Rect| {
            let top = rect.y.max(view_top);
            let bottom = (rect.y + rect.h).min(SETTINGS_H_DIP);
            if bottom > top + 1.0 {
                zones.push(HitZone {
                    id,
                    rect: Rect {
                        x: rect.x,
                        y: top,
                        w: rect.w,
                        h: bottom - top,
                    },
                });
            }
        };

        // Sync live SMTC session dropdown options from snapshot
        self.smtc_session_choices.clear();
        for s in &media.available_sessions {
            let suffix = if s.is_playing { "播放中" } else { "已暂停" };
            self.smtc_session_choices
                .push((s.source_id.clone(), format!("{} · {}", s.display_name, suffix)));
        }

        // Card 1: Dedicated Lyrics System Container Card (top priority on Media & Idle page)
        let lyric_card = Rect {
            x: cx,
            y: 66.0 - self.scroll_y,
            w: cw,
            h: row_h * lyric_rows,
        };
        draw_card(&self.dc, lyric_card, theme);
        let mut lidx = 0.0;

        // 1) Lyrics master switch
        let lr0 = Rect { x: lyric_card.x, y: lyric_card.y + row_h * lidx, w: lyric_card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, lr0, IconKind::Music,
            "实时同步歌词",
            "媒体常态单行同步显示实时歌词，展开态不显示歌词",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let lt0 = Rect { x: lr0.x + lr0.w - 78.0, y: lr0.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        push_zone_clipped(&mut self.zones, ControlId::ToggleLyricsEnabled, lt0);
        draw_toggle(
            &self.dc, lt0, cfg.lyrics_enabled,
            self.hovered == Some(ControlId::ToggleLyricsEnabled), theme,
        );
        self.push_reset_btn_clipped(lr0, ResetField::LyricsEnabled, cfg, theme, view_top);
        lidx += 1.0;

        if cfg.lyrics_enabled {
            // 2) Lyrics delay offset: [ - ]  0.0s  [ + ]  [ Reset ]
            self.draw_divider(lyric_card.x + 12.0, lyric_card.y + row_h * lidx, lyric_card.w - 24.0, theme);
            let lr1 = Rect { x: lyric_card.x, y: lyric_card.y + row_h * lidx, w: lyric_card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, lr1, IconKind::Clock,
                "歌词延迟调整",
                "正值提前显示，负值延后显示（每次步进 0.1s）",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 152.0,
            );
            let btn_plus = Rect {
                x: lr1.x + lr1.w - 64.0,
                y: lr1.y + (row_h - 24.0) * 0.5,
                w: 24.0,
                h: 24.0,
            };
            let val_rect = Rect {
                x: btn_plus.x - 52.0,
                y: lr1.y + (row_h - 24.0) * 0.5,
                w: 50.0,
                h: 24.0,
            };
            let btn_minus = Rect {
                x: val_rect.x - 26.0,
                y: lr1.y + (row_h - 24.0) * 0.5,
                w: 24.0,
                h: 24.0,
            };
            push_zone_clipped(&mut self.zones, ControlId::BtnLyricOffsetMinus, btn_minus);
            push_zone_clipped(&mut self.zones, ControlId::BtnLyricOffsetPlus, btn_plus);
            draw_stepper_button(
                &self.dc, btn_minus, "-",
                self.hovered == Some(ControlId::BtnLyricOffsetMinus), theme, &self.fmt_btn,
            );
            let offset_label = format_lyric_offset(cfg.lyrics_offset_secs);
            draw_text_s(&self.dc, &offset_label, &self.fmt_badge, val_rect, theme.text_primary);
            draw_stepper_button(
                &self.dc, btn_plus, "+",
                self.hovered == Some(ControlId::BtnLyricOffsetPlus), theme, &self.fmt_btn,
            );
            self.push_reset_btn_clipped(lr1, ResetField::LyricsOffset, cfg, theme, view_top);
            lidx += 1.0;

            // 3) Lyric source mode (Auto / Manual)
            self.draw_divider(lyric_card.x + 12.0, lyric_card.y + row_h * lidx, lyric_card.w - 24.0, theme);
            let lr2 = Rect { x: lyric_card.x, y: lyric_card.y + row_h * lidx, w: lyric_card.w, h: row_h };
            let src_sub = if cfg.lyrics_source_mode == LyricSourceMode::Auto {
                "自动并发检索三源并择优打分，默认优先 QQ 音乐"
            } else {
                "手动指定下方单一歌词源进行检索与同步"
            };
            draw_setting_row_header(
                &self.dc, &mut self.svg, lr2, IconKind::Layers,
                "歌词源选择",
                src_sub,
                theme, &self.fmt_row_title, &self.fmt_row_sub, 174.0,
            );
            let dd_mode = Rect { x: lr2.x + lr2.w - 164.0, y: lr2.y + (row_h - 26.0) * 0.5, w: 124.0, h: 26.0 };
            push_zone_clipped(&mut self.zones, ControlId::Dropdown(DropdownKind::LyricSourceMode), dd_mode);
            draw_dropdown(
                &self.dc, &mut self.svg, dd_mode,
                DropdownKind::LyricSourceMode.options()[DropdownKind::LyricSourceMode.selected_index(cfg)],
                matches!(self.open_dropdown, Some((DropdownKind::LyricSourceMode, _))),
                self.hovered == Some(ControlId::Dropdown(DropdownKind::LyricSourceMode)),
                theme, &self.fmt_nav,
            );
            self.push_reset_btn_clipped(lr2, ResetField::LyricSourceMode, cfg, theme, view_top);
            lidx += 1.0;

            // Conditional sub-row: Manual lyric source list (only shown in Manual mode)
            if cfg.lyrics_source_mode == LyricSourceMode::Manual {
                self.draw_divider(lyric_card.x + 12.0, lyric_card.y + row_h * lidx, lyric_card.w - 24.0, theme);
                let lr2b = Rect { x: lyric_card.x, y: lyric_card.y + row_h * lidx, w: lyric_card.w, h: row_h };
                draw_setting_row_header(
                    &self.dc, &mut self.svg, lr2b, IconKind::Sliders,
                    "手动歌词源",
                    "选择 QQ 音乐、网易云音乐、LRCLIB、酷狗音乐或酷我音乐",
                    theme, &self.fmt_row_title, &self.fmt_row_sub, 174.0,
                );
                let dd_src = Rect { x: lr2b.x + lr2b.w - 164.0, y: lr2b.y + (row_h - 26.0) * 0.5, w: 124.0, h: 26.0 };
                push_zone_clipped(&mut self.zones, ControlId::Dropdown(DropdownKind::LyricManualSource), dd_src);
                draw_dropdown(
                    &self.dc, &mut self.svg, dd_src,
                    DropdownKind::LyricManualSource.options()[DropdownKind::LyricManualSource.selected_index(cfg)],
                    matches!(self.open_dropdown, Some((DropdownKind::LyricManualSource, _))),
                    self.hovered == Some(ControlId::Dropdown(DropdownKind::LyricManualSource)),
                    theme, &self.fmt_nav,
                );
                self.push_reset_btn_clipped(lr2b, ResetField::LyricManualSource, cfg, theme, view_top);
                lidx += 1.0;
            }

            // 4) Lyric transition effect (locked to Slide-only in Performance Mode)
            self.draw_divider(lyric_card.x + 12.0, lyric_card.y + row_h * lidx, lyric_card.w - 24.0, theme);
            let lr3 = Rect { x: lyric_card.x, y: lyric_card.y + row_h * lidx, w: lyric_card.w, h: row_h };
            let trans_sub = if cfg.performance_mode {
                "性能模式已自动锁定为向上位移滑入滑出，关闭性能模式后可选"
            } else {
                "媒体常态逐句切换时的位移与柔和模糊过渡动画"
            };
            draw_setting_row_header(
                &self.dc, &mut self.svg, lr3, IconKind::Sparkles,
                "歌词过渡效果",
                trans_sub,
                theme, &self.fmt_row_title, &self.fmt_row_sub, 226.0,
            );
            let dd_trans = Rect { x: lr3.x + lr3.w - 216.0, y: lr3.y + (row_h - 26.0) * 0.5, w: 176.0, h: 26.0 };
            let trans_label = DropdownKind::LyricTransition.options()
                [DropdownKind::LyricTransition.selected_index(cfg)];
            if cfg.performance_mode {
                draw_dropdown_disabled(&self.dc, &mut self.svg, dd_trans, trans_label, theme, &self.fmt_nav);
                let rb = Rect {
                    x: lr3.x + lr3.w - 30.0,
                    y: lr3.y + (lr3.h - 22.0) * 0.5,
                    w: 22.0,
                    h: 22.0,
                };
                draw_reset_icon_btn(&self.dc, &mut self.svg, rb, false, false, theme);
            } else {
                push_zone_clipped(&mut self.zones, ControlId::Dropdown(DropdownKind::LyricTransition), dd_trans);
                draw_dropdown(
                    &self.dc, &mut self.svg, dd_trans,
                    trans_label,
                    matches!(self.open_dropdown, Some((DropdownKind::LyricTransition, _))),
                    self.hovered == Some(ControlId::Dropdown(DropdownKind::LyricTransition)),
                    theme, &self.fmt_nav,
                );
                self.push_reset_btn_clipped(lr3, ResetField::LyricTransition, cfg, theme, view_top);
            }
        }

        // Card 2: Media & Idle Preferences
        let card = Rect {
            x: cx,
            y: lyric_card.y + lyric_card.h + 12.0,
            w: cw,
            h: row_h * media_rows,
        };
        draw_card(&self.dc, card, theme);
        let mut idx = 0.0;

        let ra = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, ra, IconKind::Cpu,
            "自动选择媒体会话",
            "自动优先跟踪正在播放的音乐与媒体会话",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let ta = Rect { x: ra.x + ra.w - 78.0, y: ra.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        push_zone_clipped(&mut self.zones, ControlId::ToggleSmtcAutoSelect, ta);
        draw_toggle(&self.dc, ta, cfg.smtc_auto_select, self.hovered == Some(ControlId::ToggleSmtcAutoSelect), theme);
        self.push_reset_btn_clipped(ra, ResetField::SmtcAutoSelect, cfg, theme, view_top);
        idx += 1.0;

        if !cfg.smtc_auto_select {
            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
            let rm = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            draw_setting_row_header(
                &self.dc, &mut self.svg, rm, IconKind::Music,
                "手动选择媒体会话",
                "锁定指定播放器的 SMTC 媒体控制会话",
                theme, &self.fmt_row_title, &self.fmt_row_sub, 206.0,
            );
            let dd_smtc = Rect { x: rm.x + rm.w - 196.0, y: rm.y + (row_h - 26.0) * 0.5, w: 156.0, h: 26.0 };
            let current_label = self
                .smtc_session_choices
                .iter()
                .find(|(id, _)| id.eq_ignore_ascii_case(&cfg.smtc_manual_source_id))
                .map(|(_, label)| label.as_str())
                .unwrap_or(if cfg.smtc_manual_source_id.is_empty() {
                    if self.smtc_session_choices.is_empty() { "暂无活跃会话" } else { "请选择会话" }
                } else {
                    "目标会话未运行"
                });
            push_zone_clipped(&mut self.zones, ControlId::Dropdown(DropdownKind::SmtcSession), dd_smtc);
            draw_dropdown(
                &self.dc, &mut self.svg, dd_smtc,
                current_label,
                matches!(self.open_dropdown, Some((DropdownKind::SmtcSession, _))),
                self.hovered == Some(ControlId::Dropdown(DropdownKind::SmtcSession)),
                theme, &self.fmt_nav,
            );
            self.push_reset_btn_clipped(rm, ResetField::SmtcManualSession, cfg, theme, view_top);
            idx += 1.0;
        }

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r1 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r1, IconKind::Music,
            "胶囊态显示歌曲标题",
            "关闭后呈现紧凑的纯封面与频谱胶囊",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t1 = Rect { x: r1.x + r1.w - 78.0, y: r1.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        push_zone_clipped(&mut self.zones, ControlId::ToggleCompactTitle, t1);
        draw_toggle(&self.dc, t1, cfg.show_compact_title, self.hovered == Some(ControlId::ToggleCompactTitle), theme);
        self.push_reset_btn_clipped(r1, ResetField::CompactTitle, cfg, theme, view_top);
        idx += 1.0;

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r2 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r2, IconKind::Sparkles,
            "WASAPI 实时音频频谱",
            "系统音频回环零分配 FFT 实时采样频段律动",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t2 = Rect { x: r2.x + r2.w - 78.0, y: r2.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        push_zone_clipped(&mut self.zones, ControlId::ToggleVisualizer, t2);
        draw_toggle(&self.dc, t2, cfg.show_visualizer, self.hovered == Some(ControlId::ToggleVisualizer), theme);
        self.push_reset_btn_clipped(r2, ResetField::Visualizer, cfg, theme, view_top);
        idx += 1.0;

        self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);
        let r3 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r3, IconKind::Eye,
            "无媒体时保留待机胶囊",
            "关闭后在无音频播放时自动完全隐藏灵动岛",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 88.0,
        );
        let t3 = Rect { x: r3.x + r3.w - 78.0, y: r3.y + (row_h - 20.0) * 0.5, w: 38.0, h: 20.0 };
        push_zone_clipped(&mut self.zones, ControlId::ToggleShowIdle, t3);
        draw_toggle(&self.dc, t3, cfg.show_when_idle, self.hovered == Some(ControlId::ToggleShowIdle), theme);
        self.push_reset_btn_clipped(r3, ResetField::ShowIdle, cfg, theme, view_top);
        idx += 1.0;

        if cfg.show_when_idle {
            self.draw_divider(card.x + 12.0, card.y + row_h * idx, card.w - 24.0, theme);

            let r4 = Rect { x: card.x, y: card.y + row_h * idx, w: card.w, h: row_h };
            let side = cfg.island_position.is_side();
            let idle_kind = if side {
                DropdownKind::SideIdleContent
            } else {
                DropdownKind::IdleContent
            };
            let show_time_fmt = !side && cfg.idle_content == IdleContent::Time;
            let right_reserve = if show_time_fmt { 286.0 } else { 174.0 };
            draw_setting_row_header(
                &self.dc, &mut self.svg, r4, IconKind::Clock,
                "待机显示内容",
                if side { "选择侧边待机时显示小雨助手或空白" } else { "选择无媒体时显示日期时间、纯空白胶囊或小雨助手" },
                theme, &self.fmt_row_title, &self.fmt_row_sub, right_reserve,
            );
            let title_y = r4.y + (r4.h - 34.0).max(8.0) * 0.5;
            draw_feature_tag(
                &self.dc,
                Rect {
                    x: r4.x + 38.0 + 82.0,
                    y: title_y + 0.5,
                    w: 54.0,
                    h: 17.0,
                },
                "小雨助手",
                theme,
                &self.fmt_tag,
            );
            let dd_idle = Rect { x: r4.x + r4.w - 164.0, y: r4.y + (row_h - 26.0) * 0.5, w: 124.0, h: 26.0 };
            if show_time_fmt {
                let dd_time = Rect { x: dd_idle.x - 112.0, y: r4.y + (row_h - 26.0) * 0.5, w: 104.0, h: 26.0 };
                push_zone_clipped(&mut self.zones, ControlId::Dropdown(DropdownKind::TimeFormat), dd_time);
                draw_dropdown(
                    &self.dc, &mut self.svg, dd_time,
                    DropdownKind::TimeFormat.options()[DropdownKind::TimeFormat.selected_index(cfg)],
                    matches!(self.open_dropdown, Some((DropdownKind::TimeFormat, _))),
                    self.hovered == Some(ControlId::Dropdown(DropdownKind::TimeFormat)),
                    theme, &self.fmt_nav,
                );
            }
            push_zone_clipped(&mut self.zones, ControlId::Dropdown(idle_kind), dd_idle);
            draw_dropdown(
                &self.dc, &mut self.svg, dd_idle,
                idle_kind.options()[idle_kind.selected_index(cfg)],
                matches!(self.open_dropdown, Some((kind, _)) if kind == idle_kind),
                self.hovered == Some(ControlId::Dropdown(idle_kind)),
                theme, &self.fmt_nav,
            );
            self.push_reset_btn_clipped(r4, ResetField::IdleContent, cfg, theme, view_top);
        }

        unsafe {
            self.dc.PopAxisAlignedClip();
        }

        // Subtle scrollbar thumb when scrollable
        if self.max_scroll_y > 0.5 {
            let track_h = view_h - 8.0;
            let thumb_h = (track_h * (view_h / content_total_h)).clamp(28.0, track_h);
            let frac = (self.scroll_y / self.max_scroll_y).clamp(0.0, 1.0);
            let thumb_y = view_top + 4.0 + (track_h - thumb_h) * frac;
            fill_rr(
                &self.dc,
                Rect {
                    x: SETTINGS_W_DIP - 7.0,
                    y: thumb_y,
                    w: 3.5,
                    h: thumb_h,
                },
                1.75,
                theme.card_border,
            );
        }
    }

    /// 绘制「布局与交互」页：展开/收缩方式与延迟、位置偏移、宽度与弹簧动效。
    fn render_layout_tab(&mut self, cx: f32, cw: f32, cfg: &AppConfig, theme: &Theme) {
        draw_text_s(
            &self.dc, "布局与交互", &self.fmt_page_title,
            Rect { x: cx, y: 16.0, w: cw, h: 24.0 }, theme.text_primary,
        );
        draw_text_s(
            &self.dc, "自由组合展开/收缩方式与延迟，精细调节尺寸与弹簧动效", &self.fmt_row_sub,
            Rect { x: cx, y: 42.0, w: cw, h: 16.0 }, theme.text_muted,
        );

        let row_h = 48.0;
        let card1 = Rect { x: cx, y: 66.0, w: cw, h: row_h * 4.0 };
        draw_card(&self.dc, card1, theme);

        let r1 = Rect { x: card1.x, y: card1.y, w: card1.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r1, IconKind::Sparkles,
            "展开方式",
            "选择鼠标悬停自动展开，或点击灵动岛胶囊展开",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
        );
        let dd_exp = Rect { x: r1.x + r1.w - 172.0, y: r1.y + 10.0, w: 132.0, h: 28.0 };
        self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::ExpandTrigger), rect: dd_exp });
        draw_dropdown(
            &self.dc, &mut self.svg, dd_exp,
            DropdownKind::ExpandTrigger.options()[DropdownKind::ExpandTrigger.selected_index(cfg)],
            matches!(self.open_dropdown, Some((DropdownKind::ExpandTrigger, _))),
            self.hovered == Some(ControlId::Dropdown(DropdownKind::ExpandTrigger)),
            theme, &self.fmt_nav,
        );
        self.push_reset_btn(r1, ResetField::ExpandTrigger, cfg, theme);

        self.draw_divider(card1.x + 12.0, card1.y + row_h, card1.w - 24.0, theme);

        let r2 = Rect { x: card1.x, y: card1.y + row_h, w: card1.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r2, IconKind::Sliders,
            "收缩方式",
            "选择鼠标离开灵动岛自动收缩，或点击岛外任意区域收缩",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
        );
        let dd_col = Rect { x: r2.x + r2.w - 172.0, y: r2.y + 10.0, w: 132.0, h: 28.0 };
        self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::CollapseTrigger), rect: dd_col });
        draw_dropdown(
            &self.dc, &mut self.svg, dd_col,
            DropdownKind::CollapseTrigger.options()[DropdownKind::CollapseTrigger.selected_index(cfg)],
            matches!(self.open_dropdown, Some((DropdownKind::CollapseTrigger, _))),
            self.hovered == Some(ControlId::Dropdown(DropdownKind::CollapseTrigger)),
            theme, &self.fmt_nav,
        );
        self.push_reset_btn(r2, ResetField::CollapseTrigger, cfg, theme);

        self.draw_divider(card1.x + 12.0, card1.y + row_h * 2.0, card1.w - 24.0, theme);

        let r3 = Rect { x: card1.x, y: card1.y + row_h * 2.0, w: card1.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r3, IconKind::Clock,
            "悬停展开延迟",
            "鼠标移入胶囊后等待多久触发展开",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
        );
        let sd1 = Rect { x: r3.x + r3.w - 226.0, y: r3.y + 12.0, w: 128.0, h: 24.0 };
        self.zones.push(HitZone { id: ControlId::SliderExpandDelay, rect: sd1 });
        draw_slider(
            &self.dc, sd1, (cfg.expand_delay_ms as f32) / 800.0,
            &format!("{} ms", cfg.expand_delay_ms),
            self.hovered == Some(ControlId::SliderExpandDelay),
            self.dragging_slider == Some(ControlId::SliderExpandDelay),
            theme, &self.fmt_badge,
        );
        self.push_reset_btn(r3, ResetField::ExpandDelay, cfg, theme);

        self.draw_divider(card1.x + 12.0, card1.y + row_h * 3.0, card1.w - 24.0, theme);

        let r4 = Rect { x: card1.x, y: card1.y + row_h * 3.0, w: card1.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, r4, IconKind::Clock,
            "离开收缩延迟",
            "鼠标离开灵动岛后等待多久自动收缩",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
        );
        let sd2 = Rect { x: r4.x + r4.w - 226.0, y: r4.y + 12.0, w: 128.0, h: 24.0 };
        self.zones.push(HitZone { id: ControlId::SliderCollapseDelay, rect: sd2 });
        draw_slider(
            &self.dc, sd2, (cfg.collapse_delay_ms as f32) / 1500.0,
            &format!("{} ms", cfg.collapse_delay_ms),
            self.hovered == Some(ControlId::SliderCollapseDelay),
            self.dragging_slider == Some(ControlId::SliderCollapseDelay),
            theme, &self.fmt_badge,
        );
        self.push_reset_btn(r4, ResetField::CollapseDelay, cfg, theme);

        let side = cfg.island_position.is_side();
        let width_row = if side { 1.0 } else { 2.0 };
        let card2 = Rect {
            x: cx,
            y: card1.y + card1.h + 10.0,
            w: cw,
            h: row_h * (width_row + 3.0),
        };
        draw_card(&self.dc, card2, theme);

        let g0 = Rect { x: card2.x, y: card2.y, w: card2.w, h: row_h };
        draw_setting_row_header(
            &self.dc, &mut self.svg, g0, IconKind::Layers,
            "灵动岛位置",
            "选择顶部、底部或贴附在屏幕两侧",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 182.0,
        );
        let dd_pos = Rect { x: g0.x + g0.w - 172.0, y: g0.y + 10.0, w: 132.0, h: 28.0 };
        self.zones.push(HitZone { id: ControlId::Dropdown(DropdownKind::IslandPosition), rect: dd_pos });
        draw_dropdown(
            &self.dc, &mut self.svg, dd_pos,
            DropdownKind::IslandPosition.options()[DropdownKind::IslandPosition.selected_index(cfg)],
            matches!(self.open_dropdown, Some((DropdownKind::IslandPosition, _))),
            self.hovered == Some(ControlId::Dropdown(DropdownKind::IslandPosition)),
            theme, &self.fmt_nav,
        );
        self.push_reset_btn(g0, ResetField::IslandPosition, cfg, theme);

        if !side {
            self.draw_divider(card2.x + 12.0, card2.y + row_h, card2.w - 24.0, theme);

            let is_bottom = cfg.island_position == IslandPosition::Bottom;
            let offset_val = if is_bottom {
                cfg.bottom_offset
            } else {
                cfg.top_offset
            };
            let g1 = Rect {
                x: card2.x,
                y: card2.y + row_h,
                w: card2.w,
                h: row_h,
            };
            draw_setting_row_header(
                &self.dc,
                &mut self.svg,
                g1,
                IconKind::Sliders,
                if is_bottom {
                    "屏幕底部距离"
                } else {
                    "屏幕顶部距离"
                },
                if is_bottom {
                    "控制灵动岛与任务栏上边缘的悬浮间距"
                } else {
                    "控制灵动岛与屏幕最上边缘的悬浮间距"
                },
                theme,
                &self.fmt_row_title,
                &self.fmt_row_sub,
                232.0,
            );
            let s2 = Rect {
                x: g1.x + g1.w - 226.0,
                y: g1.y + 12.0,
                w: 128.0,
                h: 24.0,
            };
            self.zones.push(HitZone {
                id: ControlId::SliderTopOffset,
                rect: s2,
            });
            draw_slider(
                &self.dc,
                s2,
                offset_val / 48.0,
                &format!("{:.0} px", offset_val),
                self.hovered == Some(ControlId::SliderTopOffset),
                self.dragging_slider == Some(ControlId::SliderTopOffset),
                theme,
                &self.fmt_badge,
            );
            self.push_reset_btn(
                g1,
                if is_bottom {
                    ResetField::BottomOffset
                } else {
                    ResetField::TopOffset
                },
                cfg,
                theme,
            );
        }

        self.draw_divider(
            card2.x + 12.0,
            card2.y + row_h * width_row,
            card2.w - 24.0,
            theme,
        );

        let g3 = Rect {
            x: card2.x,
            y: card2.y + row_h * width_row,
            w: card2.w,
            h: row_h,
        };
        draw_setting_row_header(
            &self.dc, &mut self.svg, g3, IconKind::Layers,
            "展开面板宽度",
            if side { "用于顶部和底部，侧边宽度随歌词伸缩" } else { "调整完整媒体控制卡片的展开宽度" },
            theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
        );
        let s4 = Rect { x: g3.x + g3.w - 226.0, y: g3.y + 12.0, w: 128.0, h: 24.0 };
        self.zones.push(HitZone { id: ControlId::SliderExpandedWidth, rect: s4 });
        draw_slider(
            &self.dc, s4, (cfg.expanded_width - 280.0) / 140.0,
            &format!("{:.0} px", cfg.expanded_width),
            self.hovered == Some(ControlId::SliderExpandedWidth),
            self.dragging_slider == Some(ControlId::SliderExpandedWidth),
            theme, &self.fmt_badge,
        );
        self.push_reset_btn(g3, ResetField::ExpandedWidth, cfg, theme);

        self.draw_divider(
            card2.x + 12.0,
            card2.y + row_h * (width_row + 1.0),
            card2.w - 24.0,
            theme,
        );

        let g4 = Rect {
            x: card2.x,
            y: card2.y + row_h * (width_row + 1.0),
            w: card2.w,
            h: row_h,
        };
        draw_setting_row_header(
            &self.dc, &mut self.svg, g4, IconKind::Sparkles,
            "弹簧动画劲度",
            "数值越高，展开和收缩的动作越快",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
        );
        let s5 = Rect { x: g4.x + g4.w - 226.0, y: g4.y + 12.0, w: 128.0, h: 24.0 };
        self.zones.push(HitZone { id: ControlId::SliderStiffness, rect: s5 });
        draw_slider(
            &self.dc, s5, (cfg.spring_stiffness - 160.0) / 300.0,
            &format!("{:.0}", cfg.spring_stiffness),
            self.hovered == Some(ControlId::SliderStiffness),
            self.dragging_slider == Some(ControlId::SliderStiffness),
            theme, &self.fmt_badge,
        );
        self.push_reset_btn(g4, ResetField::SpringStiffness, cfg, theme);

        self.draw_divider(
            card2.x + 12.0,
            card2.y + row_h * (width_row + 2.0),
            card2.w - 24.0,
            theme,
        );

        let g5 = Rect {
            x: card2.x,
            y: card2.y + row_h * (width_row + 2.0),
            w: card2.w,
            h: row_h,
        };
        draw_setting_row_header(
            &self.dc, &mut self.svg, g5, IconKind::Sparkles,
            "变形回弹幅度",
            "数值越高，展开和收缩到位后的回弹越明显",
            theme, &self.fmt_row_title, &self.fmt_row_sub, 232.0,
        );
        let s6 = Rect { x: g5.x + g5.w - 226.0, y: g5.y + 12.0, w: 128.0, h: 24.0 };
        self.zones.push(HitZone { id: ControlId::SliderBounce, rect: s6 });
        draw_slider(
            &self.dc, s6, cfg.spring_bounce as f32 / MAX_SPRING_BOUNCE as f32,
            &format!("{}%", cfg.spring_bounce),
            self.hovered == Some(ControlId::SliderBounce),
            self.dragging_slider == Some(ControlId::SliderBounce),
            theme, &self.fmt_badge,
        );
        self.push_reset_btn(g5, ResetField::SpringBounce, cfg, theme);
    }

    /// 绘制「性能与关于」页：内存/GPU/帧率统计卡、关于卡片与底部操作按钮。
    /// 参数较多，故显式放宽 clippy 的参数数量限制。
    #[allow(clippy::too_many_arguments)]
    fn render_about_tab(
        &mut self,
        cx: f32,
        cw: f32,
        gpu: &GpuContext,
        cfg: &AppConfig,
        ws_mb: f32,
        priv_mb: f32,
        current_fps: f32,
        theme: &Theme,
    ) {
        draw_text_s(
            &self.dc, "性能与关于", &self.fmt_page_title,
            Rect { x: cx, y: 16.0, w: cw, h: 24.0 }, theme.text_primary,
        );
        draw_text_s(
            &self.dc, "关闭本设置窗口后将彻底释放设置页 GPU 与内存资源", &self.fmt_row_sub,
            Rect { x: cx, y: 42.0, w: cw, h: 16.0 }, theme.text_muted,
        );

        let gap = 10.0;
        let sw = (cw - gap * 2.0) / 3.0;
        let fps_val = if current_fps > 0.5 {
            format!("{:.0} FPS", current_fps)
        } else {
            "0 FPS (休眠)".to_string()
        };
        let fps_sub = if cfg.performance_mode {
            "性能模式".to_string()
        } else {
            "原生 VSync 无上限".to_string()
        };
        let stats = [
            ("工作集内存 (含设置页)", format!("{:.1} MB", ws_mb), format!("私有提交 {:.1} MB", priv_mb)),
            ("硬件加速渲染器", if gpu.is_hardware { "D3D11 + D2D 1.3".to_string() } else { "WARP 回退".to_string() }, gpu.gpu_name.clone()),
            ("实时刷新率 / 帧控", fps_val, fps_sub),
        ];

        for (i, (label, val, sub)) in stats.iter().enumerate() {
            let sr = Rect { x: cx + (i as f32) * (sw + gap), y: 66.0, w: sw, h: 84.0 };
            draw_card(&self.dc, sr, theme);
            draw_text_s(&self.dc, label, &self.fmt_row_sub, Rect { x: sr.x + 12.0, y: sr.y + 10.0, w: sr.w - 24.0, h: 15.0 }, theme.text_muted);
            draw_text_s(&self.dc, val, &self.fmt_stat_val, Rect { x: sr.x + 12.0, y: sr.y + 30.0, w: sr.w - 24.0, h: 24.0 }, theme.text_primary);
            draw_text_s(&self.dc, sub, &self.fmt_row_sub, Rect { x: sr.x + 12.0, y: sr.y + 58.0, w: sr.w - 24.0, h: 15.0 }, theme.text_secondary);
        }

        // Two About Cards side-by-side: Wacisland & Developer Ryenryen
        let card_w = (cw - gap) / 2.0;
        let card_y = 162.0;
        let card_h = 152.0;

        // Card 1: Wacisland + Source Repository button
        let c_app = Rect { x: cx, y: card_y, w: card_w, h: card_h };
        draw_card(&self.dc, c_app, theme);
        self.svg.draw(
            &self.dc,
            IconKind::Brand,
            c_app.x + 26.0,
            c_app.y + 30.0,
            24.0,
            theme.icon_primary,
            0.96,
        );
        draw_text_s(
            &self.dc,
            "Wacisland",
            &self.fmt_stat_val,
            Rect { x: c_app.x + 48.0, y: c_app.y + 16.0, w: c_app.w - 60.0, h: 22.0 },
            theme.text_primary,
        );
        draw_text_s(
            &self.dc,
            concat!("v", env!("CARGO_PKG_VERSION"), " · Windows 原生 GPU 灵动岛"),
            &self.fmt_row_sub,
            Rect { x: c_app.x + 48.0, y: c_app.y + 38.0, w: c_app.w - 60.0, h: 16.0 },
            theme.text_muted,
        );
        draw_text_s(
            &self.dc,
            "Pure Rust + Direct3D 11 + Direct2D 1.3 开源项目",
            &self.fmt_row_sub,
            Rect { x: c_app.x + 14.0, y: c_app.y + 68.0, w: c_app.w - 28.0, h: 20.0 },
            theme.text_secondary,
        );
        let btn_repo = Rect {
            x: c_app.x + 14.0,
            y: c_app.y + c_app.h - 46.0,
            w: c_app.w - 28.0,
            h: 32.0,
        };
        self.zones.push(HitZone { id: ControlId::BtnOpenRepo, rect: btn_repo });
        draw_action_button(
            &self.dc,
            &mut self.svg,
            btn_repo,
            IconKind::Layers,
            "源码仓库 (GitHub)",
            true,
            self.hovered == Some(ControlId::BtnOpenRepo),
            theme,
            &self.fmt_btn,
        );

        // Card 2: Developer Ryenryen + Homepage & Blog buttons
        let c_dev = Rect { x: cx + card_w + gap, y: card_y, w: card_w, h: card_h };
        draw_card(&self.dc, c_dev, theme);
        self.svg.draw(
            &self.dc,
            IconKind::Sparkles,
            c_dev.x + 26.0,
            c_dev.y + 30.0,
            22.0,
            theme.icon_primary,
            0.94,
        );
        draw_text_s(
            &self.dc,
            "Ryenryen",
            &self.fmt_stat_val,
            Rect { x: c_dev.x + 48.0, y: c_dev.y + 16.0, w: c_dev.w - 60.0, h: 22.0 },
            theme.text_primary,
        );
        draw_text_s(
            &self.dc,
            "开发者 · 独立设计与开发",
            &self.fmt_row_sub,
            Rect { x: c_dev.x + 48.0, y: c_dev.y + 38.0, w: c_dev.w - 60.0, h: 16.0 },
            theme.text_muted,
        );
        draw_text_s(
            &self.dc,
            "georgewu.top · blog.georgewu.top",
            &self.fmt_row_sub,
            Rect { x: c_dev.x + 14.0, y: c_dev.y + 68.0, w: c_dev.w - 28.0, h: 20.0 },
            theme.text_secondary,
        );
        let link_gap = 8.0;
        let link_w = (c_dev.w - 28.0 - link_gap) / 2.0;
        let btn_home = Rect {
            x: c_dev.x + 14.0,
            y: c_dev.y + c_dev.h - 46.0,
            w: link_w,
            h: 32.0,
        };
        let btn_blog = Rect {
            x: c_dev.x + 14.0 + link_w + link_gap,
            y: c_dev.y + c_dev.h - 46.0,
            w: link_w,
            h: 32.0,
        };
        self.zones.push(HitZone { id: ControlId::BtnOpenHomepage, rect: btn_home });
        self.zones.push(HitZone { id: ControlId::BtnOpenBlog, rect: btn_blog });
        draw_action_button(
            &self.dc,
            &mut self.svg,
            btn_home,
            IconKind::Eye,
            "个人主页",
            false,
            self.hovered == Some(ControlId::BtnOpenHomepage),
            theme,
            &self.fmt_btn,
        );
        draw_action_button(
            &self.dc,
            &mut self.svg,
            btn_blog,
            IconKind::Info,
            "个人博客",
            false,
            self.hovered == Some(ControlId::BtnOpenBlog),
            theme,
            &self.fmt_btn,
        );

        let btn_y = card_y + card_h + 14.0;
        let btn_w = (cw - 20.0) / 3.0;
        let btn_dir = Rect { x: cx, y: btn_y, w: btn_w, h: 34.0 };
        let btn_log = Rect { x: cx + btn_w + 10.0, y: btn_y, w: btn_w, h: 34.0 };
        let btn_reset = Rect { x: cx + (btn_w + 10.0) * 2.0, y: btn_y, w: btn_w, h: 34.0 };
        self.zones.push(HitZone { id: ControlId::BtnOpenConfigDir, rect: btn_dir });
        self.zones.push(HitZone { id: ControlId::BtnOpenLogFile, rect: btn_log });
        self.zones.push(HitZone { id: ControlId::BtnResetDefaults, rect: btn_reset });
        draw_action_button(&self.dc, &mut self.svg, btn_dir, IconKind::Folder, "打开配置目录", false, self.hovered == Some(ControlId::BtnOpenConfigDir), theme, &self.fmt_btn);
        draw_action_button(&self.dc, &mut self.svg, btn_log, IconKind::Info, "打开运行日志", false, self.hovered == Some(ControlId::BtnOpenLogFile), theme, &self.fmt_btn);
        if self.reset_confirm_pending {
            draw_danger_button(
                &self.dc,
                &mut self.svg,
                btn_reset,
                IconKind::Reset,
                "确定恢复默认设置吗？",
                self.hovered == Some(ControlId::BtnResetDefaults),
                theme,
                &self.fmt_btn,
            );
        } else {
            draw_action_button(
                &self.dc,
                &mut self.svg,
                btn_reset,
                IconKind::Reset,
                "恢复默认设置",
                false,
                self.hovered == Some(ControlId::BtnResetDefaults),
                theme,
                &self.fmt_btn,
            );
        }
    }

    /// 在设置行右侧绘制「恢复默认」小按钮（无滚动裁剪版本）。
    fn push_reset_btn(&mut self, row: Rect, field: ResetField, cfg: &AppConfig, theme: &Theme) {
        self.push_reset_btn_clipped(row, field, cfg, theme, 0.0);
    }

    /// 同 `push_reset_btn`，但按滚动裁剪线裁短命中矩形，避免与可视区外的行抢点击。
    fn push_reset_btn_clipped(
        &mut self,
        row: Rect,
        field: ResetField,
        cfg: &AppConfig,
        theme: &Theme,
        clip_top: f32,
    ) {
        let rb = Rect {
            x: row.x + row.w - 30.0,
            y: row.y + (row.h - 22.0) * 0.5,
            w: 22.0,
            h: 22.0,
        };
        let id = ControlId::ResetParam(field);
        let top = rb.y.max(clip_top);
        let bottom = (rb.y + rb.h).min(SETTINGS_H_DIP);
        if bottom > top + 1.0 {
            self.zones.push(HitZone {
                id,
                rect: Rect {
                    x: rb.x,
                    y: top,
                    w: rb.w,
                    h: bottom - top,
                },
            });
        }
        draw_reset_icon_btn(
            &self.dc,
            &mut self.svg,
            rb,
            field.is_modified(cfg),
            self.hovered == Some(id),
            theme,
        );
    }

    /// 在设置行之间绘制 1 DIP 高的细分隔线。
    fn draw_divider(&self, x: f32, y: f32, w: f32, theme: &Theme) {
        fill_rr(
            &self.dc,
            Rect { x, y, w, h: 1.0 },
            0.0,
            theme.divider,
        );
    }
}

// ===== Drop：关闭设置窗口时立即释放 GPU 与窗口资源 =====

/// 设置窗口销毁时清空图标缓存、解除 D2D 目标并销毁窗口；
/// 这样关闭设置后相关显存与窗口对象马上归还，空闲态零常驻。
impl Drop for SettingsWindow {
    fn drop(&mut self) {
        self.svg.clear();
        unsafe {
            self.dc.SetTarget(None);
            let _ = self.dc.Flush(None, None);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

// ===== 滑杆应用：把 0..1 的拖动比例换算为各配置项的物理值 =====

/// 按滑杆的拖动比例 `ratio`（0..1）写回对应配置项，返回是否真的发生了变化。
/// 每个分支都做量化（取整或按步进对齐）并带阈值比较，避免浮点抖动触发无谓重绘。
fn apply_slider_ratio(id: ControlId, ratio: f32, cfg: &mut AppConfig) -> bool {
    let r = clamp01(ratio);
    match id {
        ControlId::SliderBlur => {
            let v = (ACRYLIC_BLUR_MIN + r * (ACRYLIC_BLUR_MAX - ACRYLIC_BLUR_MIN)).round();
            if cfg.blur_strength != v {
                cfg.blur_strength = v;
                return true;
            }
        }
        ControlId::SliderOpacity => {
            let opacity =
                ACRYLIC_TINT_OPACITY_MIN + r * (ACRYLIC_TINT_OPACITY_MAX - ACRYLIC_TINT_OPACITY_MIN);
            let v = (opacity * 100.0).round() / 100.0;
            if cfg.glass_opacity != v {
                cfg.glass_opacity = v;
                return true;
            }
        }
        ControlId::SliderSolidOpacity => {
            let v = ((0.05 + r * 0.95) * 100.0).round() / 100.0;
            if (cfg.solid_opacity - v).abs() > 0.005 {
                cfg.solid_opacity = v;
                return true;
            }
        }
        ControlId::SliderLiquidGlassBgOpacity => {
            let raw = LIQUID_GLASS_BG_OPACITY_MIN
                + r * (LIQUID_GLASS_BG_OPACITY_MAX - LIQUID_GLASS_BG_OPACITY_MIN);
            let v = (raw * 100.0).round() / 100.0;
            if (cfg.liquid_glass_bg_opacity - v).abs() > 0.005 {
                cfg.liquid_glass_bg_opacity = v;
                return true;
            }
        }
        ControlId::SliderLiquidGlassSpecular => {
            let raw = LIQUID_GLASS_SPECULAR_MIN
                + r * (LIQUID_GLASS_SPECULAR_MAX - LIQUID_GLASS_SPECULAR_MIN);
            let v = (raw * 100.0).round() / 100.0;
            if (cfg.liquid_glass_specular_strength - v).abs() > 0.005 {
                cfg.liquid_glass_specular_strength = v;
                return true;
            }
        }
        ControlId::SliderLiquidGlassRefraction => {
            let raw = LIQUID_GLASS_REFRACTION_MIN
                + r * (LIQUID_GLASS_REFRACTION_MAX - LIQUID_GLASS_REFRACTION_MIN);
            let v = (raw * 100.0).round() / 100.0;
            if (cfg.liquid_glass_refraction_strength - v).abs() > 0.005 {
                cfg.liquid_glass_refraction_strength = v;
                return true;
            }
        }
        ControlId::SliderExpandDelay => {
            let v = ((r * 800.0) / 10.0).round() as u32 * 10;
            if cfg.expand_delay_ms != v {
                cfg.expand_delay_ms = v;
                return true;
            }
        }
        ControlId::SliderCollapseDelay => {
            let v = ((r * 1500.0) / 25.0).round() as u32 * 25;
            if cfg.collapse_delay_ms != v {
                cfg.collapse_delay_ms = v;
                return true;
            }
        }
        ControlId::SliderTopOffset => {
            let v = (r * 48.0).round();
            if cfg.island_position == IslandPosition::Bottom {
                if (cfg.bottom_offset - v).abs() > 0.1 {
                    cfg.bottom_offset = v;
                    return true;
                }
            } else if (cfg.top_offset - v).abs() > 0.1 {
                cfg.top_offset = v;
                return true;
            }
        }
        ControlId::SliderExpandedWidth => {
            let v = (280.0 + r * 140.0).round();
            if (cfg.expanded_width - v).abs() > 0.1 {
                cfg.expanded_width = v;
                return true;
            }
        }
        ControlId::SliderStiffness => {
            let v = (160.0 + r * 300.0).round();
            if (cfg.spring_stiffness - v).abs() > 0.1 {
                cfg.spring_stiffness = v;
                return true;
            }
        }
        ControlId::SliderBounce => {
            let v = (r * MAX_SPRING_BOUNCE as f32).round() as u32;
            if cfg.spring_bounce != v {
                cfg.spring_bounce = v;
                return true;
            }
        }
        _ => {}
    }
    false
}

/// 用系统默认浏览器打开一个 URL（如仓库、主页等链接按钮）。
fn open_url(url: &str) {
    let wide = windows::core::HSTRING::from(url);
    unsafe {
        ShellExecuteW(None, w!("open"), &wide, None, None, SW_SHOW);
    }
}

/// 为设置窗口套用云母/亚克力玻璃窗框：扩展 DWM 边框、设置深浅色与圆角，
/// 并按系统版本选择 Win11 22H2+ 的系统背景材质或 Win10 的 SWCA 模糊回退。
fn apply_window_glass_frame(hwnd: HWND, dark: bool, has_host_backdrop: bool) {
    let os = windows_version();
    unsafe {
        let margins = MARGINS {
            cxLeftWidth: -1,
            cxRightWidth: -1,
            cyTopHeight: -1,
            cyBottomHeight: -1,
        };
        let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);

        // Dark mode attribute (Win10 2004+ / Win11 uses 20; Win10 1809–1909 used 19)
        let use_dark = BOOL(if dark { 1 } else { 0 });
        if DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE,
            &use_dark as *const _ as *const _,
            std::mem::size_of::<BOOL>() as u32,
        )
        .is_err()
        {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWINDOWATTRIBUTE(19),
                &use_dark as *const _ as *const _,
                std::mem::size_of::<BOOL>() as u32,
            );
        }

        if os.is_win11() {
            let corner = DWMWCP_ROUND.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner as *const _ as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        }

        if os.is_win11_22h2_or_newer() {
            // Windows 11 22H2+ Desktop Acrylic system backdrop
            let backdrop = DWMSBT_TRANSIENTWINDOW.0;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE,
                &backdrop as *const _ as *const _,
                std::mem::size_of::<i32>() as u32,
            );
        } else if !has_host_backdrop {
            // Windows 10 (or Win11 21H2) fallback: native SWCA Acrylic blur
            let tint = if dark { 0x6616_1210 } else { 0x66F4_F2F0 };
            set_win10_swca_acrylic(hwnd, true, tint);
        }
    }
}

/// 把歌词偏移秒数格式化为带符号的一位小数文本（如 `+0.3s` / `-1.2s`）。
fn format_lyric_offset(secs: f32) -> String {
    if secs.abs() < 0.05 {
        "0.0s".to_string()
    } else if secs > 0.0 {
        format!("+{:.1}s", secs)
    } else {
        format!("{:.1}s", secs)
    }
}

// ===== 单元测试：覆盖下拉映射、恢复默认与滑杆量化的读写一致性 =====

#[cfg(test)]
mod tests {
    use super::*;

    /// 亚克力模糊/着墨的默认值与滑杆最小值一致，且「近最小值」仍能正确恢复默认。
    #[test]
    fn acrylic_defaults_and_resets_match_the_slider_minimums() {
        let defaults = AppConfig::default();
        assert_eq!(defaults.blur_strength, 4.0);
        assert_eq!(defaults.glass_opacity, 0.35);

        let missing: AppConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(missing.blur_strength, defaults.blur_strength);
        assert_eq!(missing.glass_opacity, defaults.glass_opacity);

        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"blur_strength":22.0,"glass_opacity":0.72}"#).unwrap();
        cfg.sanitize();
        assert_eq!(cfg.blur_strength, 22.0);
        assert_eq!(cfg.glass_opacity, 0.72);
        assert!(apply_slider_ratio(ControlId::SliderBlur, 0.0, &mut cfg));
        assert!(apply_slider_ratio(ControlId::SliderOpacity, 0.0, &mut cfg));
        assert_eq!(cfg.blur_strength, defaults.blur_strength);
        assert_eq!(cfg.glass_opacity, defaults.glass_opacity);

        // Saved values close to the minimum still reset to its exact value.
        cfg.blur_strength = 4.05;
        cfg.glass_opacity = 0.353;
        assert!(ResetField::BlurStrength.reset(&mut cfg));
        assert!(ResetField::GlassOpacity.reset(&mut cfg));
        assert_eq!(cfg.blur_strength, defaults.blur_strength);
        assert_eq!(cfg.glass_opacity, defaults.glass_opacity);
    }

    /// 侧边位置与待机内容各自独立保存、加载，互不覆盖。
    #[test]
    fn side_position_and_idle_choice_round_trip_independently() {
        let mut cfg: AppConfig =
            serde_json::from_str(r#"{"island_position":"Bottom","idle_content":"Time"}"#).unwrap();
        let position = DropdownKind::IslandPosition;
        let idle = DropdownKind::SideIdleContent;
        assert_eq!(position.selected_index(&cfg), 1);
        assert_eq!(cfg.side_idle_content, SideIdleContent::Xiaoyu);
        for (index, side) in [(2, IslandPosition::Left), (3, IslandPosition::Right)] {
            assert!(position.apply_index(index, &mut cfg));
            assert_eq!(cfg.island_position, side);
            assert_eq!(position.selected_index(&cfg), index);
        }
        assert_eq!(idle.options(), &["小雨助手", "空白"]);
        assert!(idle.apply_index(1, &mut cfg));
        let saved: AppConfig = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert_eq!(saved.island_position, IslandPosition::Right);
        assert_eq!(saved.side_idle_content, SideIdleContent::Blank);
        assert_eq!(saved.idle_content, IdleContent::Time);
        assert!(ResetField::IdleContent.reset(&mut cfg));
        assert_eq!(cfg.side_idle_content, SideIdleContent::Xiaoyu);
        assert_eq!(cfg.idle_content, IdleContent::Time);
    }

    /// 亚克力边框透明度下拉的选项文案与保存值一致，且仅亚克力材质下可写入。
    #[test]
    fn acrylic_border_opacity_options_match_saved_values_and_reset() {
        let mut cfg = AppConfig::default();
        let kind = DropdownKind::AcrylicBorderOpacity;
        assert_eq!(kind.options()[kind.selected_index(&cfg)], "50%");

        for (idx, &label) in kind.options().iter().enumerate() {
            assert!(kind.apply_index(idx, &mut cfg));
            assert_eq!(kind.selected_index(&cfg), idx);
            assert_eq!(format!("{}%", cfg.acrylic_border_opacity_percent), label);
        }
        assert!(!kind.apply_index(kind.options().len(), &mut cfg));
        assert!(ResetField::AcrylicBorder.reset(&mut cfg));
        assert_eq!(cfg.acrylic_border_opacity_percent, 50);

        cfg.material = GlassMaterial::Solid;
        assert!(!kind.apply_index(0, &mut cfg));

        cfg.material = GlassMaterial::LiquidGlass;
        assert!(!kind.apply_index(0, &mut cfg));
    }

    /// 三张材质预览卡按「实体 / 亚克力 / 液态玻璃」排列，且宽度分配不溢出。
    #[test]
    fn appearance_material_strip_places_liquid_glass_to_the_right_of_acrylic() {
        let cw = 552.0f32;
        let gap = 10.0f32;
        let card_w = (cw - gap * 2.0) / 3.0;
        let mats = [
            GlassMaterial::Solid,
            GlassMaterial::Acrylic,
            GlassMaterial::LiquidGlass,
        ];
        assert_eq!(mats[0].label_zh(), "实体纯色");
        assert_eq!(mats[1].label_zh(), "亚克力磨砂");
        assert_eq!(mats[2].label_zh(), "液态玻璃");
        assert!((card_w * 3.0 + gap * 2.0 - cw).abs() < 1e-4);
        assert!(card_w - 20.0 > 150.0, "3-column card text lane must fit concise subtitles");
    }

    /// 液态玻璃三个滑杆的写入值与恢复默认值均正确往返。
    #[test]
    fn liquid_glass_sliders_and_resets_apply_and_restore_defaults() {
        let mut cfg = AppConfig::default();
        let def = AppConfig::default();
        assert_eq!(cfg.liquid_glass_bg_opacity, 0.15);
        assert_eq!(cfg.liquid_glass_refraction_strength, 0.80);

        assert!(apply_slider_ratio(ControlId::SliderLiquidGlassBgOpacity, 0.5, &mut cfg));
        assert_eq!(cfg.liquid_glass_bg_opacity, 0.40);
        cfg.liquid_glass_bg_enabled = false;
        assert!(ResetField::LiquidGlassBg.reset(&mut cfg));
        assert!(cfg.liquid_glass_bg_enabled);
        assert_eq!(cfg.liquid_glass_bg_opacity, def.liquid_glass_bg_opacity);

        assert!(apply_slider_ratio(ControlId::SliderLiquidGlassSpecular, 1.0, &mut cfg));
        assert_eq!(cfg.liquid_glass_specular_strength, 1.0);
        assert!(ResetField::LiquidGlassSpecular.reset(&mut cfg));
        assert_eq!(cfg.liquid_glass_specular_strength, def.liquid_glass_specular_strength);

        assert!(apply_slider_ratio(ControlId::SliderLiquidGlassRefraction, 1.0, &mut cfg));
        assert_eq!(cfg.liquid_glass_refraction_strength, 1.0);
        assert!(ResetField::LiquidGlassRefraction.reset(&mut cfg));
        assert_eq!(cfg.liquid_glass_refraction_strength, def.liquid_glass_refraction_strength);
    }
}
