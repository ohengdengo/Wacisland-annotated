//! 配置模块：定义 Wacisland 的全部用户可调参数，并负责读写同目录下的 `wacisland.json`。
//!
//! 架构位置：本模块位于底层，被 UI（设置面板）、渲染层（材质/模糊参数）、
//! 播放层（歌词来源与偏移）等多处读取，自身只依赖 `serde` 与 `logger`，
//! 不反向依赖窗口或图形代码，避免循环引用。
//!
//! 关键设计：
//! - 所有枚举都通过 `serde` 序列化为字符串，因此**枚举变体名即配置文件中的字面值**，
//!   重命名变体会破坏老用户配置（必要时用 `#[serde(alias = ...)]` 兼容，见 `GlassMaterial`）。
//! - `AppConfig` 整体标注 `#[serde(default)]`，任意字段缺失都退回默认值，
//!   保证升级后老配置文件不会解析失败。
//! - `extra` 字段借助 `#[serde(flatten)]` 收集未知键并原样写回，
//!   这样降级运行旧版本时不会丢失新版写入的配置项。
//! - 由于 JSON 是可被用户手改的外部输入，所有数值字段在加载后必须过一遍
//!   `sanitize()`，防止 NaN、越界值直接进入渲染管线。

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use crate::logger;

/// 「Q 弹」回弹上限（百分比）。超过该值的弹簧会左右晃动多圈，观感失控，故在 `sanitize` 中夹紧。
pub const MAX_SPRING_BOUNCE: u32 = 40;
/// 亚克力模糊半径下限（DIP）。低于 4 时几乎看不出磨砂质感，且 DWM 本身对小半径处理不稳定。
pub const ACRYLIC_BLUR_MIN: f32 = 4.0;
/// 亚克力模糊半径上限（DIP）。再大只会白白增加合成开销，视觉收益趋近于零。
pub const ACRYLIC_BLUR_MAX: f32 = 36.0;
/// 亚克力着色层不透明度下限。太低会导致文字对比度不足、在浅色壁纸上几乎不可读。
pub const ACRYLIC_TINT_OPACITY_MIN: f32 = 0.35;
/// 亚克力着色层不透明度上限。接近 1 时会退化成纯色，失去磨砂意义，故留出余量。
pub const ACRYLIC_TINT_OPACITY_MAX: f32 = 0.96;
/// 边框不透明度的量化步长（百分比）。UI 上以 10% 为一档，避免滑块产生上百个无意义档位。
pub const ACRYLIC_BORDER_OPACITY_STEP: u32 = 10;
/// 液态玻璃底色不透明度下限，0 表示完全透明（只留折射与高光）。
pub const LIQUID_GLASS_BG_OPACITY_MIN: f32 = 0.0;
/// 液态玻璃底色不透明度上限。留 0.2 的余量是为了保住文字可读性。
pub const LIQUID_GLASS_BG_OPACITY_MAX: f32 = 0.80;
/// 液态玻璃底色默认值，对应「几乎透明、只靠高光勾边」的默认观感。
pub const LIQUID_GLASS_BG_OPACITY_DEFAULT: f32 = 0.15;
/// 高光强度下限，0 会让玻璃完全失去立体感。
pub const LIQUID_GLASS_SPECULAR_MIN: f32 = 0.05;
/// 高光强度上限，1.0 即满强度。
pub const LIQUID_GLASS_SPECULAR_MAX: f32 = 1.0;
/// 高光强度默认值，取偏亮的一档以突出边缘轮廓。
pub const LIQUID_GLASS_SPECULAR_DEFAULT: f32 = 0.70;
/// 边缘折射强度下限，过小则看不出玻璃厚度。
pub const LIQUID_GLASS_REFRACTION_MIN: f32 = 0.05;
/// 边缘折射强度上限，1.0 为最大弯折幅度。
pub const LIQUID_GLASS_REFRACTION_MAX: f32 = 1.0;
/// 边缘折射强度默认值，0.8 在「有厚度」与「不过度扭曲」之间取得平衡。
pub const LIQUID_GLASS_REFRACTION_DEFAULT: f32 = 0.80;

/// 窗口材质类型，决定渲染层走哪条合成路径。
///
/// 序列化值为变体名（`Solid` / `Acrylic` / `LiquidGlass`），会直接写进用户配置文件。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlassMaterial {
    /// 历史别名兼容：早期版本该变体叫 `Obsidian`，老配置里仍是这个名字，靠 alias 反序列化成功。
    #[serde(alias = "Obsidian")]
    Solid,
    Acrylic,
    LiquidGlass,
}

impl GlassMaterial {
    /// 返回设置面板中显示的中文主标题。
    ///
    /// 返回 `'static str` 而非 `String`，便于在 UI 层零分配地直接引用。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::Solid => "实体纯色",
            Self::Acrylic => "亚克力磨砂",
            Self::LiquidGlass => "液态玻璃",
        }
    }

    /// 返回主标题下方的中文副标题，用一句话说明该材质的实现方式与代价。
    pub fn subtitle_zh(self) -> &'static str {
        match self {
            Self::Solid => "纯色填充，零合成开销",
            Self::Acrylic => "Win10/11 实时磨砂模糊",
            Self::LiquidGlass => "真实边缘折射与高光",
        }
    }
}

/// 展开（从胶囊态变为面板态）的触发方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpandTrigger {
    Hover,
    Click,
}

/// 收起（从面板态回到胶囊态）的触发方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CollapseTrigger {
    Leave,
    ClickOutside,
}

/// 顶部/底部形态下，无播放内容时展示什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IdleContent {
    Time,
    Blank,
    Xiaoyu,
}

/// 主题模式。`Auto` 表示跟随 Windows 系统深浅色设置。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    Auto,
    Dark,
    Light,
}

/// 通知提示音音色。`Mute` 表示只弹视觉提示、不发声。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToastSound {
    Telegram,
    Crisp,
    Gentle,
    Mute,
}

/// 灵动岛贴在屏幕的哪一侧。左右两侧时窗口为竖长条形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum IslandPosition {
    Top,
    Bottom,
    Left,
    Right,
}

impl IslandPosition {
    /// 按 UI 展示顺序排列的全部可选位置，供设置面板遍历生成选项。
    pub const OPTIONS: [Self; 4] = [Self::Top, Self::Bottom, Self::Left, Self::Right];

    /// 是否为左右侧边形态。侧边形态使用独立的尺寸、留白与闲置内容配置。
    pub fn is_side(self) -> bool {
        matches!(self, Self::Left | Self::Right)
    }
}

/// 左右侧边形态下，无播放内容时展示什么。
///
/// 与 `IdleContent` 分开定义，是因为侧边窗口窄、放不下完整时间样式。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SideIdleContent {
    Xiaoyu,
    Blank,
}

/// 歌词来源选择模式：`Auto` 按优先级自动检索，`Manual` 只用用户指定的单一来源。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LyricSourceMode {
    Auto,
    Manual,
}

/// 具体的歌词服务提供商。实现为 `Hash` 是因为需要作为缓存键的一部分使用。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LyricSource {
    QqMusic,
    Netease,
    LrcLib,
    Kugou,
    Kuwo,
}

impl LyricSource {
    /// 返回该来源在 UI 上展示的中文名称，同时也会写进日志便于排查。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::QqMusic => "QQ 音乐",
            Self::Netease => "网易云音乐",
            Self::LrcLib => "LRCLIB",
            Self::Kugou => "酷狗音乐",
            Self::Kuwo => "酷我音乐",
        }
    }
}

/// 歌词切换时的过渡动画方案。
///
/// 带 `Blur` 的变体需要额外的模糊合成开销，性能模式下会被 `effective_lyric_transition` 降级。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LyricTransition {
    SlideBlur,
    Slide,
    Blur,
    SlideWave,
    SlideWaveBlur,
}

/// 应用主配置，与 `wacisland.json` 一一对应。
///
/// 该结构体是「唯一事实来源」：所有可持久化的用户偏好都放这里，
/// 运行期不应另建全局可变状态来重复存放这些值。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    /// 窗口材质，决定走纯色 / 亚克力 / 液态玻璃哪条渲染路径。
    pub material: GlassMaterial,
    /// 性能模式。开启后会关闭模糊类效果并把歌词过渡降级为纯位移。
    pub performance_mode: bool,
    /// 亚克力模糊半径（DIP），取值区间见 `ACRYLIC_BLUR_MIN..=ACRYLIC_BLUR_MAX`。
    pub blur_strength: f32,
    /// 亚克力着色层不透明度，取值区间见 `ACRYLIC_TINT_OPACITY_MIN..=ACRYLIC_TINT_OPACITY_MAX`。
    pub glass_opacity: f32,
    /// 是否绘制亚克力材质的描边。
    pub acrylic_border: bool,
    /// 描边不透明度（百分比），按 10% 量化，0 与 100 均为合法值。
    pub acrylic_border_opacity_percent: u32,
    /// 液态玻璃是否绘制底色层。关闭后只剩折射与高光。
    pub liquid_glass_bg_enabled: bool,
    /// 液态玻璃底色不透明度，会量化到 1% 精度。
    pub liquid_glass_bg_opacity: f32,
    /// 液态玻璃是否绘制边缘高光。
    pub liquid_glass_specular_enabled: bool,
    /// 边缘高光强度，会量化到 1% 精度。
    pub liquid_glass_specular_strength: f32,
    /// 液态玻璃是否开启边缘折射。
    pub liquid_glass_refraction_enabled: bool,
    /// 边缘折射强度，会量化到 1% 精度。
    pub liquid_glass_refraction_strength: f32,
    /// 实体纯色材质的不透明度，下限 0.05 以防窗口彻底不可见。
    pub solid_opacity: f32,
    /// 是否从封面图提取主色调作为强调色。
    pub accent_from_cover: bool,
    /// 窗口形态切换时是否叠加模糊过渡。
    pub transition_blur: bool,
    /// 灵动岛在屏幕上的停靠位置。
    pub island_position: IslandPosition,
    /// 顶部形态下距屏幕顶边的留白（DIP），夹紧到 0..=48。
    pub top_offset: f32,
    /// 底部形态下距屏幕底边的留白（DIP），夹紧到 0..=48。
    pub bottom_offset: f32,
    /// 展开面板的目标宽度（DIP），夹紧到 280..=420。
    pub expanded_width: f32,
    /// 是否按显示器 DPI 自动缩放。关闭后使用 `manual_scale_percent` 手动指定。
    pub auto_scale: bool,
    /// 手动缩放比例（百分比），仅允许 Windows DPI 档位：100/125/150/175/200/225/250。
    pub manual_scale_percent: u32,
    /// 展开触发方式。
    pub expand_trigger: ExpandTrigger,
    /// 收起触发方式。
    pub collapse_trigger: CollapseTrigger,
    /// 鼠标悬停多久后展开（毫秒），上限 800。
    pub expand_delay_ms: u32,
    /// 鼠标离开多久后收起（毫秒），上限 1500。
    pub collapse_delay_ms: u32,
    /// 顶部/底部形态下的闲置内容。
    pub idle_content: IdleContent,
    /// 左右侧边形态下的闲置内容。
    pub side_idle_content: SideIdleContent,
    /// 时间显示是否使用 24 小时制。
    pub use_24h_time: bool,
    /// 胶囊态是否显示曲名。
    pub show_compact_title: bool,
    /// 无播放内容时是否仍显示窗口。关闭则静默隐藏，只剩系统托盘入口。
    pub show_when_idle: bool,
    /// 是否显示音频可视化波形。
    pub show_visualizer: bool,
    /// SMTC（系统媒体传输控制）会话是否自动选择，关闭后使用 `smtc_manual_source_id`。
    pub smtc_auto_select: bool,
    /// 手动指定的 SMTC 会话源 ID，仅在 `smtc_auto_select == false` 时生效。
    pub smtc_manual_source_id: String,
    /// 弹簧动画刚度，夹紧到 160..=460；数值越大切换越干脆。
    pub spring_stiffness: f32,
    /// 弹簧回弹幅度（百分比），上限见 `MAX_SPRING_BOUNCE`。
    pub spring_bounce: u32,
    /// 主题模式。
    pub theme_mode: ThemeMode,
    /// 用户是否已手动隐藏窗口（托盘菜单可切换）。
    pub hidden: bool,
    /// 检测到全屏应用时是否自动让位隐藏。
    pub hide_in_fullscreen: bool,
    /// 是否从屏幕录制/截图中排除窗口（需 Win10 2004+）。
    pub hide_from_capture: bool,
    /// 启动时是否自动检查更新。
    pub auto_check_updates: bool,
    /// 是否启用通知提示。
    pub toast_enabled: bool,
    /// 通知提示音音色。
    pub toast_sound: ToastSound,
    /// 提示音量（百分比）。
    pub toast_volume_percent: u32,
    /// 是否启用歌词显示。
    pub lyrics_enabled: bool,
    /// 歌词时间轴偏移（秒），正值表示歌词提前显示，夹紧到 -10..=10 并量化到 0.1 秒。
    pub lyrics_offset_secs: f32,
    /// 歌词来源选择模式。
    pub lyrics_source_mode: LyricSourceMode,
    /// 手动模式下使用的歌词来源。
    pub lyrics_manual_source: LyricSource,
    /// 歌词切换过渡动画。
    pub lyric_transition: LyricTransition,
    /// 未知配置键的兜底存储：旧版本读到新版写入的字段时原样保留，保存时一并写回，避免静默丢配置。
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}

impl Default for AppConfig {
    /// 构造一份开箱即用的配置。
    ///
    /// 默认值倾向于「亚克力材质 + 自动缩放 + 跟随系统主题」，
    /// 因为这是绝大多数 Windows 10/11 机器上效果稳定且无需额外授权的组合。
    fn default() -> Self {
        Self {
            material: GlassMaterial::Acrylic,
            performance_mode: false,
            blur_strength: ACRYLIC_BLUR_MIN,
            glass_opacity: ACRYLIC_TINT_OPACITY_MIN,
            acrylic_border: true,
            acrylic_border_opacity_percent: 50,
            liquid_glass_bg_enabled: true,
            liquid_glass_bg_opacity: LIQUID_GLASS_BG_OPACITY_DEFAULT,
            liquid_glass_specular_enabled: true,
            liquid_glass_specular_strength: LIQUID_GLASS_SPECULAR_DEFAULT,
            liquid_glass_refraction_enabled: true,
            liquid_glass_refraction_strength: LIQUID_GLASS_REFRACTION_DEFAULT,
            solid_opacity: 1.0,
            accent_from_cover: true,
            transition_blur: true,
            island_position: IslandPosition::Top,
            top_offset: 10.0,
            bottom_offset: 10.0,
            // Apple iOS Dynamic Island media proportions scaled for desktop
            // 参照 iOS 灵动岛的媒体播放比例，再按桌面 DPI 换算成 DIP 宽度
            expanded_width: 326.0,
            auto_scale: true,
            manual_scale_percent: 100,
            expand_trigger: ExpandTrigger::Hover,
            collapse_trigger: CollapseTrigger::Leave,
            expand_delay_ms: 100,
            collapse_delay_ms: 300,
            idle_content: IdleContent::Xiaoyu,
            side_idle_content: SideIdleContent::Xiaoyu,
            use_24h_time: true,
            show_compact_title: true,
            show_when_idle: true,
            show_visualizer: true,
            smtc_auto_select: true,
            smtc_manual_source_id: String::new(),
            spring_stiffness: 290.0,
            spring_bounce: 34,
            theme_mode: ThemeMode::Auto,
            hidden: false,
            hide_in_fullscreen: false,
            hide_from_capture: false,
            auto_check_updates: true,
            toast_enabled: true,
            toast_sound: ToastSound::Telegram,
            toast_volume_percent: 50,
            lyrics_enabled: true,
            lyrics_offset_secs: 0.0,
            lyrics_source_mode: LyricSourceMode::Auto,
            lyrics_manual_source: LyricSource::QqMusic,
            lyric_transition: LyricTransition::SlideBlur,
            extra: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    /// 当前位置形态下是否应展示「小语」闲置内容。
    ///
    /// 顶部/底部读 `idle_content`，左右侧边读 `side_idle_content`，
    /// 因为两套形态可用空间不同，用户往往有不同偏好。
    pub fn shows_xiaoyu(&self) -> bool {
        if self.island_position.is_side() {
            self.side_idle_content == SideIdleContent::Xiaoyu
        } else {
            self.idle_content == IdleContent::Xiaoyu
        }
    }

    /// Effective lyric transition mode: Performance Mode forces Slide-only (no blur).
    /// 实际生效的歌词过渡方案：性能模式下强制降级为纯位移，避免模糊合成的持续开销。
    ///
    /// 返回值不影响 `lyric_transition` 本身，用户关闭性能模式后原设置会自动恢复。
    pub fn effective_lyric_transition(&self) -> LyricTransition {
        if self.performance_mode {
            LyricTransition::Slide
        } else {
            self.lyric_transition
        }
    }

    /// Resolves whether Dark theme is currently active (following Windows system theme when Auto).
    /// 解析当前是否实际使用深色主题：`Auto` 时实时查询 Windows 系统深浅色设置。
    ///
    /// 注意这里是「每次调用都查询」而非缓存，因为系统主题可能在运行中被用户改掉。
    pub fn is_dark_effective(&self) -> bool {
        match self.theme_mode {
            ThemeMode::Dark => true,
            ThemeMode::Light => false,
            ThemeMode::Auto => crate::gfx::system_uses_dark_theme(),
        }
    }
    /// Portable config path next to Wacisland.exe (never touches C: when portable).
    /// 便携版配置路径：始终与 exe 同目录，保证绿色版不往系统盘写任何文件。
    ///
    /// 取不到 exe 路径时（极少数受限环境）退回当前工作目录下的相对路径。
    pub fn config_path() -> PathBuf {
        if let Ok(mut exe) = std::env::current_exe() {
            exe.set_file_name("wacisland.json");
            return exe;
        }
        PathBuf::from("wacisland.json")
    }

    /// 从磁盘加载配置。
    ///
    /// 容错策略：文件不存在 / 解析失败都回落到默认配置而不是报错退出，
    /// 因为配置文件是用户可手改的，一次笔误不该让应用无法启动。
    /// 加载成功后会先执行 `sanitize()` 再返回，确保调用方拿到的一定是合法值。
    pub fn load() -> Self {
        let path = Self::config_path();
        if let Ok(text) = fs::read_to_string(&path) {
            // 记事本等编辑器保存 UTF-8 时会带 BOM，serde_json 无法解析，必须先剥掉
            let clean = text.trim_start_matches('\u{FEFF}');
            match serde_json::from_str::<Self>(clean) {
                Ok(mut cfg) => {
                    cfg.sanitize();
                    logger::info(
                        "CONFIG",
                        &format!(
                            "Loaded config from {:?} (material={:?}, perf_mode={})",
                            path, cfg.material, cfg.performance_mode
                        ),
                    );
                    return cfg;
                }
                Err(err) => {
                    logger::warn("CONFIG", &format!("Config parse failed, using defaults: {}", err));
                }
            }
        }
        let def = Self::default();
        logger::info("CONFIG", "Using default configuration");
        def
    }

    /// 保存配置到磁盘。
    ///
    /// 采用「先写临时文件 + fsync + 原子 rename」的写入方式：
    /// 若写到一半断电或进程被杀，原配置文件仍完整，不会出现半截 JSON 导致下次启动配置全丢。
    /// 写临时文件用带进程 ID 的后缀，避免多开实例时互相覆盖。
    pub fn save(&self) {
        let path = Self::config_path();
        if let Ok(text) = serde_json::to_string_pretty(self) {
            let staged = path.with_extension(format!("json-{}.tmp", std::process::id()));
            // 用闭包包住整个写入流程，任何一步失败都能统一落到下面的错误分支清理临时文件
            let result = (|| {
                let mut file = fs::File::create(&staged)?;
                file.write_all(text.as_bytes())?;
                // sync_all 后数据才真正落盘，否则 rename 可能先于数据写入生效
                file.sync_all()?;
                drop(file);
                fs::rename(&staged, &path)
            })();
            if let Err(err) = result {
                let _ = fs::remove_file(&staged);
                logger::error("CONFIG", &format!("Failed to save {:?}: {}", path, err));
            }
        }
    }

    /// 把所有外部可写入的数值字段修正到合法区间。
    ///
    /// 必须在「加载后」与「反序列化后」各调用一次，原因是配置文件可被手改，
    /// 而这些值会直接进入渲染/动画管线：`f32::NAN` 会让插值结果全部变成 NaN，
    /// 越界的模糊半径或缩放比例可能让窗口尺寸计算溢出。
    pub fn sanitize(&mut self) {
        self.blur_strength = self.blur_strength.clamp(ACRYLIC_BLUR_MIN, ACRYLIC_BLUR_MAX);
        self.glass_opacity = self
            .glass_opacity
            .clamp(ACRYLIC_TINT_OPACITY_MIN, ACRYLIC_TINT_OPACITY_MAX);
        let step = ACRYLIC_BORDER_OPACITY_STEP;
        // 先加半个步长再整除，实现四舍五入到最近档位，而不是简单截断（70 应停在 70 而非 70→70 的邻居）
        self.acrylic_border_opacity_percent =
            (self.acrylic_border_opacity_percent.min(100) + step / 2) / step * step;
        // is_finite 判断拦截 NaN 与 ±inf：NaN 无法参与 clamp 比较，必须单独兜底为默认值
        self.liquid_glass_bg_opacity = if self.liquid_glass_bg_opacity.is_finite() {
            (self
                .liquid_glass_bg_opacity
                .clamp(LIQUID_GLASS_BG_OPACITY_MIN, LIQUID_GLASS_BG_OPACITY_MAX)
                * 100.0)
                .round()
                / 100.0
        } else {
            LIQUID_GLASS_BG_OPACITY_DEFAULT
        };
        self.liquid_glass_specular_strength = if self.liquid_glass_specular_strength.is_finite() {
            (self
                .liquid_glass_specular_strength
                .clamp(LIQUID_GLASS_SPECULAR_MIN, LIQUID_GLASS_SPECULAR_MAX)
                * 100.0)
                .round()
                / 100.0
        } else {
            LIQUID_GLASS_SPECULAR_DEFAULT
        };
        self.liquid_glass_refraction_strength = if self.liquid_glass_refraction_strength.is_finite()
        {
            (self
                .liquid_glass_refraction_strength
                .clamp(LIQUID_GLASS_REFRACTION_MIN, LIQUID_GLASS_REFRACTION_MAX)
                * 100.0)
                .round()
                / 100.0
        } else {
            LIQUID_GLASS_REFRACTION_DEFAULT
        };
        self.solid_opacity = self.solid_opacity.clamp(0.05, 1.0);
        self.top_offset = self.top_offset.clamp(0.0, 48.0);
        self.bottom_offset = self.bottom_offset.clamp(0.0, 48.0);
        self.expanded_width = self.expanded_width.clamp(280.0, 420.0);
        // 手动缩放只接受真实存在的 DPI 档位，其余值吸附到最近档，避免出现 137% 这类无效比例
        self.manual_scale_percent = match self.manual_scale_percent {
            100 | 125 | 150 | 175 | 200 | 225 | 250 => self.manual_scale_percent,
            v => {
                // Snap to nearest valid Windows DPI scale percentage
                // 吸附到最近的合法 Windows DPI 缩放档位
                let steps = [100u32, 125, 150, 175, 200, 225, 250];
                *steps
                    .iter()
                    .min_by_key(|&&s| s.abs_diff(v))
                    .unwrap_or(&100)
            }
        };
        self.expand_delay_ms = self.expand_delay_ms.min(800);
        self.collapse_delay_ms = self.collapse_delay_ms.min(1500);
        self.spring_stiffness = self.spring_stiffness.clamp(160.0, 460.0);
        self.spring_bounce = self.spring_bounce.min(MAX_SPRING_BOUNCE);
        // 歌词偏移量化到 0.1 秒：更细的粒度用户也感知不到，却会让滑块拖动时状态频繁跳变
        let offset = if self.lyrics_offset_secs.is_finite() {
            (self.lyrics_offset_secs.clamp(-10.0, 10.0) * 10.0).round() / 10.0
        } else {
            0.0
        };
        // 小于 0.05 秒的残余偏移直接归零，避免出现 -0.0 这种会在 UI 上显示成负号的怪值
        self.lyrics_offset_secs = if offset.abs() < 0.05 { 0.0 } else { offset };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验歌词相关默认值，以及性能模式对过渡动画的强制降级行为。
    #[test]
    fn lyrics_defaults_and_performance_mode_override() {
        let mut cfg = AppConfig::default();
        assert!(cfg.lyrics_enabled);
        assert_eq!(cfg.lyrics_offset_secs, 0.0);
        assert_eq!(cfg.lyrics_source_mode, LyricSourceMode::Auto);
        assert_eq!(cfg.lyrics_manual_source, LyricSource::QqMusic);
        assert_eq!(cfg.lyric_transition, LyricTransition::SlideBlur);
        assert_eq!(cfg.effective_lyric_transition(), LyricTransition::SlideBlur);

        cfg.lyric_transition = LyricTransition::SlideWave;
        assert_eq!(cfg.effective_lyric_transition(), LyricTransition::SlideWave);

        cfg.lyric_transition = LyricTransition::SlideWaveBlur;
        assert_eq!(cfg.effective_lyric_transition(), LyricTransition::SlideWaveBlur);

        cfg.lyric_transition = LyricTransition::Blur;
        assert_eq!(cfg.effective_lyric_transition(), LyricTransition::Blur);

        cfg.performance_mode = true;
        assert_eq!(cfg.effective_lyric_transition(), LyricTransition::Slide);
    }

    /// 校验歌词偏移的清洗逻辑：越界值夹紧、微小负值归零、NaN 兜底。
    /// 同时确认旧版空 JSON 仍能反序列化出新字段的默认值。
    #[test]
    fn lyrics_offset_sanitizes_and_deserializes_legacy_json() {
        let mut cfg: AppConfig = serde_json::from_str("{}").expect("legacy empty json");
        assert!(cfg.lyrics_enabled);
        assert_eq!(cfg.lyrics_source_mode, LyricSourceMode::Auto);
        assert_eq!(cfg.lyrics_manual_source, LyricSource::QqMusic);
        assert_eq!(cfg.lyric_transition, LyricTransition::SlideBlur);

        cfg.lyrics_offset_secs = 14.27;
        cfg.sanitize();
        assert_eq!(cfg.lyrics_offset_secs, 10.0);

        cfg.lyrics_offset_secs = -0.02;
        cfg.sanitize();
        assert_eq!(cfg.lyrics_offset_secs, 0.0);
        assert!(cfg.lyrics_offset_secs.is_sign_positive());

        cfg.lyrics_offset_secs = f32::NAN;
        cfg.sanitize();
        assert_eq!(cfg.lyrics_offset_secs, 0.0);
    }

    /// 校验闲置内容配置能完整 JSON 往返，防止序列化枚举名与预期不一致导致配置丢失。
    #[test]
    fn idle_content_xiaoyu_roundtrips_json() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.idle_content, IdleContent::Xiaoyu);
        let json = serde_json::to_string(&cfg).expect("serialize default xiaoyu config");
        let parsed: AppConfig = serde_json::from_str(&json).expect("deserialize xiaoyu config");
        assert_eq!(parsed.idle_content, IdleContent::Xiaoyu);

        cfg.idle_content = IdleContent::Time;
        let json_time = serde_json::to_string(&cfg).expect("serialize time config");
        let parsed_time: AppConfig =
            serde_json::from_str(&json_time).expect("deserialize time config");
        assert_eq!(parsed_time.idle_content, IdleContent::Time);
    }

    /// 校验亚克力描边：老配置缺字段时用默认值，已保存的设置不被覆盖，越界值夹紧到 100。
    #[test]
    fn acrylic_border_uses_defaults_for_legacy_config_and_preserves_saved_settings() {
        let mut cfg: AppConfig = serde_json::from_str(r#"{"material":"Acrylic"}"#).unwrap();
        assert!(cfg.acrylic_border);
        assert_eq!(cfg.acrylic_border_opacity_percent, 50);

        cfg.acrylic_border = false;
        cfg.acrylic_border_opacity_percent = 70;
        cfg.material = GlassMaterial::Solid;
        let json = serde_json::to_string(&cfg).unwrap();
        let mut saved: AppConfig = serde_json::from_str(&json).unwrap();
        saved.sanitize();
        assert!(!saved.acrylic_border);
        assert_eq!(saved.acrylic_border_opacity_percent, 70);

        saved.acrylic_border_opacity_percent = u32::MAX;
        saved.sanitize();
        assert_eq!(saved.acrylic_border_opacity_percent, 100);
    }

    /// 校验液态玻璃材质的默认值、JSON 往返与中文标签，确保新材质能被正确持久化。
    #[test]
    fn liquid_glass_material_roundtrips_json_and_labels() {
        let mut cfg = AppConfig::default();
        assert!(cfg.liquid_glass_bg_enabled);
        assert_eq!(cfg.liquid_glass_bg_opacity, 0.15);
        assert!(cfg.liquid_glass_specular_enabled);
        assert_eq!(cfg.liquid_glass_specular_strength, 0.70);
        assert!(cfg.liquid_glass_refraction_enabled);
        assert_eq!(cfg.liquid_glass_refraction_strength, 0.80);

        cfg.material = GlassMaterial::LiquidGlass;
        cfg.liquid_glass_bg_enabled = false;
        cfg.liquid_glass_bg_opacity = 0.25;
        cfg.liquid_glass_specular_strength = 0.55;
        cfg.liquid_glass_refraction_strength = 0.95;
        assert_eq!(cfg.material.label_zh(), "液态玻璃");
        let json = serde_json::to_string(&cfg).expect("serialize liquid glass");
        assert!(json.contains("\"LiquidGlass\""));
        let mut parsed: AppConfig = serde_json::from_str(&json).expect("deserialize liquid glass");
        parsed.sanitize();
        assert_eq!(parsed.material, GlassMaterial::LiquidGlass);
        assert!(!parsed.liquid_glass_bg_enabled);
        assert_eq!(parsed.liquid_glass_bg_opacity, 0.25);
        assert_eq!(parsed.liquid_glass_specular_strength, 0.55);
        assert_eq!(parsed.liquid_glass_refraction_strength, 0.95);
    }
}
