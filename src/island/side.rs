//! 灵动岛「贴边/常规」圆角形状的几何与命中测试工具。
//!
//! 架构位置：被 `island::region`（栅格化成 HRGN）与 `island::renderer`（Direct2D 描边/填充）
//! 共同依赖，是两者共享的唯一几何真源，避免「画出来的形状」和「可点击区域」不一致。
//!
//! 关键设计与坑：
//! - 坐标系不是屏幕坐标，而是「以胶囊为原点」的局部单位空间：`u` 从接缝向身体内部增长，
//!   `v` 从顶边向下增长。右侧靠 `u -> w - u` 镜像，所以同一套圆弧代码能画左右两种朝向。
//! - 贴边侧用**凹**圆弧（concave fillet）把胶囊与屏幕边缘柔和连接；`SEAM_FILLET` 就是这段
//!   凹弧的半径，形状因此在竖直方向比矩形多出 `±SEAM_FILLET`，`bounds()` 必须同步外扩。
//! - 接缝那条边故意用 `D2D1_PATH_SEGMENT_FORCE_UNSTROKED` 排除在描边之外，
//!   但填充仍略微越过窗口边缘 `-2.0`，用于让抗锯齿有可采样的余量。
use windows::core::Result;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, D2D1_PATH_SEGMENT_FORCE_UNSTROKED,
    D2D_POINT_2F, D2D_SIZE_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Factory, ID2D1Geometry, D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_SMALL,
    D2D1_SWEEP_DIRECTION_CLOCKWISE, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
};

use super::renderer::Rect;
use crate::config::IslandPosition;

/// 紧凑态胶囊的边长（正方形），等于上层动画使用的水平单位长度。
pub(super) const MINI_SIZE: f32 = super::COMPACT_PILL_H;
/// 紧凑态带频谱时的胶囊高度（两倍边长）。
pub(super) const MINI_MEDIA_H: f32 = MINI_SIZE * 2.0;
/// 紧凑态胶囊的四角圆角半径。
pub(super) const MINI_RADIUS: f32 = 8.0;
/// 紧凑态空白展开时的宽度（只有文字/图标、没有内容块时的最小宽度）。
pub(super) const MINI_BLANK_EXPANDED_W: f32 = 56.0;
/// 贴边形状的离屏画布宽度，需足够容纳胶囊本体加上凹弧外溢。
pub(super) const SIDE_CANVAS_W: f32 = 460.0;
/// 贴边形状的离屏画布高度，同样为凹弧外溢预留空间。
pub(super) const SIDE_CANVAS_H: f32 = 96.0;
/// 贴边侧凹弧半径：决定胶囊与屏幕边缘过渡的柔和程度，也是竖直方向溢出量的来源。
pub(super) const SEAM_FILLET: f32 = 4.0;

/// 返回紧凑态胶囊高度：带频谱时更高，否则为正方形边长。
///
/// - `show_spectrum`：是否显示音频频谱（频谱需要额外的垂直空间）。
pub(super) fn compact_height(show_spectrum: bool) -> f32 {
    if show_spectrum {
        MINI_MEDIA_H
    } else {
        MINI_SIZE
    }
}

/// 胶囊贴靠屏幕的哪一侧；只有左右两种，其余位置（居中/悬浮）走普通四角圆角分支。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Side {
    /// 贴靠屏幕左边缘，接缝在 `x = 0` 一侧。
    Left,
    /// 贴靠屏幕右边缘，接缝在右边界一侧。
    Right,
}

impl Side {
    /// 把配置里的窗口位置映射成贴边方向。
    ///
    /// 返回 `None` 表示该位置不是贴边模式（例如居中或自由悬浮），
    /// 调用方应走普通四角圆角胶囊的绘制路径。
    pub(super) fn from_position(position: IslandPosition) -> Option<Self> {
        match position {
            IslandPosition::Left => Some(Self::Left),
            IslandPosition::Right => Some(Self::Right),
            _ => None,
        }
    }
}

/// 贴边胶囊的绘制参数：矩形、圆角半径与朝向。
///
/// 注意 `rect` 描述的是**不含凹弧溢出**的本体矩形；
/// 需要完整覆盖范围时请调用 [`SideShape::bounds`]。
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SideShape {
    /// 本体矩形（屏幕/DIP 坐标），不含上下凹弧溢出部分。
    pub rect: Rect,
    /// 三个外露角的圆角半径（接缝那一侧不用它）。
    pub radius: f32,
    /// 贴靠方向，决定镜像与圆弧扫掠方向。
    pub side: Side,
}

impl SideShape {
    /// 返回包含上下凹弧溢出在内的完整包围盒（供清屏/画布尺寸计算使用）。
    ///
    /// 凹弧让形状在竖直方向各多出 `SEAM_FILLET`，若只用 `rect` 会导致边缘被裁掉。
    pub(super) fn bounds(self) -> Rect {
        Rect {
            y: self.rect.y - SEAM_FILLET,
            h: self.rect.h + 2.0 * SEAM_FILLET,
            ..self.rect
        }
    }

    /// 构建贴边胶囊的 Direct2D 路径几何（填充 + 描边共用）。
    ///
    /// 路径顺序：从接缝上方凹弧起点开始 → 上边 → 右上圆角 → 右边 → 右下圆角
    /// → 下边 → 接缝下方凹弧 → 越过窗口边缘闭合。
    ///
    /// 注意：接缝侧的两段凹弧是**反向弯曲**的，因此 `convex` 标志要按朝向取反，
    /// 否则左右两种贴边方向会画成镜像错误的形状。
    pub(super) fn geometry(self, factory: &ID2D1Factory) -> Result<ID2D1Geometry> {
        let Rect { x, y, w, h } = self.rect;
        // 局部单位坐标 (u, v) 映射到屏幕坐标：右侧镜像 u，保证同一段代码适配左右贴边。
        let point = |u: f32, v: f32| D2D_POINT_2F {
            x: x + if self.side == Side::Left { u } else { w - u },
            y: y + v,
        };
        let f = SEAM_FILLET;
        // 圆角半径同时受宽度（要给凹弧留位置）和半高限制，避免圆弧互相穿透。
        let r = self.radius.min(w - f).min(h * 0.5);
        unsafe {
            let path = factory.CreatePathGeometry()?;
            let sink = path.Open()?;
            // `convex` 表示该段弧相对身体是凸还是凹；凹弧（接缝处）需要反向扫掠。
            let arc = |u, v, radius, convex| {
                sink.AddArc(&D2D1_ARC_SEGMENT {
                    point: point(u, v),
                    size: D2D_SIZE_F {
                        width: radius,
                        height: radius,
                    },
                    rotationAngle: 0.0,
                    // 左侧贴边时「凸」用顺时针，右侧贴边时整体镜像，扫掠方向需取反。
                    sweepDirection: if convex == (self.side == Side::Left) {
                        D2D1_SWEEP_DIRECTION_CLOCKWISE
                    } else {
                        D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE
                    },
                    arcSize: D2D1_ARC_SIZE_SMALL,
                });
            };
            // 起笔点在接缝上方一个 fillet 处，先画上半段凹弧接入上边。
            sink.BeginFigure(point(0.0, -f), D2D1_FIGURE_BEGIN_FILLED);
            arc(f, 0.0, f, false);
            sink.AddLine(point(w - r, 0.0));
            arc(w, r, r, true);
            sink.AddLine(point(w, h - r));
            arc(w - r, h, r, true);
            sink.AddLine(point(f, h));
            arc(0.0, h + f, f, false);
            // Close the fill beyond the window edge. Only the seven exposed
            // segments participate in the acrylic stroke.
            // 中文：接缝边强制不描边——它贴着屏幕边缘，画出来会形成一条突兀的亮线；
            // 但填充仍需越过边缘 2 DIP，让抗锯齿在窗口外也有采样覆盖，避免出现半透明缝。
            sink.SetSegmentFlags(D2D1_PATH_SEGMENT_FORCE_UNSTROKED);
            sink.AddLine(point(-2.0, h + f));
            sink.AddLine(point(-2.0, -f));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            Ok(path.into())
        }
    }

    /// 判断点 `(x, y)` 是否落在贴边形状内（用于鼠标命中测试）。
    ///
    /// - `padding`：命中容差，正值向形状外扩张，便于小尺寸目标更容易被点中。
    ///
    /// 实现上与 [`side_reach`] 保持同一套保守估计，保证「看起来可点」和「实际可点」一致。
    pub(super) fn contains(self, x: f32, y: f32, padding: f32) -> bool {
        let Rect {
            x: left,
            y: top,
            w,
            h,
        } = self.rect;
        // u 为「到接缝的距离」，左右贴边统一成正向度量，便于共用判断逻辑。
        let u = match self.side {
            Side::Left => x - left,
            Side::Right => left + w - x,
        };
        let v = y - top;
        // 竖直方向先做粗筛：超出凹弧溢出 + 容差的部分必然不在形状内。
        if v < -SEAM_FILLET - padding || v > h + SEAM_FILLET + padding {
            return false;
        }
        let reach = side_reach(w, h, self.radius, SEAM_FILLET, v - padding, v + padding);
        u >= 0.0 && u <= reach + padding
    }
}

/// Conservative horizontal reach over one pixel row, measured from the seam.
/// The concave fillets flare toward the seam as they approach their outer tips.
/// 中文：给定一行 `[y0, y1)`，返回该行从接缝向内的水平跨度上界。
/// 凹弧越接近其外端越向接缝方向外扩，因此两端要单独按 `f` 半径估算，取各分支上界以保证保守。
pub(super) fn side_reach(w: f32, h: f32, r: f32, f: f32, y0: f32, y1: f32) -> f32 {
    if y1 <= 0.0 || y0 >= h {
        // 已经跑出本体矩形的行：完全落在凹弧溢出区，跨度只由 `f` 那段弧决定。
        let distance = if y1 <= 0.0 { y1 + f } else { h + f - y0 };
        arc_inset(f, distance.clamp(0.0, f))
    } else {
        // 本体行：跨度 = 全宽减去上下圆角的内缩量（取最近的那条角弧）。
        let distance = (r - y1).max(y0 - (h - r)).max(0.0);
        w - arc_inset(r, distance.min(r))
    }
}

/// 圆角在该行处相对直边的水平内缩量：`r - sqrt(r² - d²)`。
///
/// - `radius`：圆角半径。
/// - `distance`：该行到圆角「起始直边」的垂直距离（已经被夹到 `[0, radius]` 之外时取 0）。
///
/// 注意 `max(0.0)` 是为了防止 `distance > radius` 时开方出现负数（浮点误差或调用方未夹紧时）。
pub(super) fn arc_inset(radius: f32, distance: f32) -> f32 {
    radius - (radius * radius - distance * distance).max(0.0).sqrt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Direct2D::{
        D2D1CreateFactory, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    };

    /// 校验高度选择逻辑与上层动画使用的水平单位保持一致。
    #[test]
    fn compact_height_uses_the_horizontal_island_unit() {
        assert_eq!(MINI_SIZE, super::super::COMPACT_PILL_H);
        assert_eq!(compact_height(true), MINI_MEDIA_H);
        assert_eq!(compact_height(false), MINI_SIZE);
    }

    /// 校验左右两种贴边方向下，路径填充与命中测试都能正确跟随上下两段反向凹弧，
    /// 并确认接缝边不会被描边（否则屏幕边缘会出现亮线）。
    #[test]
    fn mirrored_paths_and_hit_testing_follow_both_reverse_fillets() {
        let factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap() };
        for side in [Side::Left, Side::Right] {
            for (w, h, radius) in [
                (MINI_SIZE, MINI_SIZE, MINI_RADIUS),
                (MINI_SIZE, compact_height(true), MINI_RADIUS),
                (600.0, MINI_MEDIA_H, MINI_SIZE * 0.5),
            ] {
                let shape = SideShape {
                    rect: Rect {
                        x: 2.0,
                        y: 17.25,
                        w,
                        h,
                    },
                    radius,
                    side,
                };
                let geometry = shape.geometry(&factory).unwrap();
                let x_at = |u| shape.rect.x + if side == Side::Left { u } else { w - u };
                // 每组 (u, v) 采样点覆盖：凹弧溢出区内外、接缝附近、三个圆角外侧。
                for (u, v, expected) in [
                    (0.2, -SEAM_FILLET * 0.5, true),
                    (1.5, -SEAM_FILLET * 0.5, false),
                    (0.2, h + SEAM_FILLET * 0.5, true),
                    (1.5, h + SEAM_FILLET * 0.5, false),
                    (0.5, h / 2.0, true),
                    (w - 1.0, 1.0, false),
                    (w - 0.5, h / 2.0, true),
                    (w - 1.0, h - 1.0, false),
                ] {
                    let point = D2D_POINT_2F {
                        x: x_at(u),
                        y: shape.rect.y + v,
                    };
                    assert_eq!(shape.contains(point.x, point.y, 0.0), expected);
                    // 手工命中测试必须与 D2D 真实几何填充结果完全一致。
                    assert_eq!(
                        unsafe {
                            geometry
                                .FillContainsPoint(point, None, 0.02)
                                .unwrap()
                                .as_bool()
                        },
                        expected,
                        "{side:?} {w}x{h} at {u},{v}"
                    );
                }
                // The visible border skips its closing edge, even though the
                // fill extends slightly beyond the physical seam for AA.
                // 中文：接缝侧闭合边不参与描边，即使填充为了抗锯齿越过了物理接缝。
                let seam = D2D_POINT_2F {
                    x: x_at(-2.0),
                    y: shape.rect.y + h * 0.5,
                };
                assert!(!unsafe {
                    geometry
                        .StrokeContainsPoint(seam, 2.5, None, None, 0.02)
                        .unwrap()
                        .as_bool()
                });
            }
        }
    }
}
