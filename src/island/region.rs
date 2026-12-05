//! 灵动岛窗口的「二值化」窗口区域（Win32 HRGN）构造。
//!
//! 架构位置：`island` 模块的最底层工具，被窗口创建/更新流程调用。上层用 Direct2D
//! 绘制带分数 alpha 的抗锯齿圆角胶囊，但窗口本体（HRGN）只接受整像素的保留/丢弃，
//! 因此本模块负责把「几何胶囊」翻译成 `ExtCreateRegion` 能吃的 `RGNDATA` 区域。
//!
//! 关键设计与坑：
//! - 所有边界先按 1/8 像素（`SUBPIXELS`）做定点量化并向外 floor/ceil。这样即使视觉
//!   只移动了不到一个量化单位，缓存命中时区域仍然是几何的超集，不会漏画边缘像素。
//! - 区域是「保留制」超集：凡是被圆角视觉触及的像素一律保留，分数透明度交给合成器
//!   （DWM）去混合，避免圆角处出现硬切锯齿。
//! - `RGNDATA` 的内存布局是「原生 `RGNDATAHEADER` 紧随其后一段排好序的 `RECT` 数组」。
//!   这里复用同一个 `Vec<RECT>`，在前部预留若干槽位承载头部，因此下面用编译期断言
//!   校验 `RGNDATAHEADER` 的大小恰好是 `RECT` 的整数倍且对齐要求不高于 `RECT`。
//! - 多处 `unsafe`：裸指针强转与 Win32 句柄所有权转移都依赖人工约定，改动时务必保持断言。
use std::mem::size_of;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Gdi::{ExtCreateRegion, HRGN, RDH_RECTANGLES, RGNDATAHEADER};

use super::renderer::Rect;
use super::side::{arc_inset, side_reach, Side};

/// 胶囊窗口区域的定点化描述（左/上/右/下/半径均以 1/8 像素为单位）。
///
/// 之所以不存浮点而是存定点整数：区域对象会被当作缓存键比较（需要 `Eq`），
/// 浮点无法可靠地实现相等/哈希语义；同时定点也保证了跨 DPI 的确定性。
///
/// A binary window region can only keep or discard whole pixels. Keep every pixel
/// touched by the rounded visual so the compositor can supply its fractional alpha.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PillRegion {
    /// 区域左边界（1/8 像素定点），已向外取整。
    left: i32,
    /// 区域上边界（1/8 像素定点），已向外取整。
    top: i32,
    /// 区域右边界（1/8 像素定点），已向外取整。
    right: i32,
    /// 区域下边界（1/8 像素定点），已向外取整。
    bottom: i32,
    /// 四角圆角半径（1/8 像素定点），已向外取整。
    radius: i32,
    /// 贴靠屏幕侧边的「反圆角」半径（1/8 像素定点）；0 表示没有侧边 fillet。
    side_fillet: i32,
    /// 贴靠哪一侧屏幕边缘；`None` 表示普通四角圆角胶囊（不贴边）。
    side: Option<Side>,
}

/// 每个逻辑像素细分的子像素数。取 8 是因为 1/8 已能覆盖常见的 1.25×/1.5× 分数 DPI。
const SUBPIXELS: f32 = 8.0;
/// `RGNDATAHEADER` 折算成多少个 `RECT` 宽度的槽位，用于在同一个 Vec 前部预留头部空间。
const HEADER_SLOTS: usize = size_of::<RGNDATAHEADER>() / size_of::<RECT>();
/// 编译期断言：头部大小必须正好是 `RECT` 的整数倍，否则「头部 + RECT 数组」连续布局不成立。
const _: () = assert!(HEADER_SLOTS * size_of::<RECT>() == size_of::<RGNDATAHEADER>());
/// 编译期断言：`RECT` 的对齐不得低于头部，否则把头部写进 `Vec<RECT>` 起始处可能未按头部对齐。
const _: () = assert!(std::mem::align_of::<RECT>() >= std::mem::align_of::<RGNDATAHEADER>());

impl PillRegion {
    /// 由胶囊矩形与圆角半径构造区域描述（尚未处理贴边侧）。
    ///
    /// - `pill`：DIP 空间的胶囊外接矩形。
    /// - `radius`：圆角半径（DIP）。
    /// - `edge_padding`：额外安全边距（DIP），用于覆盖抗锯齿溢出的半透明像素。
    ///
    /// 注意：所有边界在这里已经被乘以 `SUBPIXELS` 并向外取整，
    /// 因此后续任何计算都必须回到「定点整数」的语义上，不要再直接当像素用。
    pub(super) fn new(pill: Rect, radius: f32, edge_padding: f32) -> Self {
        // Round the envelope outward, including its corner curvature, so cache hits
        // remain safe when the visual moves by less than one quantization unit.
        // 中文：向外取整（左/上 floor，右/下 ceil），保证区域始终是几何的保守超集。
        Self {
            left: ((pill.x - edge_padding) * SUBPIXELS).floor() as i32,
            top: ((pill.y - edge_padding) * SUBPIXELS).floor() as i32,
            right: ((pill.x + pill.w + edge_padding) * SUBPIXELS).ceil() as i32,
            bottom: ((pill.y + pill.h + edge_padding) * SUBPIXELS).ceil() as i32,
            radius: ((radius + edge_padding) * SUBPIXELS).floor() as i32,
            side_fillet: 0,
            side: None,
        }
    }

    /// 标记区域贴靠屏幕某一侧，并把该侧边界吸附到精确的接缝像素（`seam_px`）。
    ///
    /// - `side`：贴靠方向，决定哪条边被吸附。
    /// - `fillet`：反圆角半径（DIP），贴边侧用凹弧与屏幕边缘平滑衔接。
    /// - `seam_px`：接缝所在的整数像素坐标；先 `round` 再量化，避免接缝落在半像素上
    ///   导致相邻区域之间出现一像素的缝隙或重叠。
    pub(super) fn with_side(mut self, side: Side, fillet: f32, seam_px: f32) -> Self {
        self.side = Some(side);
        self.side_fillet = (fillet * SUBPIXELS).ceil() as i32;
        let seam = (seam_px.round() * SUBPIXELS) as i32;
        match side {
            Side::Left => self.left = seam,
            Side::Right => self.right = seam,
        }
        self
    }

    /// 把区域描述栅格化为 `RGNDATA` 并交给 `ExtCreateRegion` 创建 `HRGN`。
    ///
    /// - `data`：可复用的 `Vec<RECT>` 缓冲区，函数内部会先 `clear` 再填充，
    ///   调用方可以长期持有一个实例以避免逐帧分配。
    ///
    /// 返回的 `HRGN` 由调用方负责 `DeleteObject`；若创建失败返回无效句柄。
    ///
    /// 实现要点：逐扫描行求出该行被圆角形状覆盖的水平区间 `[x0, x1)`，
    /// 再合并上下相邻且区间相同的行（矩形带合并），减少 `RECT` 数量。
    pub(super) fn create(self, data: &mut Vec<RECT>) -> HRGN {
        let left = self.left as f32 / SUBPIXELS;
        let top = self.top as f32 / SUBPIXELS;
        let right = self.right as f32 / SUBPIXELS;
        let bottom = self.bottom as f32 / SUBPIXELS;
        // 半径不能超过短边的一半，否则圆弧会相互穿透产生非法几何。
        let radius = (self.radius as f32 / SUBPIXELS)
            .min((right - left) * 0.5)
            .min((bottom - top) * 0.5);
        let fillet = self.side_fillet as f32 / SUBPIXELS;
        // 贴边 fillet 会让形状向上/下各溢出 `fillet`，因此扫描行范围要相应外扩。
        let first_row = ((top - fillet).floor() as i32).max(0);
        let last_row = (bottom + fillet).ceil() as i32;
        data.clear();
        // 前 HEADER_SLOTS 个 RECT 槽位用于稍后写入 RGNDATAHEADER，先占位。
        data.resize(HEADER_SLOTS, RECT::default());

        for y in first_row..last_row {
            // Use the point in this pixel row closest to the straight part of the
            // pill. The resulting span covers the entire area the curve can touch.
            // 中文：把整行 [y0, y1) 作为输入求「最近直边」的收敛点，得到该行最宽覆盖区间；
            // 这样单行只产出一个 RECT，既保守（不漏像素）又不会把行切得过碎。
            let y0 = y as f32 - top;
            let y1 = y0 + 1.0;
            let (x0, x1) = if let Some(side) = self.side {
                // 贴边模式：只有一侧是圆角，另一侧被接缝裁成直线，用 side_reach 求该行伸入深度。
                let reach = side_reach(right - left, bottom - top, radius, fillet, y0, y1);
                match side {
                    Side::Left => (left, left + reach),
                    Side::Right => (right - reach, right),
                }
            } else {
                // 普通模式：上下两条圆角带用 arc_inset 求水平内缩量，中间带内缩为 0。
                let distance = (radius - y1).max(y0 - (bottom - top - radius)).max(0.0);
                let inset = arc_inset(radius, distance);
                (left + inset, right - inset)
            };
            let x0 = (x0.floor() as i32).max(0);
            let x1 = x1.ceil() as i32;
            if x1 <= x0 {
                continue;
            }
            // 矩形带合并：若与上一行的水平区间完全一致且紧邻，直接向下延长而非新增 RECT。
            if data.len() > HEADER_SLOTS {
                let previous = data.last_mut().unwrap();
                if previous.left == x0 && previous.right == x1 && previous.bottom == y {
                    previous.bottom = y + 1;
                    continue;
                }
            }
            data.push(RECT {
                left: x0,
                top: y,
                right: x1,
                bottom: y + 1,
            });
        }

        let count = data.len() - HEADER_SLOTS;
        // 头部需要描述实际矩形数量、总字节数与整体包围盒。
        let header = RGNDATAHEADER {
            dwSize: size_of::<RGNDATAHEADER>() as u32,
            iType: RDH_RECTANGLES,
            nCount: count as u32,
            nRgnSize: (count * size_of::<RECT>()) as u32,
            rcBound: RECT {
                left: (left.floor() as i32).max(0),
                top: first_row,
                right: right.ceil() as i32,
                bottom: last_row,
            },
        };
        // RGNDATA requires the native header followed immediately by sorted RECTs.
        // 中文：Win32 要求头部紧邻矩形数组且矩形需「从上到下、从左到右」有序；
        // 上面的逐行生成天然满足该顺序，这里只负责把头部原地覆盖到预留槽位上。
        unsafe {
            data.as_mut_ptr().cast::<RGNDATAHEADER>().write(header);
            ExtCreateRegion(
                None,
                (data.len() * size_of::<RECT>()) as u32,
                data.as_ptr().cast(),
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::island::side::{compact_height, MINI_RADIUS, MINI_SIZE, SEAM_FILLET};
    use windows::Win32::Graphics::Gdi::{DeleteObject, PtInRegion};

    /// 验证在 1.25×～2.5× 分数 DPI 下，贴边反圆角的抗锯齿像素被区域完整覆盖，
    /// 同时远离接缝的像素不会被误纳入（否则会吃掉桌面画布）。
    #[test]
    fn side_regions_cover_antialiased_fillet_pixels_at_fractional_dpi() {
        let mut buffer = Vec::new();
        for scale in [1.0, 1.25, 1.5, 1.75, 2.5] {
            for side in [Side::Left, Side::Right] {
                let edge = (508.0_f32 * scale).round() as i32;
                let w = MINI_SIZE * scale;
                let pill = Rect {
                    x: if side == Side::Left {
                        0.0
                    } else {
                        edge as f32 - w
                    },
                    y: 38.37 * scale,
                    w,
                    h: compact_height(true) * scale,
                };
                let seam = if side == Side::Left { 0 } else { edge };
                let region = PillRegion::new(pill, MINI_RADIUS * scale, 0.0)
                    .with_side(side, SEAM_FILLET * scale, seam as f32)
                    .create(&mut buffer);
                assert!(!region.is_invalid());
                let seam_x = if side == Side::Left { 0 } else { edge - 1 };
                let away_x = if side == Side::Left { 10 } else { edge - 11 };
                unsafe {
                    // fillet 上下溢出范围内的接缝像素必须命中（否则边缘会被硬切）。
                    for y in [pill.y - 1.25 * scale, pill.y + pill.h + 1.25 * scale] {
                        assert!(PtInRegion(region, seam_x, y.floor() as i32).as_bool());
                        assert!(!PtInRegion(region, away_x, y.floor() as i32).as_bool());
                    }
                    // 溢出范围之外的接缝像素必须不命中，避免区域向上/下无限蔓延。
                    assert!(!PtInRegion(
                        region,
                        seam_x,
                        (pill.y - (SEAM_FILLET + 1.0) * scale - 1.0).floor() as i32
                    )
                    .as_bool());
                    assert!(!PtInRegion(
                        region,
                        if seam == 0 { -1 } else { seam },
                        pill.y as i32 + 8
                    )
                    .as_bool());
                    let _ = DeleteObject(region);
                }
            }
        }
    }

    /// 验证普通四角圆角胶囊：既不吞掉画布像素，也不漏掉任何与圆角相交的部分像素。
    /// 这里用独立实现的浮点几何（像素方格到圆心的最近点）作为对照标准。
    #[test]
    fn region_keeps_partial_corner_pixels_without_capturing_the_canvas() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0, 2.25, 2.5, 3.0, 4.0] {
            for offset in [0.03, 0.49, 0.91] {
                for (w, h, r) in [
                    (72.0, 25.0, 12.5),
                    (150.0, 28.0, 14.0),
                    (326.0, 142.0, 28.0),
                ] {
                    let pill = Rect {
                        x: 61.0 + offset,
                        y: 11.0 + offset,
                        w: w * scale,
                        h: h * scale,
                    };
                    let radius = r * scale;
                    for padding in [0.0, 0.5] {
                        let region = PillRegion::new(pill, radius, padding).create(&mut Vec::new());
                        assert!(!region.is_invalid());
                        unsafe {
                            // 胶囊外部（左侧画布、左上角）必须不命中；中心必须命中。
                            assert!(!PtInRegion(region, 10, pill.y as i32).as_bool());
                            assert!(!PtInRegion(region, pill.x as i32, pill.y as i32).as_bool());
                            assert!(PtInRegion(
                                region,
                                (pill.x + pill.w * 0.5) as i32,
                                (pill.y + pill.h * 0.5) as i32
                            )
                            .as_bool());
                        }
                        let corners = [
                            (pill.x, pill.y),
                            (pill.x + pill.w - radius, pill.y),
                            (pill.x, pill.y + pill.h - radius),
                            (pill.x + pill.w - radius, pill.y + pill.h - radius),
                        ];
                        let center_x = f64::from(pill.x) + f64::from(pill.w) * 0.5;
                        let center_y = f64::from(pill.y) + f64::from(pill.h) * 0.5;
                        let inner_w = (f64::from(pill.w) * 0.5 - f64::from(radius)).max(0.0);
                        let inner_h = (f64::from(pill.h) * 0.5 - f64::from(radius)).max(0.0);
                        for (x, y) in corners {
                            for py in y.floor() as i32..(y + radius).ceil() as i32 {
                                for px in x.floor() as i32..(x + radius).ceil() as i32 {
                                    // Independent geometric check: the closest point on the
                                    // pixel square to the center of this corner's circle.
                                    // 中文：先求该角圆心（把像素中心夹到内矩形），再求像素方格到圆心的
                                    // 最近点，据此判断该像素是否与圆角区域相交——只要相交就必须被保留。
                                    let cx = (f64::from(px) + 0.5)
                                        .clamp(center_x - inner_w, center_x + inner_w);
                                    let cy = (f64::from(py) + 0.5)
                                        .clamp(center_y - inner_h, center_y + inner_h);
                                    let nearest_x = cx.clamp(f64::from(px), f64::from(px + 1));
                                    let nearest_y = cy.clamp(f64::from(py), f64::from(py + 1));
                                    if (nearest_x - cx).powi(2) + (nearest_y - cy).powi(2)
                                        < f64::from(radius).powi(2)
                                    {
                                        assert!(
                                            unsafe { PtInRegion(region, px, py).as_bool() },
                                            "pixel ({px}, {py}) at {scale}× [{w}, {h}, {r}], offset {offset}, padding {padding}",
                                        );
                                    }
                                }
                            }
                        }
                        unsafe {
                            let _ = DeleteObject(region);
                        }
                    }
                }
            }
        }
    }
}
