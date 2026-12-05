//! GPU 原生的 SVG 图标绘制模块。
//!
//! 思路：不引入任何第三方 SVG 光栅化库，而是直接把一小段 SVG 文本交给
//! Direct2D 1.3 的 `ID2D1SvgDocument` 解析，由 GPU 在每个 DPI 下矢量绘制，
//! 因此放大到 500% 缩放依然锐利，且没有位图缓存的内存膨胀。
//!
//! 在整体架构中的位置：上层 UI 通过 `IconKind` 点名图标，本模块负责
//! "拼 XML → 建成 SvgDocument → 变换到目标位置 → 交给设备上下文绘制"。
//!
//! 关键设计/坑：
//! - 图标文档按 `(图标种类, 颜色)` 缓存，颜色变了就要另建文档，
//!   所以缓存键里必须带颜色，否则改色不生效。
//! - 透明度只有 20 档（量化到 1/20），用同一个文档改属性实现淡入淡出，
//!   避免每帧重建文档；档位换成连续值会导致缓存完全失效。
//! - 所有路径以 24×24 为设计坐标系，绘制时按 `size / 24` 缩放，
//!   因此任何尺寸都只需一次矩阵变换。
//! - `SHCreateMemStream` 创建的流由 Direct2D 接管引用，不需要手动释放。
use std::collections::HashMap;
use windows::core::w;
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_F;
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext5, ID2D1SvgDocument, ID2D1SvgElement, D2D1_SVG_ATTRIBUTE_POD_TYPE_FLOAT,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// 界面可用的图标种类枚举。
///
/// 同时派生 `Copy/Eq/Hash`，因为它要作为 `SvgIconCache` 的缓存键的一部分；
/// 若后续新增图标，只需在此加一个变体，并在 `build_svg_xml` 中补一条 match 分支，
/// 编译器会用穷尽性检查提醒漏写。
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconKind {
    /// 播放：向右的实心三角。
    Play,
    /// 暂停：两根竖直圆角条。
    Pause,
    /// 上一曲：两个三角整体水平镜像。
    SkipPrev,
    /// 下一曲：两个三角正向排列。
    SkipNext,
    /// 音乐：音符加两个圆环。
    Music,
    /// 设置：齿轮。
    Settings,
    /// 均衡器/滑块：三条横线加圆点。
    Sliders,
    /// 闪光/智能：四角星加一颗小星。
    Sparkles,
    /// 图层：三层叠放的菱形与折线。
    Layers,
    /// 信息：圆环内加感叹号。
    Info,
    /// 关闭：交叉的两条线。
    Close,
    /// 最小化：一条横线。
    Minimize,
    /// 重置：逆时针圆弧加箭头。
    Reset,
    /// 勾选：对勾折线。
    Check,
    /// CPU：芯片外框加引脚。
    Cpu,
    /// 时钟：圆环加指针。
    Clock,
    /// 文件夹：带折角的文件夹轮廓。
    Folder,
    /// 眼睛/可见性：杏仁形轮廓加瞳孔。
    Eye,
    /// 品牌标记：圆角胶囊加内部点阵。
    Brand,
    /// 下拉箭头：向下的折线。
    ChevronDown,
}

/// GPU-native SVG icon cache backed by Direct2D 1.3 `ID2D1SvgDocument`.
/// Zero external SVG rasterizer bloat, razor-sharp at every DPI.
///
/// 图标文档缓存。键为 `(图标种类, RGB 颜色)`，值为
/// `(文档, 根元素, 上次设置的透明度档位)`。
///
/// 注意：缓存的文档生命周期与 `ID2D1DeviceContext5` 所依附的 D2D 设备相关，
/// 设备重建（例如显卡驱动重置）后必须调用 `clear` 并重新绘制，
/// 否则继续用旧文档会得到 `D2DERR_WRONG_STATE` 之类的错误。
pub struct SvgIconCache {
    /// 文档表，第三个元素是当前 alpha 的量化档位（0~20），避免重复设置属性。
    docs: HashMap<(IconKind, u32), (ID2D1SvgDocument, ID2D1SvgElement, u8)>,
}

impl SvgIconCache {
    /// 创建一个空的图标缓存。
    /// 首次绘制每个图标时才会真正解析 SVG，属于按需加载。
    pub fn new() -> Self {
        Self {
            docs: HashMap::new(),
        }
    }

    /// 清空所有缓存的 SVG 文档，用于设备丢失/重建后强制重新解析。
    pub fn clear(&mut self) {
        self.docs.clear();
    }

    /// Draws a crisp GPU vector SVG icon centered at `(x, y)` with logical size `size` (dp).
    ///
    /// 在 `(x, y)` 处绘制一个边长 `size`（逻辑像素/DIP）的图标，图标以该点为中心。
    ///
    /// 参数：
    /// - `dc` 目标设备上下文，必须与缓存的文档来自同一 D2D 设备；
    /// - `icon` 图标种类；
    /// - `x`/`y` 中心点坐标（已处于当前变换空间）；
    /// - `size` 目标边长，内部按 `size/24` 缩放 24×24 的设计坐标系；
    /// - `rgb_hex` 颜色，形如 0xRRGGBB，只取低 24 位；
    /// - `opacity` 不透明度 0~1，会被量化成 20 档。
    ///
    /// 注意：绘制结束后会把设备上下文的变换矩阵恢复原状，
    /// 因此调用方不必自行保存/还原变换。
    pub fn draw(
        &mut self,
        dc: &ID2D1DeviceContext5,
        icon: IconKind,
        x: f32,
        y: f32,
        size: f32,
        rgb_hex: u32,
        opacity: f32,
    ) {
        // 把 0~1 的透明度量化到 0~20 档：同一档位共用一份文档，
        // 淡入动画逐帧调用时能命中缓存而不用重建 SVG。
        let alpha_q = (opacity.clamp(0.0, 1.0) * 20.0).round() as u8;
        // 完全透明直接跳过，省掉一整次文档查找与绘制。
        if alpha_q == 0 {
            return;
        }
        // 颜色只保留低 24 位（丢弃可能的 alpha/高位噪声），保证缓存键稳定。
        let key = (icon, rgb_hex & 0x00FF_FFFF);

        // 命中缺失时才构建 XML 并解析文档；这里用 Entry 模式避免二次查找。
        if let std::collections::hash_map::Entry::Vacant(entry) = self.docs.entry(key) {
            let xml = build_svg_xml(icon, key.1);
            // SHCreateMemStream 返回的流内部引用计数由 Direct2D 接管，
            // 成功创建文档后无需手动释放。Some(...) 包一层是因为参数类型为 Option。
            if let Some(stream) = unsafe { SHCreateMemStream(Some(xml.as_bytes())) } {
                // 视口固定 24×24，与所有图标的 viewBox 保持一致，缩放交给矩阵。
                let vp = D2D_SIZE_F {
                    width: 24.0,
                    height: 24.0,
                };
                if let Ok(doc) = unsafe { dc.CreateSvgDocument(&stream, vp) } {
                    if let Ok(root) = unsafe { doc.GetRoot() } {
                        // 初始档位写 20（完全不透明），下次绘制时若不同会重新设置属性。
                        entry.insert((doc, root, 20));
                    }
                }
            }
        }

        if let Some((doc, root, previous_alpha)) = self.docs.get_mut(&key) {
            unsafe {
                // 透明度变化时只改根元素的 fill-opacity / stroke-opacity，
                // 子元素会继承，因此不必遍历整棵树，代价极低。
                if *previous_alpha != alpha_q {
                    let alpha = f32::from(alpha_q) / 20.0;
                    for name in [w!("fill-opacity"), w!("stroke-opacity")] {
                        // SetAttributeValue2 的第一个参数是属性名，第二个是"POD 值类型"，
                        // 第三个是裸指针 + 字节数。这类接口签名是裸指针，
                        // 一旦类型或长度填错就会写入错误数据甚至越界，需严格对应 f32。
                        let _ = root.SetAttributeValue2(
                            name,
                            D2D1_SVG_ATTRIBUTE_POD_TYPE_FLOAT,
                            (&alpha as *const f32).cast(),
                            std::mem::size_of::<f32>() as u32,
                        );
                    }
                    *previous_alpha = alpha_q;
                }
                // 保存调用方的变换，绘制完再还原，做到对上层"无副作用"。
                let mut prev = Matrix3x2::default();
                dc.GetTransform(&mut prev);
                let scale = size / 24.0;
                // 因为 DrawSvgDocument 以文档原点为基准绘制，而接口要求按中心定位，
                // 所以要把平移量设为 x - size/2 把左上角挪回去。
                let tx = x - size * 0.5;
                let ty = y - size * 0.5;
                // D2D 的矩阵是行向量约定：M11/M22 缩放，M31/M32 为平移分量。
                let mat = Matrix3x2 {
                    M11: scale,
                    M12: 0.0,
                    M21: 0.0,
                    M22: scale,
                    M31: tx,
                    M32: ty,
                };
                // 注意相乘顺序：本地缩放平移要先作用，再叠加调用方已有的变换，
                // 因此是 mat * prev；反过来写会导致图标在页面滚动/缩放的容器里漂移。
                let combined = mat * prev;
                dc.SetTransform(&combined);
                dc.DrawSvgDocument(&*doc);
                dc.SetTransform(&prev);
            }
        }
    }
}

/// 为指定图标生成完整的 SVG 文本（含外层 `<svg>` 包装）。
///
/// 参数 `rgb_hex` 为 0xRRGGBB 颜色值，会被格式化成 `#RRGGBB` 注入到路径的
/// `fill`/`stroke` 属性中；`& 0x00FF_FFFF` 用于剔除高位，防止生成非法颜色串。
///
/// 注意：本函数内大量使用 `r#"..."#` 原始字符串保存 SVG 片段，
/// 其中 `{c}` / `{color}` / `{transform}` 是 `format!` 的具名占位符，
/// 而双花括号 `{{` 之类在原始字符串里也要小心，改动时不要破坏占位符语法。
fn build_svg_xml(icon: IconKind, rgb_hex: u32) -> String {
    let color = format!("#{:06X}", rgb_hex & 0x00FF_FFFF);
    let body = match icon {
        IconKind::Play => format!(
            r#"<path d="M7.5 5.25C7.5 4.35 8.48 3.8 9.25 4.27L19.1 10.27C19.83 10.72 19.83 11.78 19.1 12.23L9.25 18.23C8.48 18.7 7.5 18.15 7.5 17.25Z" fill="{c}"/>"#,
            c = color
        ),
        IconKind::Pause => format!(
            r#"<rect x="6.5" y="4.5" width="4" height="15" rx="1.6" fill="{c}"/><rect x="13.5" y="4.5" width="4" height="15" rx="1.6" fill="{c}"/>"#,
            c = color
        ),
        // 上一曲与下一曲共用同一条路径，靠左右镜像矩阵区分方向，
        // 避免维护两份几乎相同的 path 数据。
        IconKind::SkipPrev | IconKind::SkipNext => {
            let transform = if icon == IconKind::SkipPrev {
                "matrix(-1 0 0 1 24 0)"
            } else {
                "matrix(1 0 0 1 0 0)"
            };
            format!(
                r#"<path transform="{transform}" d="M1.5 6.8Q1.5 5.4 2.8 6.1L11.5 11.1Q12.8 12 11.5 12.9L2.8 17.9Q1.5 18.6 1.5 17.2ZM12 6.8Q12 5.4 13.3 6.1L22 11.1Q23.3 12 22 12.9L13.3 17.9Q12 18.6 12 17.2Z" fill="{color}"/>"#
            )
        }
        IconKind::Music => format!(
            r#"<path d="M9 18V6.5L19 4.5V16" fill="none" stroke="{c}" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/><circle cx="6.5" cy="18" r="2.5" fill="none" stroke="{c}" stroke-width="2"/><circle cx="16.5" cy="16" r="2.5" fill="none" stroke="{c}" stroke-width="2"/>"#,
            c = color
        ),
        IconKind::Settings => format!(
            r#"<circle cx="12" cy="12" r="3.2" fill="none" stroke="{c}" stroke-width="1.9"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09A1.65 1.65 0 0 0 9 19.4a1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09A1.65 1.65 0 0 0 4.6 9a1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1z" fill="none" stroke="{c}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Sliders => format!(
            r#"<line x1="4" y1="6" x2="20" y2="6" stroke="{c}" stroke-width="1.9" stroke-linecap="round"/><circle cx="9" cy="6" r="2.2" fill="{c}"/><line x1="4" y1="12" x2="20" y2="12" stroke="{c}" stroke-width="1.9" stroke-linecap="round"/><circle cx="15.5" cy="12" r="2.2" fill="{c}"/><line x1="4" y1="18" x2="20" y2="18" stroke="{c}" stroke-width="1.9" stroke-linecap="round"/><circle cx="10.5" cy="18" r="2.2" fill="{c}"/>"#,
            c = color
        ),
        IconKind::Sparkles => format!(
            r#"<path d="M12 3L13.9 8.8L19.7 10.7L13.9 12.6L12 18.4L10.1 12.6L4.3 10.7L10.1 8.8Z" fill="none" stroke="{c}" stroke-width="1.85" stroke-linejoin="round"/><path d="M19 16L19.8 18.2L22 19L19.8 19.8L19 22L18.2 19.8L16 19L18.2 18.2Z" fill="{c}"/>"#,
            c = color
        ),
        IconKind::Layers => format!(
            r#"<polygon points="12,3 21,7.8 12,12.6 3,7.8" fill="none" stroke="{c}" stroke-width="1.9" stroke-linejoin="round"/><polyline points="3,12.5 12,17.2 21,12.5" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/><polyline points="3,16.8 12,21.5 21,16.8" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Info => format!(
            r#"<circle cx="12" cy="12" r="9" fill="none" stroke="{c}" stroke-width="1.9"/><line x1="12" y1="11" x2="12" y2="16.2" stroke="{c}" stroke-width="2" stroke-linecap="round"/><circle cx="12" cy="7.8" r="1.15" fill="{c}"/>"#,
            c = color
        ),
        IconKind::Close => format!(
            r#"<line x1="6.5" y1="6.5" x2="17.5" y2="17.5" stroke="{c}" stroke-width="2" stroke-linecap="round"/><line x1="17.5" y1="6.5" x2="6.5" y2="17.5" stroke="{c}" stroke-width="2" stroke-linecap="round"/>"#,
            c = color
        ),
        IconKind::Minimize => format!(
            r#"<line x1="6" y1="12.5" x2="18" y2="12.5" stroke="{c}" stroke-width="2" stroke-linecap="round"/>"#,
            c = color
        ),
        IconKind::Reset => format!(
            r#"<path d="M4.5 12a7.5 7.5 0 1 0 2.1-5.2L4.5 8.9" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/><polyline points="4.5,4.2 4.5,8.9 9.2,8.9" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Check => format!(
            r#"<polyline points="5.5,12.5 10,17 18.8,7.5" fill="none" stroke="{c}" stroke-width="2.3" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Cpu => format!(
            r#"<rect x="6" y="6" width="12" height="12" rx="2.2" fill="none" stroke="{c}" stroke-width="1.85"/><rect x="9.5" y="9.5" width="5" height="5" rx="0.8" fill="{c}"/><line x1="9" y1="3" x2="9" y2="6" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="15" y1="3" x2="15" y2="6" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="9" y1="18" x2="9" y2="21" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="15" y1="18" x2="15" y2="21" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="3" y1="9" x2="6" y2="9" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="3" y1="15" x2="6" y2="15" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="18" y1="9" x2="21" y2="9" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/><line x1="18" y1="15" x2="21" y2="15" stroke="{c}" stroke-width="1.8" stroke-linecap="round"/>"#,
            c = color
        ),
        IconKind::Clock => format!(
            r#"<circle cx="12" cy="12" r="8.8" fill="none" stroke="{c}" stroke-width="1.9"/><polyline points="12,7.2 12,12 15.6,14.2" fill="none" stroke="{c}" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Folder => format!(
            r#"<path d="M3.5 7.5A2 2 0 0 1 5.5 5.5H9.6L11.5 7.6H18.5A2 2 0 0 1 20.5 9.6V17A2 2 0 0 1 18.5 19H5.5A2 2 0 0 1 3.5 17Z" fill="none" stroke="{c}" stroke-width="1.9" stroke-linejoin="round"/>"#,
            c = color
        ),
        IconKind::Eye => format!(
            r#"<path d="M2.5 12C4.6 7.8 8 5.8 12 5.8C16 5.8 19.4 7.8 21.5 12C19.4 16.2 16 18.2 12 18.2C8 18.2 4.6 16.2 2.5 12Z" fill="none" stroke="{c}" stroke-width="1.9" stroke-linejoin="round"/><circle cx="12" cy="12" r="2.8" fill="none" stroke="{c}" stroke-width="1.9"/>"#,
            c = color
        ),
        // Brand 用了 r##"..."## 而不是 r#"..."#：因为路径里本身含有 "#141417"
        // 这样的颜色串，内含的 `"#` 会提前终止 r#"..."# 原始字符串。
        IconKind::Brand => format!(
            r##"<rect x="2" y="7" width="20" height="10" rx="5" fill="{c}"/><circle cx="6.8" cy="12" r="1.8" fill="#141417"/><rect x="13.8" y="10.4" width="1.5" height="3.2" rx="0.75" fill="#141417"/><rect x="16.2" y="9.4" width="1.5" height="5.2" rx="0.75" fill="#141417"/><rect x="18.6" y="10.8" width="1.5" height="2.4" rx="0.75" fill="#141417"/>"##,
            c = color
        ),
        IconKind::ChevronDown => format!(
            r#"<polyline points="6,9 12,15 18,9" fill="none" stroke="{c}" stroke-width="2.1" stroke-linecap="round" stroke-linejoin="round"/>"#,
            c = color
        ),
    };
    // 统一套上 24×24 的 viewBox，保证所有图标共享同一坐标系，
    // 绘制端的缩放矩阵只需要一处计算。
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" width="24" height="24">{}</svg>"#,
        body
    )
}
