//! # 设置窗口的绘制原语（components）
//!
//! 本模块是设置界面的「画笔层」：只负责把圆角矩形、文字、图标画到
//! Direct2D 设备上下文（`ID2D1DeviceContext5`）上。它不持有任何状态，
//! 不做命中测试、不读配置、不处理输入——这些都由上级 `settings::mod` 完成，
//! 计算好 `Rect` 与语义参数（是否选中 / 悬停 / 禁用）后传进来。
//!
//! 架构位置：
//! ```text
//! settings::mod  ──(布局 Rect + 语义状态)──▶  components::draw_*  ──▶  Direct2D
//!        │                                            │
//!        └── 配置读写 / 事件 / 生命周期                └── Theme 取色、SvgIconCache 画图标
//! ```
//!
//! 关键设计：
//! - `Theme` 集中管理深浅两套调色板，所有绘制函数一律通过 `&Theme` 取色，
//!   颜色不散落在各处；风格刻意保持中性石墨 / 米白，拒绝彩色渐变。
//! - 每次绘制都临时 `CreateSolidColorBrush` 再丢弃。Direct2D 创建画刷开销不大，
//!   但这里是每帧热点路径；若将来掉帧，优先考虑按颜色缓存画刷。
//! - 所有几何尺寸都是「逻辑像素」，由调用方按 DPI 缩放后传入，本模块不做 DPI 换算。
//!
//! 坑与约定：
//! - Direct2D 调用全部 `unsafe`，且失败时用 `if let Ok(..)` 静默跳过：
//!   宁可少画一个元素，也不要在设置界面 panic（窗口崩了用户就没法改回配置）。
//! - 文字矩形必须给足高度，否则在 `DWRITE_MEASURING_MODE_NATURAL` 下会被裁切。
//! - 更新 UI 的状态（例如下拉是否展开）由调用方决定，本模块只负责「长什么样」。

use windows::core::HSTRING;
use windows::Win32::Graphics::Direct2D::Common::{D2D1_COLOR_F, D2D_POINT_2F};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext5, ID2D1RenderTarget, D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE,
    D2D1_ROUNDED_RECT,
};
use windows::Win32::Graphics::DirectWrite::{IDWriteTextFormat, DWRITE_MEASURING_MODE_NATURAL};

use crate::config::GlassMaterial;
use crate::gfx::rgba;
use crate::gfx::svg::{IconKind, SvgIconCache};
use crate::island::renderer::Rect;
use crate::physics::clamp01;

///
/// 设置界面的调色板：只管颜色，不含任何尺寸或字体信息。
///
/// 由 [`Theme::from_dark`] 依据系统深浅色模式构造一次，之后在整个绘制流程里
/// 以只读引用反复传递，保证同一帧内所有元素色调一致。
///
/// 字段大致分三层：
/// - 背景层：`window_tint` / `rail_bg` / `card_bg` / `card_border` / `divider`；
/// - 交互态：`hover_bg` / `active_bg` / `pill_bg`；
/// - 文本与强调：`text_*` / `icon_*` / `accent*`。
///
/// 注意：`Copy` 让 `Theme` 可以随手按值传，别改它去持有堆内存的字段。
/// Modern neutral graphite / alabaster theme (zero AI cyan-purple gradients).
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    /// 是否为深色模式。少数控件（材质预览卡、功能标签）需要按它微调配色。
    pub dark: bool,
    /// 窗口整体底色，半透明，叠在 Mica / 亚克力材质层之上。
    pub window_tint: D2D1_COLOR_F,
    /// 左侧导航栏（rail）底色，比窗口底色更沉一点以形成层次。
    pub rail_bg: D2D1_COLOR_F,
    /// 卡片填充色。深色下是极低透明度的白，浅色下是近白。
    pub card_bg: D2D1_COLOR_F,
    /// 卡片 1px 细描边色，用来在近似色背景上勾出边界。
    pub card_border: D2D1_COLOR_F,
    /// 分割线颜色，比描边更淡，只做视觉分隔不抢注意力。
    pub divider: D2D1_COLOR_F,
    /// 鼠标悬停态背景。
    pub hover_bg: D2D1_COLOR_F,
    /// 选中 / 按下 / 展开态背景，比悬停再重一档。
    pub active_bg: D2D1_COLOR_F,
    /// 主文本色（标题、可点击标签）。
    pub text_primary: D2D1_COLOR_F,
    /// 次要文本色（选项文字、非强调正文）。
    pub text_secondary: D2D1_COLOR_F,
    /// 弱化文本色（副标题、禁用态），保证可读但明显后退。
    pub text_muted: D2D1_COLOR_F,
    /// 主图标颜色，`0xRRGGBB` 形式，直接喂给 SVG 光栅化缓存。
    pub icon_primary: u32,
    /// 弱化图标颜色，`0xRRGGBB` 形式，用于行前小图标、禁用箭头。
    pub icon_muted: u32,
    /// 强调色：开关开启时的底色、滑块已填充段、主按钮底色。
    pub accent: D2D1_COLOR_F,
    /// 强调色之上的前景色（开关旋钮、主按钮文字/图标），与 `accent` 强对比。
    pub accent_fg: D2D1_COLOR_F,
    /// `accent` 的 `0xRRGGBB` 形式，供需要传 u32 的 SVG 绘制使用。
    pub accent_hex: u32,
    /// `accent_fg` 的 `0xRRGGBB` 形式，同上。
    pub accent_fg_hex: u32,
    /// 药丸形控件（下拉按钮、分段控件底、数值徽章）的默认底色。
    pub pill_bg: D2D1_COLOR_F,
}

/// 按系统深浅色模式构造整套调色板。
///
/// 参数 `dark == true` 返回深色一套（近黑底 + 极淡白色叠层，强调色取近纯白），
/// 否则返回浅色一套（近白底 + 极淡黑色叠层，强调色取近纯黑）。
///
/// 注意：两套色值全部硬编码，不读取系统强调色。这样跨设备观感一致，
/// 也避免跟随用户主题色后对比度不可控（例如亮黄强调色配白字看不清）。
impl Theme {
    /// 从「是否深色」开关生成 `Theme`。
    ///
    /// 参数：`dark` 为系统当前是否为深色模式。
    /// 返回：可直接按值传递的 `Theme`（`Copy`，无需借用生命周期）。
    pub fn from_dark(dark: bool) -> Self {
        // 深色：底更黑、叠层更亮、强调色取近纯白，靠明度差而非彩色来分层
        if dark {
            Self {
                dark: true,
                window_tint: rgba(0.082, 0.082, 0.090, 0.86),
                rail_bg: rgba(0.055, 0.055, 0.062, 0.72),
                card_bg: rgba(1.0, 1.0, 1.0, 0.036),
                card_border: rgba(1.0, 1.0, 1.0, 0.085),
                divider: rgba(1.0, 1.0, 1.0, 0.065),
                hover_bg: rgba(1.0, 1.0, 1.0, 0.065),
                active_bg: rgba(1.0, 1.0, 1.0, 0.095),
                text_primary: rgba(0.955, 0.955, 0.965, 0.98),
                text_secondary: rgba(0.68, 0.68, 0.71, 0.92),
                text_muted: rgba(0.50, 0.50, 0.54, 0.88),
                icon_primary: 0xF4F4F5,
                icon_muted: 0x8E8E98,
                accent: rgba(0.955, 0.955, 0.965, 1.0),
                accent_fg: rgba(0.082, 0.082, 0.090, 1.0),
                accent_hex: 0xF4F4F5,
                accent_fg_hex: 0x141417,
                pill_bg: rgba(1.0, 1.0, 1.0, 0.075),
            }
        } else {
            // 浅色：底近白、叠层取淡黑，强调色取近纯黑，同样靠明度差分层
            Self {
                dark: false,
                window_tint: rgba(0.965, 0.965, 0.970, 0.90),
                rail_bg: rgba(0.935, 0.935, 0.942, 0.78),
                card_bg: rgba(1.0, 1.0, 1.0, 0.88),
                card_border: rgba(0.0, 0.0, 0.0, 0.085),
                divider: rgba(0.0, 0.0, 0.0, 0.065),
                hover_bg: rgba(0.0, 0.0, 0.0, 0.045),
                active_bg: rgba(0.0, 0.0, 0.0, 0.075),
                text_primary: rgba(0.095, 0.095, 0.105, 0.98),
                text_secondary: rgba(0.36, 0.36, 0.40, 0.92),
                text_muted: rgba(0.48, 0.48, 0.52, 0.88),
                icon_primary: 0x18181B,
                icon_muted: 0x71717A,
                accent: rgba(0.095, 0.095, 0.105, 1.0),
                accent_fg: rgba(1.0, 1.0, 1.0, 0.98),
                accent_hex: 0x18181B,
                accent_fg_hex: 0xFFFFFF,
                pill_bg: rgba(0.0, 0.0, 0.0, 0.055),
            }
        }
    }
}

/// 用纯色填充一个圆角矩形。
///
/// 参数：
/// - `dc`：目标设备上下文（设置窗口的离屏位图目标）；
/// - `rect`：逻辑坐标矩形，内部会转成 `D2D_RECT_F`；
/// - `r`：圆角半径，`X`/`Y` 取同一值，保证正圆角；
/// - `color`：填充色（含 alpha）。
///
/// 注意：这里每调用一次就新建一个画刷，绘制完成后随 `br` 自动释放。
pub fn fill_rr(dc: &ID2D1DeviceContext5, rect: Rect, r: f32, color: D2D1_COLOR_F) {
    unsafe {
        // 画刷创建失败就静默放弃：设置界面宁可少画一块底色也不要崩
        if let Ok(br) = dc.CreateSolidColorBrush(&color, None) {
            dc.FillRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rect.d2d(),
                    radiusX: r,
                    radiusY: r,
                },
                &br,
            );
        }
    }
}

/// 用纯色描边一个圆角矩形（不填充内部）。
///
/// 参数：
/// - `rect` / `r`：与 [`fill_rr`] 相同，描述外轮廓；
/// - `width`：线宽，逻辑像素。1px 细边是最常用的「发丝线」效果。
///
/// 注意：描边以路径为中心向内外各扩 `width/2`，所以极细线在非整数坐标上
/// 会略显模糊；如需绝对锐利，调用方要把 `rect` 对齐到半像素网格。
pub fn stroke_rr(dc: &ID2D1DeviceContext5, rect: Rect, r: f32, width: f32, color: D2D1_COLOR_F) {
    unsafe {
        if let Ok(br) = dc.CreateSolidColorBrush(&color, None) {
            dc.DrawRoundedRectangle(
                &D2D1_ROUNDED_RECT {
                    rect: rect.d2d(),
                    radiusX: r,
                    radiusY: r,
                },
                &br,
                width,
                None,
            );
        }
    }
}

/// 在指定矩形内绘制一段（单行）文本，超出部分按矩形裁剪。
///
/// 参数：
/// - `text`：要绘制的 UTF-8 文本，内部会转成 UTF-16；
/// - `fmt`：DirectWrite 文本格式（字号、字重、对齐都已预设）；
/// - `rect`：文本布局框。高度不足会裁字，宽度不足会早退换行或省略；
/// - `color`：文字颜色。
///
/// 关键点：使用 `D2D1_DRAW_TEXT_OPTIONS_CLIP`，避免文字溢出到相邻控件上
/// （设置界面元素排布紧凑，一旦溢出就是视觉事故）。
pub fn draw_text_s(
    dc: &ID2D1DeviceContext5,
    text: &str,
    fmt: &IDWriteTextFormat,
    rect: Rect,
    color: D2D1_COLOR_F,
) {
    // DirectWrite 只吃 UTF-16，跨 FFI 前先整体转换一次
    let wide = HSTRING::from(text);
    unsafe {
        if let Ok(br) = dc.CreateSolidColorBrush(&color, None) {
            // 设备上下文本身即渲染目标，向上转型后调用 DrawText
            let rt: &ID2D1RenderTarget = dc;
            rt.DrawText(
                wide.as_wide(),
                fmt,
                &rect.d2d(),
                &br,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }
}

///
/// 绘制设置界面最基础的卡片底：圆角 6dp + 1px 发丝描边，刻意做得干练紧凑。
///
/// 参数 `theme` 提供填充与描边色；不需要额外状态，因此选中 / 悬停效果
/// 由调用方在绘制卡片前后自行叠加。
/// Crisp, tight desktop card (6dp radius, hairline 1px border).
pub fn draw_card(dc: &ID2D1DeviceContext5, rect: Rect, theme: &Theme) {
    fill_rr(dc, rect, 6.0, theme.card_bg);
    stroke_rr(dc, rect, 6.0, 1.0, theme.card_border);
}

///
/// 绘制一行设置的「头部」：左侧小图标 + 主标题 + 副标题，右侧留给控件。
///
/// 参数：
/// - `row`：整行矩形，函数内部按固定内边距推导各元素位置；
/// - `icon`：行首图标（15dp 单色，不加底色块）；
/// - `title` / `subtitle`：主标题与说明文字；
/// - `fmt_title` / `fmt_sub`：对应的文本格式；
/// - `right_reserve`：右侧预留宽度，供开关 / 下拉等控件占位，避免文字压到控件上。
///
/// 关键设计：文本区宽度用 `.max(80.0)` 兜底，窗口被拖到极窄时也不会算出负宽度。
/// Clean row header: understated 15dp monochrome icon (no heavy background box) + tight title/subtitle.
#[allow(clippy::too_many_arguments)]
pub fn draw_setting_row_header(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    row: Rect,
    icon: IconKind,
    title: &str,
    subtitle: &str,
    theme: &Theme,
    fmt_title: &IDWriteTextFormat,
    fmt_sub: &IDWriteTextFormat,
    right_reserve: f32,
) {
    // 图标垂直居中于整行，透明度 0.92 略压一点，避免抢标题的注意力
    svg.draw(
        dc,
        icon,
        row.x + 20.0,
        row.y + row.h * 0.5,
        15.0,
        theme.icon_muted,
        0.92,
    );

    // 左侧 20dp 内边距 + 15dp 图标 + 3dp 间隙 = 38dp 起排
    let tx = row.x + 38.0;
    // 文本可用宽度：扣掉左右内边距与右侧控件预留，最少保留 80dp
    let tw = (row.w - 46.0 - right_reserve).max(80.0);
    // 以「标题 18 + 副标 16」共 34dp 的高度块整体垂直居中
    let title_y = row.y + (row.h - 34.0).max(8.0) * 0.5;
    draw_text_s(
        dc,
        title,
        fmt_title,
        Rect {
            x: tx,
            y: title_y,
            w: tw,
            h: 18.0,
        },
        theme.text_primary,
    );
    // 副标题紧贴标题下沿 17.5dp，用 muted 色后退一档
    draw_text_s(
        dc,
        subtitle,
        fmt_sub,
        Rect {
            x: tx,
            y: title_y + 17.5,
            w: tw,
            h: 16.0,
        },
        theme.text_muted,
    );
}

///
/// 绘制紧贴设置行标题的胶囊形「功能标签」（例如「小雨助手」）。
///
/// 参数：
/// - `rect`：标签占位矩形，高度决定圆角（取 `h/2` 但上限 8.5dp，避免变形成圆形）；
/// - `label`：标签文字；
/// - `fmt`：文本格式，字号由调用方按标签高度调用配好。
///
/// 注意：这是整个设置界面里**唯一**用彩色（淡蓝）的元素。深色/浅色各有一套
/// 低饱和蓝，用作「这是什么」的轻提示，不要扩散到其他控件，否则整体色调会跑偏。
/// Crisp pill-shaped feature highlight tag rendered beside a setting row title (e.g., "小雨助手").
pub fn draw_feature_tag(
    dc: &ID2D1DeviceContext5,
    rect: Rect,
    label: &str,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    // 深色用「亮蓝 + 低透明度」，浅色用「深蓝 + 更低透明度」，两边都能读清
    let (bg, border, fg) = if theme.dark {
        (
            rgba(0.56, 0.78, 1.0, 0.16),
            rgba(0.62, 0.82, 1.0, 0.36),
            rgba(0.84, 0.93, 1.0, 0.98),
        )
    } else {
        (
            rgba(0.16, 0.48, 0.86, 0.11),
            rgba(0.16, 0.48, 0.86, 0.28),
            rgba(0.10, 0.36, 0.72, 0.96),
        )
    };
    // 半径取高度一半，但封顶 8.5dp；高度较大时退化为圆角矩形而非椭圆
    let radius = (rect.h * 0.5).min(8.5);
    fill_rr(dc, rect, radius, bg);
    stroke_rr(dc, rect, radius, 1.0, border);
    // 文字框上移 0.4dp：抵消字体上方的行距空隙，视觉上更居中
    draw_text_s(
        dc,
        label,
        fmt,
        Rect {
            x: rect.x,
            y: rect.y - 0.4,
            w: rect.w,
            h: rect.h,
        },
        fg,
    );
}

///
/// 绘制极简扁平的下拉选择按钮（5dp 圆角），右侧带一个下箭头。
///
/// 参数：
/// - `selected_label`：当前选中项的显示文本；
/// - `open`：下拉是否已展开。展开时底色与描边都更重，视觉上「按下去了」；
/// - `hovered`：鼠标是否悬停（仅在未展开时生效）；
/// - `fmt`：文本格式。
///
/// 注意：文本可用宽度是 `w - 28`（左侧 10dp 内边距 + 右侧 18dp 留给箭头），
/// 太长的标签会被 `D2D1_DRAW_TEXT_OPTIONS_CLIP` 裁掉而不是压住箭头。
/// Minimalist flat dropdown selector button (5dp radius).
#[allow(clippy::too_many_arguments)]
pub fn draw_dropdown(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    selected_label: &str,
    open: bool,
    hovered: bool,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    // 状态优先级：展开 > 悬停 > 常态，三档底色由浅到深
    let bg = if open {
        theme.active_bg
    } else if hovered {
        theme.hover_bg
    } else {
        theme.pill_bg
    };
    fill_rr(dc, rect, 5.0, bg);
    // 展开时刻意加粗描边对比度，提示「这个控件正在被操作」
    stroke_rr(
        dc,
        rect,
        5.0,
        1.0,
        if open {
            theme.text_secondary
        } else {
            theme.card_border
        },
    );
    draw_text_s(
        dc,
        selected_label,
        fmt,
        Rect {
            x: rect.x + 10.0,
            y: rect.y,
            w: (rect.w - 28.0).max(20.0),
            h: rect.h,
        },
        theme.text_primary,
    );
    // 箭头绝对定位在右边缘内 13dp 处，不受文本长度影响
    svg.draw(
        dc,
        IconKind::ChevronDown,
        rect.x + rect.w - 13.0,
        rect.y + rect.h * 0.5,
        12.0,
        if open {
            theme.icon_primary
        } else {
            theme.icon_muted
        },
        0.9,
    );
}

///
/// 绘制「禁用 / 锁定」状态的下拉按钮。
///
/// 参数：
/// - `selected_label`：仍然显示当前值，便于用户知道锁住的是什么；
/// - 其余参数同 [`draw_dropdown`]，但这里没有 `open` / `hovered` 语义。
///
/// 关键设计：整块元素统一用 `text_muted` + `icon_muted` + 0.4 透明度，
/// 靠「整体变灰变淡」表达不可交互，不额外加锁图标以免元素过密。
/// Disabled/locked dropdown button (e.g., lyric transition locked by Performance Mode).
#[allow(clippy::too_many_arguments)]
pub fn draw_dropdown_disabled(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    selected_label: &str,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    fill_rr(dc, rect, 5.0, theme.pill_bg);
    stroke_rr(dc, rect, 5.0, 1.0, theme.divider);
    draw_text_s(
        dc,
        selected_label,
        fmt,
        Rect {
            x: rect.x + 10.0,
            y: rect.y,
            w: (rect.w - 28.0).max(20.0),
            h: rect.h,
        },
        theme.text_muted,
    );
    // 箭头压到 0.4 透明度，进一步弱化「可以点」的暗示
    svg.draw(
        dc,
        IconKind::ChevronDown,
        rect.x + rect.w - 13.0,
        rect.y + rect.h * 0.5,
        12.0,
        theme.icon_muted,
        0.4,
    );
}

///
/// 绘制紧凑的扁平步进按钮（`-` / `+`），用于歌词延迟偏移这类数值微调。
///
/// 参数：
/// - `symbol`：按钮上显示的符号文本，实现上不区分加减，纯渲染；
/// - `hovered`：悬停时底色与描边加深，提示可点。
///
/// 注意：符号直接用文本绘制（而非矢量图标），这样字体度量天然对齐，
/// 加减号和数字徽章的视觉重量也一致；代价是不同字号下需要调用方调 `fmt`。
/// Compact flat stepper button (`-` / `+`) used for numeric adjustments like lyric delay offset.
pub fn draw_stepper_button(
    dc: &ID2D1DeviceContext5,
    rect: Rect,
    symbol: &str,
    hovered: bool,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    fill_rr(
        dc,
        rect,
        5.0,
        if hovered { theme.hover_bg } else { theme.pill_bg },
    );
    stroke_rr(
        dc,
        rect,
        5.0,
        1.0,
        if hovered {
            theme.text_secondary
        } else {
            theme.card_border
        },
    );
    // 文本矩形就是整个按钮，靠 fmt 里的居中对齐把符号摆到正中
    draw_text_s(dc, symbol, fmt, rect, theme.text_primary);
}

///
/// 绘制浮层下拉菜单（带圆角与实色底，必须盖在卡片之上）。
///
/// 参数：
/// - `popup_rect`：弹层整体矩形，宽高已由调用方按选项数与 `item_h` 算好；
/// - `options`：选项文本切片，顺序即显示顺序；
/// - `item_h`：单行高度；
/// - `selected_idx`：当前选中项下标，渲染为重底色 + 右侧对勾；
/// - `hovered_idx`：鼠标悬停项下标，`None` 表示没有悬停。
///
/// 关键设计：
/// - 底色是**不透明**的实色（深色 0.98 / 浅色 0.99），否则会透出下方卡片内容；
/// - 内部留 3dp 内边距，选项行圆角 4dp，与外部 6dp 形成「盒中盒」的层次。
///
/// 注意：`selected_idx` 越界时不会有选中项显示，但也不会 panic（逐项比较而已）；
/// 宽度不足时文本区 `w - 26` 可能算出很小的值，由 `draw_text_s` 裁剪兜住。
/// Floating dropdown popup menu with rounded corners.
#[allow(clippy::too_many_arguments)]
pub fn draw_dropdown_popup(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    popup_rect: Rect,
    options: &[&str],
    item_h: f32,
    selected_idx: usize,
    hovered_idx: Option<usize>,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    // 弹层底色必须接近不透明，否则会透出下面的设置行，读起来非常脏
    let bg = if theme.dark {
        rgba(0.11, 0.11, 0.12, 0.98)
    } else {
        rgba(0.99, 0.99, 0.995, 0.99)
    };
    fill_rr(dc, popup_rect, 6.0, bg);
    stroke_rr(dc, popup_rect, 6.0, 1.0, theme.card_border);

    let pad = 3.0;
    // 逐项绘制：先铺选中/悬停底，再画文字，最后给选中项补对勾
    for (i, label) in options.iter().enumerate() {
        let ir = Rect {
            x: popup_rect.x + pad,
            y: popup_rect.y + pad + (i as f32) * item_h,
            w: popup_rect.w - pad * 2.0,
            h: item_h,
        };
        let is_sel = i == selected_idx;
        let is_hov = hovered_idx == Some(i);
        // 选中优先于悬停：选中项即使被悬停也保持 active 底
        if is_sel {
            fill_rr(dc, ir, 4.0, theme.active_bg);
        } else if is_hov {
            fill_rr(dc, ir, 4.0, theme.hover_bg);
        }
        draw_text_s(
            dc,
            label,
            fmt,
            Rect {
                x: ir.x + 8.0,
                y: ir.y,
                // 左侧 8dp 内边距 + 右侧 18dp 留给对勾
                w: ir.w - 26.0,
                h: ir.h,
            },
            if is_sel {
                theme.text_primary
            } else {
                theme.text_secondary
            },
        );
        if is_sel {
            // 对勾竖直居中、贴右边缘内 12dp，透明度拉满以示「当前值」
            svg.draw(
                dc,
                IconKind::Check,
                ir.x + ir.w - 12.0,
                ir.y + ir.h * 0.5,
                12.0,
                theme.icon_primary,
                1.0,
            );
        }
    }
}

///
/// 绘制细长的扁平开关（约 38x20dp，开启态用纯色强调色）。
///
/// 参数：
/// - `checked`：开 / 关。开启时整条轨道填 `accent`，关闭时是浅底 + 细描边；
/// - `hovered`：仅在关闭态生效，悬停时底色略深，提示可点。
///
/// 实现要点：
/// - 圆角半径取 `h/2`，保证两端是标准的半圆；
/// - 旋钮直径 = `h - 2*pad`，并通过 `pad` 与轨道边缘留出等量间隙，
///   所以开启/关闭时旋钮圆心分别为「右内边距 + 半径」「左内边距 + 半径」，
///   两端视觉留白完全对称——这是这类开关最容易画歪的地方。
///
/// 注意：整个函数体在一个 `unsafe` 块里，但只有 `CreateSolidColorBrush` /
/// `FillEllipse` 是真的 FFI；失败时静默跳过，旋钮不画而已。
/// Slim, crisp flat toggle switch (38x20dp, solid monochrome accent).
pub fn draw_toggle(
    dc: &ID2D1DeviceContext5,
    rect: Rect,
    checked: bool,
    hovered: bool,
    theme: &Theme,
) {
    // 轨道圆角取高度一半 → 两端半圆
    let r = rect.h * 0.5;
    unsafe {
        if checked {
            fill_rr(dc, rect, r, theme.accent);
        } else {
            // 关闭态：悬停加深底色，并补一圈细边让轨道在浅色卡片上仍可辨
            let bg = if hovered {
                theme.hover_bg
            } else {
                theme.pill_bg
            };
            fill_rr(dc, rect, r, bg);
            stroke_rr(dc, rect, r, 1.0, theme.card_border);
        }

        // 旋钮与轨道之间留 2.5dp 内边距，直径由轨道高度扣除两侧留白得到
        let pad = 2.5;
        let knob_r = (rect.h - pad * 2.0) * 0.5;
        let kx = if checked {
            rect.x + rect.w - pad - knob_r
        } else {
            rect.x + pad + knob_r
        };
        let ky = rect.y + rect.h * 0.5;

        // 开启态旋钮用强调色的前景色（强对比）；关闭态用中性灰，深浅各一档
        let knob_color = if checked {
            theme.accent_fg
        } else if theme.dark {
            rgba(0.85, 0.85, 0.88, 0.92)
        } else {
            rgba(0.36, 0.36, 0.40, 0.90)
        };
        if let Ok(kb) = dc.CreateSolidColorBrush(&knob_color, None) {
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: kx, y: ky },
                    radiusX: knob_r,
                    radiusY: knob_r,
                },
                &kb,
            );
        }
    }
}

///
/// 绘制扁平滑块 + 右侧紧凑数值徽章。
///
/// 参数：
/// - `track_rect`：滑轨可交互区域（只用到 `x` / `y` / `w`，高度用于求垂直中线）；
/// - `ratio`：当前进度 0.0~1.0，内部先用 `clamp01` 夹紧，越界值不会画出轨道外；
/// - `value_label`：徽章里显示的数字文案（含单位），由调用方格式化；
/// - `hovered` / `dragging`：均为真时影响旋钮半径，`dragging` 优先级更高。
///
/// 实现要点：
/// - 轨道实际高度固定 3.5dp，居中于 `track_rect`，因此行高变化不影响外观；
/// - 已填充宽度用 `.max(3.5)` 兜底，值为 0 时也保留一小段圆头，避免看起来像没画；
/// - 旋钮是「外圈强调色 + 内圈前景色小点」的双层圆，比单色圆更有实体感。
///
/// 注意：`kx` 与 `fill_w` 用同一份 `ratio` 推导，但一个按 `bar_rect.w` 算、
/// 一个额外取了 max，极端小值下两者会有亚像素级错位，属于可接受的取舍。
/// Crisp flat slider + compact 4dp numeric badge.
#[allow(clippy::too_many_arguments)]
pub fn draw_slider(
    dc: &ID2D1DeviceContext5,
    track_rect: Rect,
    ratio: f32,
    value_label: &str,
    hovered: bool,
    dragging: bool,
    theme: &Theme,
    fmt_badge: &IDWriteTextFormat,
) {
    // 夹紧到 0~1：调用方传进来的可能是带惯性的越界值
    let ratio = clamp01(ratio);
    let cy = track_rect.y + track_rect.h * 0.5;
    let bar_h = 3.5;
    // 细轨道在可交互区域里垂直居中
    let bar_rect = Rect {
        x: track_rect.x,
        y: cy - bar_h * 0.5,
        w: track_rect.w,
        h: bar_h,
    };

    // 底层：完整的浅色轨道
    fill_rr(dc, bar_rect, 1.75, theme.pill_bg);

    // 已填充段：最少留 3.5dp，值为 0 时也有一个圆头提示轨道存在
    let fill_w = (bar_rect.w * ratio).max(3.5);
    fill_rr(
        dc,
        Rect {
            x: bar_rect.x,
            y: bar_rect.y,
            w: fill_w,
            h: bar_h,
        },
        1.75,
        theme.accent,
    );

    // 旋钮圆心直接落在进度点上；半径按 拖拽 > 悬停 > 常态 三档放大
    let kx = bar_rect.x + bar_rect.w * ratio;
    let thumb_r = if dragging {
        6.5
    } else if hovered {
        6.0
    } else {
        5.2
    };
    unsafe {
        // 外圈：强调色实心圆，构成旋钮主体
        if let Ok(outer) = dc.CreateSolidColorBrush(&theme.accent, None) {
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: kx, y: cy },
                    radiusX: thumb_r,
                    radiusY: thumb_r,
                },
                &outer,
            );
        }
        // 内圈：前景色小圆点，直径约为外圈 38%，做出「凹陷」观感
        if let Ok(inner) = dc.CreateSolidColorBrush(&theme.accent_fg, None) {
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: kx, y: cy },
                    radiusX: thumb_r * 0.38,
                    radiusY: thumb_r * 0.38,
                },
                &inner,
            );
        }
    }

    // 数值徽章固定在轨道右侧 10dp 处，宽 48dp，避免数字位数变化时抖动
    let badge = Rect {
        x: track_rect.x + track_rect.w + 10.0,
        y: cy - 10.0,
        w: 48.0,
        h: 20.0,
    };
    fill_rr(dc, badge, 4.0, theme.pill_bg);
    draw_text_s(dc, value_label, fmt_badge, badge, theme.text_primary);
}

///
/// 绘制两段式分段控件（外框 5dp 圆角，选中药丸 3.5dp 圆角）。
///
/// 参数：
/// - `labels`：固定两项文本，长度由类型 `[&str; 2]` 保证；
/// - `active_idx`：选中项下标（0 或 1）；
/// - `hovered_idx`：悬停项下标，`None` 表示无。选中项优先，不与悬停叠加。
///
/// 布局：先扣掉 2dp 内边距，剩余宽度对半分；选中段用 `accent` 底 + `accent_fg` 字，
/// 未选中段用次要文本色，悬停时补一层 `hover_bg`。
///
/// 注意：当前设置界面走的是下拉而不是分段控件，此函数暂时没人调用，
/// 因此上面加了 `dead_code` 豁免；保留是为了后续「即时生效」类布尔选项复用。
/// Crisp flat 2-option segmented control (5dp outer radius, 3.5dp active pill).
#[allow(dead_code, clippy::too_many_arguments)]
pub fn draw_segmented(
    dc: &ID2D1DeviceContext5,
    rect: Rect,
    labels: [&str; 2],
    active_idx: usize,
    hovered_idx: Option<usize>,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    fill_rr(dc, rect, 5.0, theme.pill_bg);
    stroke_rr(dc, rect, 5.0, 1.0, theme.card_border);

    // 内边距 2dp：外框与选中药丸之间只留一层细缝，观感更紧凑
    let pad = 2.0;
    let seg_w = (rect.w - pad * 2.0) * 0.5;
    for (i, label) in labels.iter().enumerate() {
        let sr = Rect {
            x: rect.x + pad + (i as f32) * seg_w,
            y: rect.y + pad,
            w: seg_w,
            h: rect.h - pad * 2.0,
        };
        if i == active_idx {
            // 选中段：实心强调色药丸 + 反色文字
            fill_rr(dc, sr, 3.5, theme.accent);
            draw_text_s(dc, label, fmt, sr, theme.accent_fg);
        } else {
            // 未选中段：仅悬停时补一层浅底，否则完全透明露出外框底色
            if hovered_idx == Some(i) {
                fill_rr(dc, sr, 3.5, theme.hover_bg);
            }
            draw_text_s(dc, label, fmt, sr, theme.text_secondary);
        }
    }
}

///
/// 绘制「材质预览卡」：把 Solid / Acrylic / LiquidGlass 三种玻璃材质
/// 画成一张微缩的桌面示意图，让用户不用真的切换就能看出差别。
///
/// 参数：
/// - `rect`：整卡矩形（6dp 圆角），选中时描边加深到 1.4dp 并换成强调色；
/// - `material`：要预览的材质枚举，决定预览条底色与药丸体内芯；
/// - `selected` / `hovered`：控制背景与描边，二者同时为真时选中优先；
/// - `fmt_title` / `fmt_sub`：材质名（`label_zh`）与一行副标题的文本格式。
///
/// 结构（自上而下）：
/// 1. 预览条：按材质给一个中性灰阶底色，模拟桌面壁纸；
/// 2. 两个错位的几何色块：制造背景层次，用来体现半透明与边缘折射；
/// 3. 中央迷你「灵动岛」药丸：按材质画出实心 / 半透 / 带高光三种质感；
/// 4. 选中角标：右上角圆形勾选；
/// 5. 材质名与副标题。
///
/// 注意：整个预览是**纯几何模拟**，不真的调用 Mica / 亚克力合成，
/// 所以这里的色值只是「看起来像」，不是实际渲染参数——改这里不会影响主界面。
/// Compact architectural Material Preview Card (6dp radius, neutral tonal surface, zero neon orbs).
#[allow(clippy::too_many_arguments)]
pub fn draw_material_card(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    material: GlassMaterial,
    selected: bool,
    hovered: bool,
    theme: &Theme,
    fmt_title: &IDWriteTextFormat,
    fmt_sub: &IDWriteTextFormat,
) {
    // 卡片底色：选中 > 悬停 > 常态
    let bg = if selected {
        theme.active_bg
    } else if hovered {
        theme.hover_bg
    } else {
        theme.card_bg
    };
    fill_rr(dc, rect, 6.0, bg);
    stroke_rr(
        dc,
        rect,
        6.0,
        if selected { 1.4 } else { 1.0 },
        if selected {
            theme.accent
        } else {
            theme.card_border
        },
    );

    // Compact neutral desktop preview strip
    // 预览条：卡片内留 8dp 边距，高 48dp，横向撑满
    let pv = Rect {
        x: rect.x + 8.0,
        y: rect.y + 8.0,
        w: rect.w - 16.0,
        h: 48.0,
    };
    // 三种材质给三档中性灰：Solid 最实、Acrylic 稍亮、LiquidGlass 带一点冷调
    let pv_bg = match material {
        GlassMaterial::Solid => {
            if theme.dark {
                rgba(0.16, 0.16, 0.18, 0.95)
            } else {
                rgba(0.86, 0.86, 0.89, 0.95)
            }
        }
        GlassMaterial::Acrylic => {
            if theme.dark {
                rgba(0.22, 0.23, 0.25, 0.95)
            } else {
                rgba(0.82, 0.84, 0.87, 0.95)
            }
        }
        GlassMaterial::LiquidGlass => {
            if theme.dark {
                rgba(0.26, 0.30, 0.36, 0.95)
            } else {
                rgba(0.84, 0.88, 0.94, 0.95)
            }
        }
    };
    fill_rr(dc, pv, 4.0, pv_bg);

    // Subtle geometric desktop blocks behind the pill to showcase translucency & edge refraction
    // 背景几何块颜色：液态玻璃用淡蓝（暗示折射），其余材质只用中性明暗差
    let block_col = if material == GlassMaterial::LiquidGlass {
        if theme.dark {
            rgba(0.76, 0.86, 1.0, 0.28)
        } else {
            rgba(0.30, 0.48, 0.78, 0.22)
        }
    } else if theme.dark {
        rgba(1.0, 1.0, 1.0, 0.14)
    } else {
        rgba(0.0, 0.0, 0.0, 0.10)
    };
    fill_rr(
        dc,
        Rect {
            x: pv.x + pv.w * 0.18,
            y: pv.y + 8.0,
            w: 36.0,
            h: 32.0,
        },
        3.0,
        block_col,
    );
    fill_rr(
        dc,
        Rect {
            x: pv.x + pv.w * 0.56,
            y: pv.y + 12.0,
            w: 44.0,
            h: 26.0,
        },
        3.0,
        block_col,
    );

    // Mini Dynamic Island pill (authentic 3.5:1 ratio)
    // 迷你灵动岛：宽度按预览条宽度推算并夹在 72~92dp，保持约 3.5:1 的真实比例
    let mp_w = (pv.w - 28.0).clamp(72.0, 92.0);
    let mp = Rect {
        x: pv.x + (pv.w - mp_w) * 0.5,
        y: pv.y + 13.0,
        w: mp_w,
        h: 22.0,
    };
    // 三种材质的「实体感」依次减弱：实心 → 半透 → 极淡 + 高光
    match material {
        GlassMaterial::Solid => fill_rr(dc, mp, 11.0, rgba(0.05, 0.05, 0.06, 0.99)),
        GlassMaterial::Acrylic => fill_rr(dc, mp, 11.0, rgba(0.08, 0.09, 0.11, 0.68)),
        GlassMaterial::LiquidGlass => {
            // Ultra-sheer theme-matched glass body with top-bright / bottom-soft vertical specular
            let body = if theme.dark {
                rgba(0.05, 0.055, 0.07, 0.26)
            } else {
                rgba(1.0, 1.0, 1.0, 0.32)
            };
            fill_rr(dc, mp, 11.0, body);
            // Bright top specular highlight (no left/right border)
            fill_rr(
                dc,
                Rect {
                    x: mp.x + 10.0,
                    y: mp.y + 0.6,
                    w: (mp.w - 20.0).max(8.0),
                    h: 1.4,
                },
                0.7,
                rgba(1.0, 1.0, 1.0, 0.92),
            );
            // Softer bottom secondary specular highlight
            fill_rr(
                dc,
                Rect {
                    x: mp.x + 12.0,
                    y: mp.y + mp.h - 1.8,
                    w: (mp.w - 24.0).max(8.0),
                    h: 1.0,
                },
                0.5,
                rgba(1.0, 1.0, 1.0, 0.38),
            );
        }
    }
    // 药丸内的装饰：左下一个小圆点 + 右侧三根不等高竖条，模拟图标与波形
    // Minimal monochrome dot + 3 bars inside preview pill
    let fg_pill = if material == GlassMaterial::LiquidGlass && !theme.dark {
        rgba(0.10, 0.12, 0.16, 0.88)
    } else {
        rgba(0.95, 0.95, 0.96, 0.92)
    };
    fill_rr(
        dc,
        Rect {
            x: mp.x + 8.0,
            y: mp.y + 7.0,
            w: 8.0,
            h: 8.0,
        },
        4.0,
        fg_pill,
    );
    for (i, h) in [6.0f32, 11.0, 5.0].iter().enumerate() {
        fill_rr(
            dc,
            Rect {
                x: mp.x + mp.w - 20.0 + (i as f32) * 4.2,
                y: mp.y + (mp.h - h) * 0.5,
                w: 2.2,
                h: *h,
            },
            1.1,
            fg_pill,
        );
    }

    // 选中角标：右上角 15dp 实心圆 + 反色对勾，压在预览条之上
    if selected {
        let cx = rect.x + rect.w - 16.0;
        let cy = rect.y + 16.0;
        unsafe {
            if let Ok(br) = dc.CreateSolidColorBrush(&theme.accent, None) {
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: cx, y: cy },
                        radiusX: 7.5,
                        radiusY: 7.5,
                    },
                    &br,
                );
            }
        }
        svg.draw(dc, IconKind::Check, cx, cy, 10.0, theme.accent_fg_hex, 1.0);
    }

    // 材质名紧贴预览条下方 7dp，副标题再往下 18dp，形成紧凑两行信息
    draw_text_s(
        dc,
        material.label_zh(),
        fmt_title,
        Rect {
            x: rect.x + 10.0,
            y: pv.y + pv.h + 7.0,
            w: rect.w - 20.0,
            h: 18.0,
        },
        theme.text_primary,
    );
    draw_text_s(
        dc,
        material.subtitle_zh(),
        fmt_sub,
        Rect {
            x: rect.x + 10.0,
            y: pv.y + pv.h + 25.0,
            w: rect.w - 20.0,
            h: 16.0,
        },
        theme.text_muted,
    );
}

///
/// 绘制单个参数的「重置」图标按钮（约 22x22dp，4dp 圆角）。
///
/// 参数：
/// - `modified`：该参数是否被用户改过。未改动时只画一条极淡虚线边，
///   几乎隐形，避免满屏都是可点元素造成噪音；
/// - `hovered`：悬停时补实底 + 实边，并提高图标透明度。
///
/// 观感三档：
/// - 悬停：`hover_bg` 底 + 1px 边 + 图标 0.96；
/// - 已改：`pill_bg` 底 + 1px 边 + 图标 0.85；
/// - 未改：无底 + 0.8px 淡边 + 图标 0.35（仅是「这里有个东西」的暗示）。
///
/// 注意：三档的差别相当细腻，深色模式下尤其容易看不出来；调整时请两套主题一起看。
/// Compact square per-parameter reset icon button (22x22dp, 4dp radius).
pub fn draw_reset_icon_btn(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    modified: bool,
    hovered: bool,
    theme: &Theme,
) {
    // 背景三态：悬停 > 已修改 > 未修改（未修改时不铺底，只留一条淡边）
    if hovered {
        fill_rr(dc, rect, 4.0, theme.hover_bg);
        stroke_rr(dc, rect, 4.0, 1.0, theme.card_border);
    } else if modified {
        fill_rr(dc, rect, 4.0, theme.pill_bg);
        stroke_rr(dc, rect, 4.0, 1.0, theme.card_border);
    } else {
        stroke_rr(dc, rect, 4.0, 0.8, theme.divider);
    }
    // 图标居中，颜色/透明度与背景三态对齐，保证同一档内观感统一
    svg.draw(
        dc,
        IconKind::Reset,
        rect.x + rect.w * 0.5,
        rect.y + rect.h * 0.5,
        11.5,
        if hovered || modified {
            theme.icon_primary
        } else {
            theme.icon_muted
        },
        if hovered {
            0.96
        } else if modified {
            0.85
        } else {
            0.35
        },
    );
}

///
/// 绘制操作按钮，支持「主按钮 / 次按钮」两种形态（均 5dp 圆角）。
///
/// 参数：
/// - `icon` / `label`：左侧图标与右侧文字，图标固定在左内边距 16dp 处；
/// - `primary == true`：实心强调色底 + 反色图标文字，用于行内的主操作；
/// - `primary == false`：卡片底 + 1px 边 + 主文本色，用于次要操作。
///
/// 悬停反馈的差别是有意为之：
/// - 主按钮保持底色不变，只叠一层同色系明暗（深色压黑、浅色提白），
///   这样不会破坏「实心」的存在感；
/// - 次按钮切换底色（`card_bg` → `hover_bg`），因为它们本来就没有实底。
///
/// 注意：文字区从 `x + 22` 起、宽 `w - 26`，即图标占 16..22 这 6dp 间隙，
/// 左侧留 4dp 余量；标签过长会被裁剪，不会与右侧边缘冲突。
/// Crisp flat action button (5dp radius, solid monochrome primary / bordered secondary).
#[allow(clippy::too_many_arguments)]
pub fn draw_action_button(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    icon: IconKind,
    label: &str,
    primary: bool,
    hovered: bool,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    if primary {
        // 主按钮：实心强调色，悬停时只叠加一层极淡的黑/白，不改主体色
        fill_rr(dc, rect, 5.0, theme.accent);
        if hovered {
            fill_rr(
                dc,
                rect,
                5.0,
                if theme.dark {
                    rgba(0.0, 0.0, 0.0, 0.12)
                } else {
                    rgba(1.0, 1.0, 1.0, 0.14)
                },
            );
        }
        // 图标与文字都用 accent_fg（反色），保证在实心底上足够清晰
        svg.draw(
            dc,
            icon,
            rect.x + 16.0,
            rect.y + rect.h * 0.5,
            14.0,
            theme.accent_fg_hex,
            0.96,
        );
        draw_text_s(
            dc,
            label,
            fmt,
            Rect {
                x: rect.x + 22.0,
                y: rect.y,
                w: rect.w - 26.0,
                h: rect.h,
            },
            theme.accent_fg,
        );
    } else {
        // 次按钮：常态用卡片底，悬停换成浅底，并始终保留一条细边界定边界
        fill_rr(
            dc,
            rect,
            5.0,
            if hovered {
                theme.hover_bg
            } else {
                theme.card_bg
            },
        );
        stroke_rr(dc, rect, 5.0, 1.0, theme.card_border);
        svg.draw(
            dc,
            icon,
            rect.x + 16.0,
            rect.y + rect.h * 0.5,
            14.0,
            theme.icon_primary,
            0.88,
        );
        draw_text_s(
            dc,
            label,
            fmt,
            Rect {
                x: rect.x + 22.0,
                y: rect.y,
                w: rect.w - 26.0,
                h: rect.h,
            },
            theme.text_primary,
        );
    }
}

///
/// 绘制红色危险操作按钮（例如「恢复默认值」的二次确认）。
///
/// 参数：
/// - `icon` / `label`：左侧图标与文字；
/// - `hovered`：悬停时背景红色更实、透明度更高，给出「真的会执行」的压力感。
///
/// 关键设计：红色不在 `Theme` 里，而是本函数内置的两套常量——
/// 因为这是整个界面上唯一的「破坏性操作」入口，颜色语义要独立于主题强调色，
/// 将来换主题也不会让危险按钮变成中性色。
///
/// 注意：深浅色各返回四元组 `(背景, 描边, 文字, 图标 hex)`；
/// 悬停只改背景一项，描边与文字保持不变，避免闪烁。
/// Red danger confirmation button (e.g., double-confirm reset defaults).
#[allow(clippy::too_many_arguments)]
pub fn draw_danger_button(
    dc: &ID2D1DeviceContext5,
    svg: &mut SvgIconCache,
    rect: Rect,
    icon: IconKind,
    label: &str,
    hovered: bool,
    theme: &Theme,
    fmt: &IDWriteTextFormat,
) {
    // 一次性取出四种颜色，避免下面反复写 if theme.dark 分支
    let (bg, border, text_col, icon_hex) = if theme.dark {
        (
            if hovered {
                rgba(0.92, 0.22, 0.22, 0.24)
            } else {
                rgba(0.92, 0.22, 0.22, 0.14)
            },
            rgba(0.96, 0.30, 0.30, 0.65),
            rgba(0.98, 0.38, 0.38, 1.0),
            0xFA6161u32,
        )
    } else {
        (
            if hovered {
                rgba(0.86, 0.16, 0.16, 0.16)
            } else {
                rgba(0.86, 0.16, 0.16, 0.09)
            },
            rgba(0.84, 0.16, 0.16, 0.55),
            rgba(0.80, 0.12, 0.12, 1.0),
            0xCC1F1Fu32,
        )
    };
    fill_rr(dc, rect, 5.0, bg);
    stroke_rr(dc, rect, 5.0, 1.0, border);
    // 图标比普通操作按钮再左移 2dp（14dp 起），给「危险」二字留出视觉重量
    svg.draw(
        dc,
        icon,
        rect.x + 14.0,
        rect.y + rect.h * 0.5,
        13.5,
        icon_hex,
        0.96,
    );
    draw_text_s(
        dc,
        label,
        fmt,
        Rect {
            x: rect.x + 20.0,
            y: rect.y,
            w: rect.w - 24.0,
            h: rect.h,
        },
        text_col,
    );
}
