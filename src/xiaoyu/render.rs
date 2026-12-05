//! 小语（桌面宠物）的 Direct2D 矢量渲染器。
//!
//! 职责：把 `motion` 产出的 [`XiaoyuFrame`]（骨骼变换 + 表情 + 时间参数）
//! 画成一帧可直接提交到交换链的 D2D 内容。全部绘制用路径填充完成，
//! 不依赖位图资源，因此任意 DPI 下都清晰，且单帧零分配。
//!
//! 在渲染管线中的位置：位于 `gfx` 的前景层，画在桌面背景合成（`gfx::backdrop`）
//! 之上、歌词与其它 UI 之下；调用方先把 D2D 设备上下文清成透明，
//! 再调用 [`XiaoyuRenderer::draw`]，之后由上层统一 `EndDraw` / `Present`。
//!
//! 关键设计与坑：
//!   1. 几何缓存（[`CachedXiaoyuGeos`]）在首次绘制时构建，之后只复用不重建；
//!      呼吸/漂浮等动画只改变换矩阵，不重生成路径，避免每帧产生 GPU 顶点缓冲。
//!   2. 眼睛、腮红、眉毛等圆头线段用 `FillRoundedRectangle`（解析胶囊）代替
//!      `DrawLine` + 圆头笔刷：后者会让驱动为每种线宽建一个描边池，
//!      本项目一帧内有十几种线宽，实测会造成明显的着色器编译抖动。
//!   3. 所有子绘制函数都在「父变换 × 局部变换」下工作，返回前必须把变换还原，
//!      否则后续绘制会叠加错误矩阵——这是本文件最容易出错的地方。
//!   4. 颜色按 `is_dark` 分两套（深色/浅色主题），透明度统一乘 `alpha`，
//!      淡入淡出由上层控制，渲染器本身不做动画计时。
use windows::Foundation::Numerics::Matrix3x2;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_BEZIER_SEGMENT, D2D1_COLOR_F, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW,
    D2D1_FIGURE_END_CLOSED, D2D1_FIGURE_END_OPEN, D2D_POINT_2F, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1DeviceContext5, ID2D1Factory, ID2D1PathGeometry, ID2D1SolidColorBrush, ID2D1StrokeStyle,
    D2D1_CAP_STYLE_ROUND, D2D1_ELLIPSE, D2D1_LINE_JOIN_ROUND, D2D1_ROUNDED_RECT,
    D2D1_STROKE_STYLE_PROPERTIES,
};

use crate::gfx::rgba;
use crate::xiaoyu::expression::{AccentVfx, Expression};
use crate::xiaoyu::motion::XiaoyuFrame;
use crate::xiaoyu::rig::{
    Affine2D, EYE_HALF_H, EYE_HALF_W, EYE_REST_X, EYE_REST_Y, HAND_RADIUS_X, HAND_RADIUS_Y,
};

/// Lazily-initialized, zero-per-frame-allocation Direct2D 1.3 vector path cache.
/// Uses Direct2D's shared internal vertex buffer instead of 11 separate WDDM-aligned
/// `GeometryRealization` GPU buffers, and replaces all runtime `DrawLine`/`DrawEllipse`
/// calls with analytic `FillRoundedRectangle`/`FillEllipse` capsules to avoid extra
/// driver stroke-widening pools.
///
/// 中文说明：一次性构建、长期复用的路径几何集合。所有坐标都在「角色本地空间」，
/// 单位约为角色高度的 1（身体从 y=-1.0 到 y=1.0），绘制时再乘以骨骼变换缩放到像素。
/// 字段与用途一一对应，见下方逐个说明。
struct CachedXiaoyuGeos {
    /// 身体轮廓（一条闭合的对称贝塞尔曲线，略呈水滴形）。
    body: ID2D1PathGeometry,
    /// 四角星闪光，用于「星星眼 / 开心」等强调效果。
    sparkle: ID2D1PathGeometry,
    /// 爱心，用于 `Expression::Love` 的悬浮特效。
    heart: ID2D1PathGeometry,
    /// 水滴（上尖下圆），同时用作汗滴与雨滴。
    drop: ID2D1PathGeometry,
    /// 小微笑弧线（开口曲线，靠圆头描边成形）。
    smile_small: ID2D1PathGeometry,
    /// 大微笑弧线，比 `smile_small` 更宽更弯。
    smile_wide: ID2D1PathGeometry,
    /// 皱眉/撇嘴弧线（曲率与微笑相反）。
    frown: ID2D1PathGeometry,
    /// 弯月形笑眼（`^ ^` 风格），用于开心、喜爱。
    arc_happy_eye: ID2D1PathGeometry,
    /// 弯月形睡眼（`︶ ︶`），用于困倦、打哈欠。
    arc_sleepy_eye: ID2D1PathGeometry,
    /// 十字青筋符号，用于生气强调。
    anger_vein: ID2D1PathGeometry,
    /// 问号，用于疑惑强调。
    question_mark: ID2D1PathGeometry,
    /// 全局复用的圆头/圆角描边样式，避免每个几何各自创建 stroke style。
    stroke_round: ID2D1StrokeStyle,
}

/// 小语渲染器：只持有一份几何缓存。
///
/// 该结构本身无状态机，帧间状态（表情、骨骼、时间）全部由调用方通过
/// [`XiaoyuFrame`] 传入，因此可以在任意线程/上下文中复用同一实例的缓存。
pub struct XiaoyuRenderer {
    /// 几何缓存；`None` 表示尚未构建或已被 [`XiaoyuRenderer::clear`] 释放。
    geos: Option<CachedXiaoyuGeos>,
}

impl XiaoyuRenderer {
    /// 创建一个尚未构建几何缓存的渲染器（首帧绘制时惰性构建）。
    pub fn new() -> Self {
        Self { geos: None }
    }

    /// Releases cached GPU path geometries immediately when Xiaoyu is dormant or hidden.
    ///
    /// 中文说明：小语长时间不出现（休眠、被隐藏）时调用，立刻释放 D2D 几何对象，
    /// 把显存还给系统。下次 `draw` 会自动重建，代价是一次首帧构建。
    pub fn clear(&mut self) {
        self.geos = None;
    }

    /// 惰性构建并返回几何缓存引用。
    ///
    /// 返回 `None` 表示本次构建失败（设备丢失、显存不足等）——
    /// 此时不缓存失败结果，下一帧会再试一次，避免一次瞬时失败导致永久黑屏。
    fn ensure_geos(&mut self, dc: &ID2D1DeviceContext5) -> Option<&CachedXiaoyuGeos> {
        if self.geos.is_none() {
            self.geos = build_cached_geos(dc).ok();
        }
        self.geos.as_ref()
    }

    /// Renders all 3 skeletal nodes (`LeftHand`, `RightHand`, `Body`), dynamic facial expression,
    /// and external accent VFX with zero per-frame allocations.
    ///
    /// 中文说明：绘制顺序严格为「手 → 身体 → 表情 → 外围特效」：
    /// 手画在身体下层，形成「手从身体后面伸出来」的层次；表情画在身体内部；
    /// 特效必须恢复到基础变换后再画，保证它跟随窗口而不是被身体矩阵拉伸。
    ///
    /// 参数：
    /// - `dc`：目标设备上下文，调用前应已绑定正确的目标位图。
    /// - `brush`：调用方提供的单色画刷，函数内会反复改色复用（不新建画刷）。
    /// - `frame`：本帧骨骼 + 表情 + 时间参数。
    /// - `is_dark`：是否深色主题，决定描边与五官的配色。
    /// - `alpha`：整体不透明度 0.0–1.0；≤0.01 时直接跳过绘制。
    ///
    /// 注意：进入时保存、退出时恢复 `dc` 的变换矩阵，保证不污染调用方状态。
    pub fn draw(
        &mut self,
        dc: &ID2D1DeviceContext5,
        brush: &ID2D1SolidColorBrush,
        frame: &XiaoyuFrame,
        is_dark: bool,
        alpha: f32,
    ) {
        if !frame.visible || alpha <= 0.01 {
            return;
        }
        // 首次调用会在这里同步构建几何（可能耗时数毫秒），之后走缓存引用。
        let Some(geos) = self.ensure_geos(dc) else {
            return;
        };

        // 配色统一在这里算好：所有子步骤只改画刷颜色，不再创建画刷对象。
        let body_fill = rgba(0.99, 0.99, 1.0, alpha);
        let light_outline = rgba(0.16, 0.17, 0.22, 0.34 * alpha);
        // 五官用近黑色，深色主题下略微更黑一点，保证与浅色身体的对比度。
        let feature_dark = if is_dark {
            rgba(0.075, 0.075, 0.095, 0.98 * alpha)
        } else {
            rgba(0.095, 0.095, 0.125, 0.98 * alpha)
        };
        let specular_white = rgba(1.0, 1.0, 1.0, 0.96 * alpha);
        let blush_pink = rgba(1.0, 0.56, 0.66, 0.52 * alpha);

        // SAFETY: 本函数内所有 D2D 调用都在同一设备上下文、同一线程，
        // 且 `prev` 矩阵在退出前会被还原；参数中的指针均为栈上有效数据。
        unsafe {
            // 备份调用方变换：本函数会在其基础上左乘骨骼变换，结束时必须还原。
            let mut prev = Matrix3x2::default();
            dc.GetTransform(&mut prev);

            // --- Node 1 & Node 2: Floating Left & Right Hands ---
            // 手部是实心椭圆；`hand_outline_ellipse` 比它大 0.048，
            // 只在浅色主题下先画一圈淡淡的描边，模拟柔和的边缘过渡。
            let hand_ellipse = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: 0.0, y: 0.0 },
                radiusX: HAND_RADIUS_X,
                radiusY: HAND_RADIUS_Y,
            };
            let hand_outline_ellipse = D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: 0.0, y: 0.0 },
                radiusX: HAND_RADIUS_X + 0.048,
                radiusY: HAND_RADIUS_Y + 0.048,
            };
            for hand_tf in [frame.rig.left_hand, frame.rig.right_hand] {
                // 骨骼变换左乘基础变换：局部坐标 -> 世界坐标。
                let m = to_d2d(hand_tf) * prev;
                dc.SetTransform(&m);
                if !is_dark {
                    brush.SetColor(&light_outline);
                    dc.FillEllipse(&hand_outline_ellipse, brush);
                }
                brush.SetColor(&body_fill);
                dc.FillEllipse(&hand_ellipse, brush);
            }

            // --- Node 0: Body Silhouette + Locked Facial Expression ---
            let body_m = to_d2d(frame.rig.body) * prev;
            // 浅色主题下先画 1.055 倍放大的同形轮廓作为描边垫底；
            // 深色主题靠背景对比，省掉这一次多边形的绘制。
            if !is_dark {
                let outline_scale = Matrix3x2 {
                    M11: 1.055,
                    M12: 0.0,
                    M21: 0.0,
                    M22: 1.055,
                    M31: 0.0,
                    M32: 0.0,
                };
                dc.SetTransform(&(outline_scale * body_m));
                brush.SetColor(&light_outline);
                dc.FillGeometry(&geos.body, brush, None);
            }
            dc.SetTransform(&body_m);
            brush.SetColor(&body_fill);
            dc.FillGeometry(&geos.body, brush, None);

            // 五官绘制依赖身体矩阵（随身体一起呼吸/漂浮），但不做 outline_scale 放大。
            draw_face(
                dc,
                brush,
                geos,
                &body_m,
                frame.expression,
                frame.eye_openness,
                frame.vfx_time,
                frame.rig.gaze,
                feature_dark,
                specular_white,
                blush_pink,
                body_fill,
            );

            // Restore base transform for external accent VFX (never distorts Xiaoyu's silhouette)
            // 中文：特效必须回到基础变换——若沿用身体矩阵，漂浮/呼吸会把特效一起拉伸变形。
            dc.SetTransform(&prev);
            draw_accent_vfx(dc, brush, geos, frame, is_dark, alpha, &prev);
            dc.SetTransform(&prev);
        }
    }
}

/// 绘制整张脸：腮红、眼睛、嘴，以及各表情的专属细节。
///
/// 参数：
/// - `body_m`：身体矩阵（局部坐标 -> 设备坐标），脸随身体一起运动。
/// - `expr`：当前表情枚举，决定分支。
/// - `eye_openness`：眼睛开合度，1.0 为全开；内部会夹到 0.08 防止闭眼时退化成零高度。
/// - `vfx_time`：动画时间（秒），只有打哈欠的嘴型和某些微动会用到。
/// - `gaze`：视线偏移 (-1..1, -1..1)，按固定系数映射成眼位偏移。
/// - `feature_dark` / `specular_white` / `blush_pink` / `body_fill`：预先算好的配色，
///   其中 `body_fill` 用于「挖空」眼睛高光（用身体色覆盖出缺口感）。
///
/// 注意：本函数全程工作在「身体局部坐标 + `body_m`」下，
/// 需要自己恢复变换的子函数内部会处理；函数本身不改最终变换。
#[allow(clippy::too_many_arguments)]
unsafe fn draw_face(
    dc: &ID2D1DeviceContext5,
    brush: &ID2D1SolidColorBrush,
    geos: &CachedXiaoyuGeos,
    body_m: &Matrix3x2,
    expr: Expression,
    eye_openness: f32,
    vfx_time: f32,
    gaze: (f32, f32),
    feature_dark: D2D1_COLOR_F,
    specular_white: D2D1_COLOR_F,
    blush_pink: D2D1_COLOR_F,
    body_fill: D2D1_COLOR_F,
) {
    // 视线偏移按 0.145 / 0.095 的系数映射：系数足够小，极端注视也不会让眼睛跑出脸。
    let gx = gaze.0 * 0.145;
    let gy = gaze.1 * 0.095;
    let lx = -EYE_REST_X + gx;
    let rx = EYE_REST_X + gx;
    let ey = EYE_REST_Y + gy;
    // 闭眼时保留 0.08 的高度，否则矩形高度为 0 会让 D2D 圆角退化、边缘出现锯齿。
    let open = eye_openness.clamp(0.08, 1.0);

    // 腮红画在最底层（眼睛之前），只对部分表情启用，避免每张脸都「红扑扑」。
    if expr.has_cheek_blush() {
        let blush_a = if matches!(expr, Expression::Shy | Expression::Love) {
            0.66
        } else {
            0.44
        };
        // 害羞/喜爱时腮红更浓（0.66），其余表情 0.44；
        // 除以 0.52 是把「设计基准 alpha」还原成倍率，见 `blush_pink` 的初值。
        brush.SetColor(&rgba(
            blush_pink.r,
            blush_pink.g,
            blush_pink.b,
            blush_pink.a * (blush_a / 0.52),
        ));
        // 两团横向椭圆，位置各向外偏移 0.20，落在眼睛外侧下方。
        for bx in [lx - 0.20, rx + 0.20] {
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: bx, y: ey + 0.30 },
                    radiusX: 0.135,
                    radiusY: 0.075,
                },
                brush,
            );
        }
    }

    // 五官统一先切到近黑色；需要额外高光的分支会临时改色再改回。
    brush.SetColor(&feature_dark);

    // 每个分支只做「画眼睛 + 画嘴 + 可选特效」三件事，
    // 坐标全部相对 `lx` / `rx` / `ey`，因此改表情不会影响整体位置。
    match expr {
        // 平静：两只等高的胶囊眼，没有嘴（呼吸动画靠身体矩阵体现）。
        Expression::Neutral => {
            draw_pill_eye(dc, brush, lx, ey, EYE_HALF_W, EYE_HALF_H * open);
            draw_pill_eye(dc, brush, rx, ey, EYE_HALF_W, EYE_HALF_H * open);
        }
        // 开心：眼睛略上移，配一条小微笑弧。
        Expression::Happy => {
            draw_pill_eye(dc, brush, lx, ey - 0.02, 0.125, 0.215 * open);
            draw_pill_eye(dc, brush, rx, ey - 0.02, 0.125, 0.215 * open);
            draw_geom_at(dc, brush, &geos.smile_small, &geos.stroke_round, body_m, gx, ey + 0.28, 1.0, 0.095);
        }
        // 大笑：眼睛更靠上、更扁，换用更宽的大微笑弧。
        Expression::BigSmile => {
            draw_pill_eye(dc, brush, lx, ey - 0.05, 0.125, 0.210 * open);
            draw_pill_eye(dc, brush, rx, ey - 0.05, 0.125, 0.210 * open);
            draw_geom_at(dc, brush, &geos.smile_wide, &geos.stroke_round, body_m, gx, ey + 0.25, 1.0, 0.10);
        }
        // 得意：半睁眼 + 用身体色矩形盖住眼睛上半部，形成「眼皮压下来」的观感；
        // 再画一条水平短线当眼睑，最后配小微笑。仅当眼睛足够张开时才做遮罩，
        // 否则遮罩会吞掉整只眼睛。
        Expression::Smug => {
            for ex in [lx, rx] {
                let h = 0.215 * open;
                draw_pill_eye(dc, brush, ex, ey + 0.03, 0.138, h);
                if open > 0.28 {
                    brush.SetColor(&body_fill);
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: ex - 0.16,
                            top: ey + 0.03 - h - 0.04,
                            right: ex + 0.16,
                            bottom: ey + 0.03 - h * 0.28,
                        },
                        brush,
                    );
                    brush.SetColor(&feature_dark);
                    draw_capsule_segment(
                        dc,
                        brush,
                        body_m,
                        ex - 0.155,
                        ey + 0.03 - h * 0.28,
                        ex + 0.155,
                        ey + 0.03 - h * 0.28,
                        0.065,
                    );
                }
            }
            draw_geom_at(dc, brush, &geos.smile_small, &geos.stroke_round, body_m, gx, ey + 0.30, 0.92, 0.09);
        }
        // 星星眼：大椭圆眼 + 两个白色高光点（一大一小，左上 + 右下），
        // 高光只在眼睛张开度足够时出现，闭眼时不会漏出白点。
        Expression::Sparkle => {
            for ex in [lx, rx] {
                let ry = 0.235 * open;
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: ex, y: ey },
                        radiusX: 0.175,
                        radiusY: ry,
                    },
                    brush,
                );
                if open > 0.42 {
                    brush.SetColor(&specular_white);
                    dc.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: ex - 0.055, y: ey - 0.065 * open },
                            radiusX: 0.058,
                            radiusY: 0.062 * open,
                        },
                        brush,
                    );
                    dc.FillEllipse(
                        &D2D1_ELLIPSE {
                            point: D2D_POINT_2F { x: ex + 0.058, y: ey + 0.065 * open },
                            radiusX: 0.026,
                            radiusY: 0.028 * open,
                        },
                        brush,
                    );
                    brush.SetColor(&feature_dark);
                }
            }
            draw_geom_at(dc, brush, &geos.smile_small, &geos.stroke_round, body_m, gx, ey + 0.31, 0.92, 0.09);
        }
        // 生气：眼睛压扁，两道斜线当皱眉（左右镜像），嘴用下弯的 `frown`。
        Expression::Angry => {
            for ex in [lx, rx] {
                draw_pill_eye(dc, brush, ex, ey + 0.04, 0.125, 0.175 * open);
            }
            draw_capsule_segment(dc, brush, body_m, lx - 0.16, ey - 0.22, lx + 0.15, ey - 0.10, 0.09);
            draw_capsule_segment(dc, brush, body_m, rx + 0.16, ey - 0.22, rx - 0.15, ey - 0.10, 0.09);
            draw_geom_at(dc, brush, &geos.frown, &geos.stroke_round, body_m, gx, ey + 0.33, 0.95, 0.09);
        }
        // 难过：同样用矩形挖空眼皮，但两条眉毛的倾斜方向相反（八字眉），
        // `idx` 用来区分左右眉毛的起止高度。
        Expression::Sad => {
            for (idx, ex) in [lx, rx].iter().enumerate() {
                let h = 0.20 * open;
                draw_pill_eye(dc, brush, *ex, ey + 0.05, 0.132, h);
                if open > 0.30 {
                    brush.SetColor(&body_fill);
                    dc.FillRectangle(
                        &D2D_RECT_F {
                            left: ex - 0.16,
                            top: ey + 0.05 - h - 0.04,
                            right: ex + 0.16,
                            bottom: ey + 0.05 - h * 0.22,
                        },
                        brush,
                    );
                    brush.SetColor(&feature_dark);
                    let (y0, y1) = if idx == 0 {
                        (ey - 0.04, ey - 0.12)
                    } else {
                        (ey - 0.12, ey - 0.04)
                    };
                    draw_capsule_segment(dc, brush, body_m, ex - 0.145, y0, ex + 0.145, y1, 0.07);
                }
            }
            draw_geom_at(dc, brush, &geos.frown, &geos.stroke_round, body_m, gx, ey + 0.34, 1.0, 0.09);
        }
        // 无语：三条几乎水平的细胶囊（两眼 + 一嘴），高度只有 0.048 / 0.043。
        Expression::Speechless => {
            for ex in [lx, rx] {
                draw_pill_eye(dc, brush, ex, ey + 0.01, 0.16, 0.048);
            }
            draw_pill_eye(dc, brush, gx, ey + 0.31, 0.13, 0.043);
        }
        // 惊讶：竖直大椭圆眼 + 小圆嘴（`O`），眼睛比脸还高，形成夸张效果。
        Expression::Surprised => {
            for ex in [lx, rx] {
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: ex, y: ey - 0.03 },
                        radiusX: 0.148,
                        radiusY: 0.245,
                    },
                    brush,
                );
            }
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: gx, y: ey + 0.32 },
                    radiusX: 0.085,
                    radiusY: 0.105,
                },
                brush,
            );
        }
        // 困倦：`︶ ︶` 睡眼弧线 + 一点小圆嘴，可配合 Zzz 特效。
        Expression::Sleepy => {
            draw_geom_at(dc, brush, &geos.arc_sleepy_eye, &geos.stroke_round, body_m, lx, ey + 0.04, 1.0, 0.095);
            draw_geom_at(dc, brush, &geos.arc_sleepy_eye, &geos.stroke_round, body_m, rx, ey + 0.04, 1.0, 0.095);
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: gx, y: ey + 0.32 },
                    radiusX: 0.052,
                    radiusY: 0.046,
                },
                brush,
            );
        }
        Expression::Yawn => {
            // Squeezed sleepy eyes (`︶ ︶`) + big organic opening/closing yawning `O` mouth
            draw_geom_at(dc, brush, &geos.arc_sleepy_eye, &geos.stroke_round, body_m, lx, ey + 0.02, 1.0, 0.095);
            draw_geom_at(dc, brush, &geos.arc_sleepy_eye, &geos.stroke_round, body_m, rx, ey + 0.02, 1.0, 0.095);
            let yawn_wave = (vfx_time * 1.35).sin().abs().powf(0.75);
            let mr_x = 0.075 + 0.095 * yawn_wave;
            let mr_y = 0.065 + 0.145 * yawn_wave;
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: gx, y: ey + 0.34 },
                    radiusX: mr_x,
                    radiusY: mr_y,
                },
                brush,
            );
            // Tiny subtle rosy sleep-blush
            brush.SetColor(&rgba(blush_pink.r, blush_pink.g, blush_pink.b, blush_pink.a * 0.72));
            for bx in [lx - 0.18, rx + 0.18] {
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: bx, y: ey + 0.25 },
                        radiusX: 0.115,
                        radiusY: 0.062,
                    },
                    brush,
                );
            }
            brush.SetColor(&feature_dark);
        }
        // 害羞：眼睛压低变窄，嘴角弧度收小（scale 0.85），显得怯生生。
        Expression::Shy => {
            draw_pill_eye(dc, brush, lx, ey + 0.01, 0.115, 0.175 * open);
            draw_pill_eye(dc, brush, rx, ey + 0.01, 0.115, 0.175 * open);
            draw_geom_at(dc, brush, &geos.smile_small, &geos.stroke_round, body_m, gx, ey + 0.29, 0.85, 0.085);
        }
        // 好奇：左眼小、右眼大且更高（不对称），小圆嘴偏右一点。
        Expression::Curious => {
            draw_pill_eye(dc, brush, lx, ey + 0.02, 0.118, 0.205 * open);
            draw_pill_eye(dc, brush, rx, ey - 0.03, 0.142, 0.265 * open);
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: gx + 0.03, y: ey + 0.32 },
                    radiusX: 0.055,
                    radiusY: 0.062,
                },
                brush,
            );
        }
        // 喜爱：`^ ^` 笑眼 + 微笑，配合粉色爱心特效（特效由 `draw_accent_vfx` 画）。
        Expression::Love => {
            draw_geom_at(dc, brush, &geos.arc_happy_eye, &geos.stroke_round, body_m, lx, ey + 0.04, 1.0, 0.10);
            draw_geom_at(dc, brush, &geos.arc_happy_eye, &geos.stroke_round, body_m, rx, ey + 0.04, 1.0, 0.10);
            draw_geom_at(dc, brush, &geos.smile_small, &geos.stroke_round, body_m, gx, ey + 0.29, 1.0, 0.095);
        }
        // 调皮：每只眼睛由两段胶囊折成 `>` / `<`，再配大微笑；
        // 四段线段分别覆盖左右眼的上下两笔，中间共享同一个转折点。
        Expression::Playful => {
            draw_capsule_segment(dc, brush, body_m, lx - 0.12, ey - 0.12, lx + 0.11, ey, 0.095);
            draw_capsule_segment(dc, brush, body_m, lx + 0.11, ey, lx - 0.12, ey + 0.12, 0.095);
            draw_capsule_segment(dc, brush, body_m, rx + 0.12, ey - 0.12, rx - 0.11, ey, 0.095);
            draw_capsule_segment(dc, brush, body_m, rx - 0.11, ey, rx + 0.12, ey + 0.12, 0.095);
            draw_geom_at(dc, brush, &geos.smile_wide, &geos.stroke_round, body_m, gx, ey + 0.25, 0.92, 0.095);
        }
    }
}

/// Draws an exact round-capped line segment using analytic `FillRoundedRectangle`.
///
/// 中文说明：把线段等价变换成一个水平放置的圆角矩形再填充，几何上完全等价于
/// 圆头笔刷描边，但只需一次三角形填充，不会触发驱动的描边扩展。
///
/// 参数：
/// - `parent_tf`：父变换（通常是身体矩阵），局部变换会左乘到它上面。
/// - `(x0, y0)`–`(x1, y1)`：线段两端点（局部坐标）。
/// - `thickness`：线段直径，圆角半径取其一半。
///
/// 注意：函数会改 `dc` 变换，返回前一定恢复到 `parent_tf`，调用方需保证
/// `parent_tf` 正是进入前的变换。
#[allow(clippy::too_many_arguments)]
#[inline]
unsafe fn draw_capsule_segment(
    dc: &ID2D1DeviceContext5,
    brush: &ID2D1SolidColorBrush,
    parent_tf: &Matrix3x2,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    thickness: f32,
) {
    let dx = x1 - x0;
    let dy = y1 - y0;
    let len = (dx * dx + dy * dy).sqrt();
    let r = thickness * 0.5;
    // 退化情形（两端点几乎重合）：直接画一个圆点，避免下面除以 len 得到 NaN。
    if len <= 1e-4 {
        dc.FillEllipse(
            &D2D1_ELLIPSE {
                point: D2D_POINT_2F { x: x0, y: y0 },
                radiusX: r,
                radiusY: r,
            },
            brush,
        );
        return;
    }
    // 单位方向向量 (c, s)；下面的矩阵把「水平矩形」旋转到线段方向。
    let c = dx / len;
    let s = dy / len;
    // 局部坐标原点取线段中点，矩形沿 x 轴对称展开。
    let mx = (x0 + x1) * 0.5;
    let my = (y0 + y1) * 0.5;
    // 半长要加上圆角半径：矩形两端各多出 r，才能等效圆头。
    let half_l = len * 0.5 + r;
    let local = Matrix3x2 {
        M11: c,
        M12: s,
        M21: -s,
        M22: c,
        M31: mx,
        M32: my,
    };
    dc.SetTransform(&(local * (*parent_tf)));
    dc.FillRoundedRectangle(
        &D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: -half_l,
                top: -r,
                right: half_l,
                bottom: r,
            },
            radiusX: r,
            radiusY: r,
        },
        brush,
    );
    // 恢复父变换，避免影响调用方后续绘制。
    dc.SetTransform(parent_tf);
}

/// 画一只「胶囊眼」：以 (cx, cy) 为中心、半宽 hw、半高 hh 的圆角矩形。
///
/// 参数：
/// - `hh` 会被抬到至少 0.036，保证闭眼时仍有一条细线而不是消失。
/// - 圆角半径取 `min(hw, hh)`：半高小于半宽时得到胶囊，否则得到圆角方形。
#[inline]
unsafe fn draw_pill_eye(
    dc: &ID2D1DeviceContext5,
    brush: &ID2D1SolidColorBrush,
    cx: f32,
    cy: f32,
    hw: f32,
    hh: f32,
) {
    let hh = hh.max(0.036);
    let r = hw.min(hh);
    dc.FillRoundedRectangle(
        &D2D1_ROUNDED_RECT {
            rect: D2D_RECT_F {
                left: cx - hw,
                top: cy - hh,
                right: cx + hw,
                bottom: cy + hh,
            },
            radiusX: r,
            radiusY: r,
        },
        brush,
    );
}

/// 在指定位置、按指定缩放描边一条开口曲线几何（微笑、皱眉、笑眼等）。
///
/// 参数：
/// - `tx` / `ty`：在父坐标系里的平移量。
/// - `scale`：几何整体缩放；描边宽度会除以它，保证屏幕上线宽恒等于 `stroke_w`。
/// - `stroke_w`：期望的屏幕线宽（DIP）。
///
/// 注意：`scale` 用 `max(0.1)` 兜底，防止缩放动画归零时除出无穷大线宽。
#[allow(clippy::too_many_arguments)]
#[inline]
unsafe fn draw_geom_at(
    dc: &ID2D1DeviceContext5,
    brush: &ID2D1SolidColorBrush,
    geo: &ID2D1PathGeometry,
    stroke: &ID2D1StrokeStyle,
    parent_tf: &Matrix3x2,
    tx: f32,
    ty: f32,
    scale: f32,
    stroke_w: f32,
) {
    let local = Matrix3x2 {
        M11: scale,
        M12: 0.0,
        M21: 0.0,
        M22: scale,
        M31: tx,
        M32: ty,
    };
    dc.SetTransform(&(local * (*parent_tf)));
    // 线宽反向缩放：几何被放大 scale 倍时，描边也要同比缩小才能保持视觉等宽。
    dc.DrawGeometry(geo, brush, stroke_w / scale.max(0.1), Some(stroke));
    dc.SetTransform(parent_tf);
}

/// 绘制表情附带的「外围强调特效」（青筋、雨滴、星星、问号、Zzz、爱心等）。
///
/// 参数：
/// - `base_tf`：基础变换（调用方备份的 `prev`），特效以它为父坐标，
///   因此特效跟随窗口而不是被角色骨骼矩阵拉伸。
/// - `alpha`：整体透明度，颜色会再乘一遍。
///
/// 注意：每个分支都会重设 `dc` 变换，函数结束时不保证恢复为 `base_tf` 以外的状态，
/// 调用方需要自己再 `SetTransform` 一次（`draw` 里就是这么做的）。
unsafe fn draw_accent_vfx(
    dc: &ID2D1DeviceContext5,
    brush: &ID2D1SolidColorBrush,
    geos: &CachedXiaoyuGeos,
    frame: &XiaoyuFrame,
    is_dark: bool,
    alpha: f32,
    base_tf: &Matrix3x2,
) {
    let vfx = frame.expression.accent_vfx();
    // `pop` 是特效的「弹出」进度（0–1），几乎为 0 时说明特效还没出现，直接跳过。
    if vfx == AccentVfx::None || frame.vfx_pop <= 0.01 {
        return;
    }

    // u = 一个单位长度对应的 DIP，所有特效尺寸都按它缩放，保证窗口缩放时比例一致。
    let u = frame.rig.unit_dip;
    let t = frame.vfx_time;
    let pop = frame.vfx_pop;
    // `fx_top_right` 是头部右上角（大部分符号贴在头侧），`body_center` 是身体中心。
    let (rx, ry) = frame.rig.fx_top_right;
    let (cx, cy) = frame.rig.body_center;

    match vfx {
        AccentVfx::None => {}
        AccentVfx::AngerVein => {
            // 脉动放大：8.5Hz 正弦波叠加在基础缩放下，模拟「青筋跳动」。
            let pulse = 1.0 + (t * 8.5).sin() * 0.14;
            let s = u * 0.34 * pop * pulse;
            // `Affine2D::srt(缩放x, 缩放y, 旋转弧度, 平移x, 平移y)` 再用基础变换收尾。
            let m = to_d2d(Affine2D::srt(s, s, 0.18, rx, ry)) * (*base_tf);
            dc.SetTransform(&m);
            brush.SetColor(&rgba(1.0, 0.34, 0.40, 0.96 * alpha));
            dc.DrawGeometry(&geos.anger_vein, brush, 0.28, Some(&geos.stroke_round));
        }
        AccentVfx::Raindrops => {
            // 三滴雨：x 偏移、相位错开、尺寸略有差异，避免同步下落的机械感。
            let drop_color = if is_dark {
                rgba(0.46, 0.78, 1.0, 0.85 * alpha)
            } else {
                rgba(0.18, 0.56, 0.92, 0.82 * alpha)
            };
            let specs: [(f32, f32, f32); 3] =
                [(-1.25, 0.0, 0.22), (0.05, 0.36, 0.20), (1.20, 0.68, 0.22)];
            for (x_off, phase_off, sz) in specs {
                // `p` 是归一化下落进度 0→1，`fract()` 让它循环播放。
                let p = (t * 0.88 + phase_off).fract();
                // 淡入（前 22%）+ 淡出（后 31%）的组合透明度，避免雨滴凭空出现。
                let fade = (p * 4.5).min(1.0) * ((1.0 - p) * 3.2).min(1.0);
                if fade <= 0.02 {
                    continue;
                }
                // 从身体上方 1.55u 落到下方 1.0u 附近，横向按 `x_off` 分布。
                let dx = cx + x_off * u;
                let dy = cy + (-1.55 + p * 2.55) * u;
                let s = u * sz * pop;
                let m = to_d2d(Affine2D::srt(s, s, 0.0, dx, dy)) * (*base_tf);
                dc.SetTransform(&m);
                brush.SetColor(&rgba(
                    drop_color.r,
                    drop_color.g,
                    drop_color.b,
                    drop_color.a * fade,
                ));
                dc.FillGeometry(&geos.drop, brush, None);
            }
        }
        // 星芒：两颗四角星，一颗贴头顶右侧、一颗在身体左上方，相位错开闪烁。
        AccentVfx::Sparkles => {
            let gold = if is_dark {
                rgba(1.0, 0.91, 0.56, 0.95 * alpha)
            } else {
                rgba(0.92, 0.66, 0.14, 0.95 * alpha)
            };
            let stars: [(f32, f32, f32, f32); 2] = [
                (rx + u * 0.04, ry - u * 0.02, 0.30, 0.0),
                (cx - u * 1.18, cy - u * 0.72, 0.21, 1.7),
            ];
            for (sx, sy, sz, phase) in stars {
                let tw = 0.68 + 0.32 * (t * 6.0 + phase).sin();
                let s = u * sz * pop * tw;
                let rot = (t * 1.4 + phase).sin() * 0.28;
                let m = to_d2d(Affine2D::srt(s, s, rot, sx, sy)) * (*base_tf);
                dc.SetTransform(&m);
                brush.SetColor(&rgba(gold.r, gold.g, gold.b, gold.a * tw));
                dc.FillGeometry(&geos.sparkle, brush, None);
            }
        }
        // 汗滴：单滴沿头侧向下滑动（`slide` 最多 0.42u），
        // 叠加一个小白椭圆当高光，让水滴有体积感。
        AccentVfx::SweatDrop => {
            let p = (t * 0.52).fract();
            let slide = p * u * 0.42;
            let fade = (p * 5.0).min(1.0) * ((1.0 - p) * 3.0).min(1.0);
            let s = u * 0.28 * pop;
            let m = to_d2d(Affine2D::srt(s, s, 0.08, rx, ry + slide)) * (*base_tf);
            dc.SetTransform(&m);
            let sweat = if is_dark {
                rgba(0.52, 0.86, 1.0, 0.92 * alpha * fade)
            } else {
                rgba(0.20, 0.62, 0.95, 0.90 * alpha * fade)
            };
            brush.SetColor(&sweat);
            dc.FillGeometry(&geos.drop, brush, None);
            brush.SetColor(&rgba(1.0, 1.0, 1.0, 0.80 * alpha * fade));
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: -0.22, y: 0.20 },
                    radiusX: 0.16,
                    radiusY: 0.20,
                },
                brush,
            );
        }
        // 感叹号：一条竖胶囊 + 一个圆点，上下轻微 bob；
        // 竖条复用 `draw_pill_eye`（本质就是圆角矩形），省一条专用路径。
        AccentVfx::Exclamation => {
            let bob = (t * 9.0).sin() * u * 0.05;
            let s = u * 0.36 * pop;
            let m = to_d2d(Affine2D::srt(s, s, 0.16, rx, ry + bob)) * (*base_tf);
            dc.SetTransform(&m);
            let col = if is_dark {
                rgba(1.0, 0.82, 0.36, 0.96 * alpha)
            } else {
                rgba(0.90, 0.46, 0.10, 0.96 * alpha)
            };
            brush.SetColor(&col);
            draw_pill_eye(dc, brush, 0.0, -0.32, 0.17, 0.56);
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: 0.0, y: 0.72 },
                    radiusX: 0.20,
                    radiusY: 0.20,
                },
                brush,
            );
        }
        // 问号：缓存里的曲线描边 + 底部圆点；摆动比感叹号慢（4.2Hz vs 9.0Hz），
        // 显得更「疑惑」而不是「惊吓」。
        AccentVfx::QuestionMark => {
            let bob = (t * 4.2).sin() * u * 0.08;
            let s = u * 0.36 * pop;
            let m = to_d2d(Affine2D::srt(s, s, 0.14, rx, ry + bob)) * (*base_tf);
            dc.SetTransform(&m);
            let col = if is_dark {
                rgba(0.62, 0.86, 1.0, 0.95 * alpha)
            } else {
                rgba(0.16, 0.50, 0.86, 0.95 * alpha)
            };
            brush.SetColor(&col);
            dc.DrawGeometry(&geos.question_mark, brush, 0.28, Some(&geos.stroke_round));
            dc.FillEllipse(
                &D2D1_ELLIPSE {
                    point: D2D_POINT_2F { x: 0.0, y: 0.76 },
                    radiusX: 0.17,
                    radiusY: 0.17,
                },
                brush,
            );
        }
        // Zzz：两个大小不同的 `Z` 交错上升，`Z` 由三条胶囊线段拼成；
        // 大 Z 相位 0、小 Z 相位 0.5，形成「一大一小轮流冒出来」的节奏。
        AccentVfx::SleepyZzz => {
            let col = if is_dark {
                rgba(0.76, 0.86, 1.0, 0.90 * alpha)
            } else {
                rgba(0.28, 0.46, 0.78, 0.88 * alpha)
            };
            for (idx, phase_off) in [0.0_f32, 0.50].iter().enumerate() {
                let p = (t * 0.42 + phase_off).fract();
                let fade = (p * 4.0).min(1.0) * ((1.0 - p) * 2.5).min(1.0);
                if fade <= 0.02 {
                    continue;
                }
                let zx = rx + p * u * 0.45 + (p * 6.28).sin() * u * 0.08;
                let zy = ry + u * 0.15 - p * u * 0.85;
                let sz = u * (if idx == 0 { 0.24 } else { 0.18 }) * (0.75 + 0.35 * p) * pop;
                let m = to_d2d(Affine2D::srt(sz, sz, 0.08, zx, zy)) * (*base_tf);
                dc.SetTransform(&m);
                brush.SetColor(&rgba(col.r, col.g, col.b, col.a * fade));
                draw_capsule_segment(dc, brush, &m, -0.65, -0.65, 0.65, -0.65, 0.26);
                draw_capsule_segment(dc, brush, &m, 0.65, -0.65, -0.65, 0.65, 0.26);
                draw_capsule_segment(dc, brush, &m, -0.65, 0.65, 0.65, 0.65, 0.26);
            }
        }
        // 爱心：`Love` 表情下同时飘两颗（左右各一），其余表情只飘一颗。
        // 横向正弦摆动 + 竖向匀速上升 + 轻微旋转，避免看起来像贴图直上直下。
        AccentVfx::FloatingHearts => {
            let pink = rgba(1.0, 0.48, 0.64, 0.94 * alpha);
            let count = if frame.expression == Expression::Love { 2 } else { 1 };
            for i in 0..count {
                let phase_off = if i == 0 { 0.0 } else { 0.52 };
                let p = (t * 0.56 + phase_off).fract();
                let fade = (p * 4.5).min(1.0) * ((1.0 - p) * 2.8).min(1.0);
                if fade <= 0.02 {
                    continue;
                }
                let hx = if i == 0 {
                    rx + (p * 6.28).sin() * u * 0.10
                } else {
                    cx - u * 1.15 - (p * 6.28).sin() * u * 0.10
                };
                let hy = ry + u * 0.15 - p * u * 0.78;
                let s = u * (if i == 0 { 0.25 } else { 0.20 }) * pop;
                let m = to_d2d(Affine2D::srt(s, s, (p * 6.28).cos() * 0.16, hx, hy)) * (*base_tf);
                dc.SetTransform(&m);
                brush.SetColor(&rgba(pink.r, pink.g, pink.b, pink.a * fade));
                dc.FillGeometry(&geos.heart, brush, None);
            }
        }
    }
}

/// 把本项目自研的仿射变换 [`Affine2D`] 转成 Direct2D 的 3x2 矩阵。
///
/// 字段一一对应：`m11/m12/m21/m22` 是 2x2 线性部分，`dx/dy` 是平移；
/// 注意 `Affine2D` 用的是「行向量 × 矩阵」约定，与 D2D 默认约定一致，
/// 因此这里不需要转置。
#[inline]
fn to_d2d(a: Affine2D) -> Matrix3x2 {
    Matrix3x2 {
        M11: a.m11,
        M12: a.m12,
        M21: a.m21,
        M22: a.m22,
        M31: a.dx,
        M32: a.dy,
    }
}

/// 构建全部缓存几何（首次绘制时调用一次）。
///
/// 参数：`dc` 仅用于取回 `ID2D1Factory`——路径几何必须由同一个工厂创建，
/// 否则无法与上下文里的其它 D2D 资源共存。
///
/// 返回：填满的 [`CachedXiaoyuGeos`]；任一步失败即整体失败（`?` 提前返回），
/// 调用方会丢弃这次结果并在下一帧重试。
///
/// 坐标系约定：角色本地空间，y=-1 为头顶、y=+1 为身体底部，
/// x=±1 大致对应身体最宽处；所有几何都围绕原点对称。
fn build_cached_geos(dc: &ID2D1DeviceContext5) -> windows::core::Result<CachedXiaoyuGeos> {
    // SAFETY: 整个函数在本地创建几何、写入顶点后立即 `Close()`，
    // 没有跨调用保留的裸指针；`factory` 由上下文派生，生命周期受其约束。
    unsafe {
        let factory: ID2D1Factory = dc.GetFactory()?;

        // ---- 身体轮廓：8 段三次贝塞尔围成闭合路径，左右严格镜像 ----
        let body = factory.CreatePathGeometry()?;
        {
            let sink = body.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: 0.0, y: -1.00 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.56, y: -1.00 },
                point2: D2D_POINT_2F { x: 0.96, y: -0.62 },
                point3: D2D_POINT_2F { x: 1.02, y: -0.12 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 1.07, y: 0.34 },
                point2: D2D_POINT_2F { x: 1.04, y: 0.82 },
                point3: D2D_POINT_2F { x: 0.78, y: 0.97 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.64, y: 1.03 },
                point2: D2D_POINT_2F { x: 0.44, y: 0.98 },
                point3: D2D_POINT_2F { x: 0.24, y: 0.935 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.12, y: 0.912 },
                point2: D2D_POINT_2F { x: 0.06, y: 0.908 },
                point3: D2D_POINT_2F { x: 0.0, y: 0.908 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.06, y: 0.908 },
                point2: D2D_POINT_2F { x: -0.12, y: 0.912 },
                point3: D2D_POINT_2F { x: -0.24, y: 0.935 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.44, y: 0.98 },
                point2: D2D_POINT_2F { x: -0.64, y: 1.03 },
                point3: D2D_POINT_2F { x: -0.78, y: 0.97 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -1.04, y: 0.82 },
                point2: D2D_POINT_2F { x: -1.07, y: 0.34 },
                point3: D2D_POINT_2F { x: -1.02, y: -0.12 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.96, y: -0.62 },
                point2: D2D_POINT_2F { x: -0.56, y: -1.00 },
                point3: D2D_POINT_2F { x: 0.0, y: -1.00 },
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
        }

        // ---- 四角星：沿四个方向的凸曲线，收尖处靠贝塞尔控制点拉近 ----
        let sparkle = factory.CreatePathGeometry()?;
        {
            let sink = sparkle.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: 0.0, y: -1.0 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.14, y: -0.26 },
                point2: D2D_POINT_2F { x: 0.26, y: -0.14 },
                point3: D2D_POINT_2F { x: 1.0, y: 0.0 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.26, y: 0.14 },
                point2: D2D_POINT_2F { x: 0.14, y: 0.26 },
                point3: D2D_POINT_2F { x: 0.0, y: 1.0 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.14, y: 0.26 },
                point2: D2D_POINT_2F { x: -0.26, y: 0.14 },
                point3: D2D_POINT_2F { x: -1.0, y: 0.0 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.26, y: -0.14 },
                point2: D2D_POINT_2F { x: -0.14, y: -0.26 },
                point3: D2D_POINT_2F { x: 0.0, y: -1.0 },
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
        }

        // ---- 爱心：从底部尖端出发，四段贝塞尔画两个对称的圆弧肩膀 ----
        let heart = factory.CreatePathGeometry()?;
        {
            let sink = heart.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: 0.0, y: 0.85 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.95, y: 0.28 },
                point2: D2D_POINT_2F { x: -1.08, y: -0.68 },
                point3: D2D_POINT_2F { x: -0.45, y: -0.82 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.12, y: -0.88 },
                point2: D2D_POINT_2F { x: 0.0, y: -0.58 },
                point3: D2D_POINT_2F { x: 0.0, y: -0.42 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.0, y: -0.58 },
                point2: D2D_POINT_2F { x: 0.12, y: -0.88 },
                point3: D2D_POINT_2F { x: 0.45, y: -0.82 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 1.08, y: -0.68 },
                point2: D2D_POINT_2F { x: 0.95, y: 0.28 },
                point3: D2D_POINT_2F { x: 0.0, y: 0.85 },
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
        }

        // ---- 水滴：顶部尖点 + 两段大弧收到底部圆肚（汗滴/雨滴共用） ----
        let drop = factory.CreatePathGeometry()?;
        {
            let sink = drop.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: 0.0, y: -0.95 }, D2D1_FIGURE_BEGIN_FILLED);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.42, y: -0.35 },
                point2: D2D_POINT_2F { x: 0.72, y: 0.15 },
                point3: D2D_POINT_2F { x: 0.65, y: 0.52 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.56, y: 0.92 },
                point2: D2D_POINT_2F { x: -0.56, y: 0.92 },
                point3: D2D_POINT_2F { x: -0.65, y: 0.52 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.72, y: 0.15 },
                point2: D2D_POINT_2F { x: -0.42, y: -0.35 },
                point3: D2D_POINT_2F { x: 0.0, y: -0.95 },
            });
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
        }

        // 嘴/眼/眉的曲线共用一个生成器：只差 4 个控制点的坐标与曲率方向。
        let smile_small = build_open_curve(&factory, (-0.125, -0.02), (-0.05, 0.09), (0.05, 0.09), (0.125, -0.02))?;
        let smile_wide = build_open_curve(&factory, (-0.34, -0.04), (-0.16, 0.19), (0.16, 0.19), (0.34, -0.04))?;
        let frown = build_open_curve(&factory, (-0.125, 0.05), (-0.05, -0.06), (0.05, -0.06), (0.125, 0.05))?;
        let arc_happy_eye = build_open_curve(&factory, (-0.15, 0.04), (-0.07, -0.14), (0.07, -0.14), (0.15, 0.04))?;
        let arc_sleepy_eye = build_open_curve(&factory, (-0.145, -0.04), (-0.06, 0.11), (0.06, 0.11), (0.145, -0.04))?;

        // ---- 青筋：四个直角的 `⌘` 形折角，每个角一段贝塞尔（控制点重合 = 直线）----
        let anger_vein = factory.CreatePathGeometry()?;
        {
            let sink = anger_vein.Open()?;
            let corners: [((f32, f32), (f32, f32), (f32, f32)); 4] = [
                ((-0.82, -0.22), (-0.22, -0.22), (-0.22, -0.82)),
                ((0.22, -0.82), (0.22, -0.22), (0.82, -0.22)),
                ((0.82, 0.22), (0.22, 0.22), (0.22, 0.82)),
                ((-0.22, 0.82), (-0.22, 0.22), (-0.82, 0.22)),
            ];
            for (p0, ctrl, p1) in corners {
                sink.BeginFigure(D2D_POINT_2F { x: p0.0, y: p0.1 }, D2D1_FIGURE_BEGIN_HOLLOW);
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1: D2D_POINT_2F { x: ctrl.0, y: ctrl.1 },
                    point2: D2D_POINT_2F { x: ctrl.0, y: ctrl.1 },
                    point3: D2D_POINT_2F { x: p1.0, y: p1.1 },
                });
                sink.EndFigure(D2D1_FIGURE_END_OPEN);
            }
            sink.Close()?;
        }

        // ---- 问号：上部大弧 + 下拉的钩，开口路径，靠圆头描边成形 ----
        let question_mark = factory.CreatePathGeometry()?;
        {
            let sink = question_mark.Open()?;
            sink.BeginFigure(D2D_POINT_2F { x: -0.45, y: -0.48 }, D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: -0.45, y: -1.00 },
                point2: D2D_POINT_2F { x: 0.52, y: -1.00 },
                point3: D2D_POINT_2F { x: 0.50, y: -0.44 },
            });
            sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                point1: D2D_POINT_2F { x: 0.48, y: -0.06 },
                point2: D2D_POINT_2F { x: 0.0, y: -0.04 },
                point3: D2D_POINT_2F { x: 0.0, y: 0.30 },
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
            sink.Close()?;
        }

        // 全局圆头描边样式：起止端与连接处都为 round，配合 `draw_geom_at` 的
        // 「线宽 / 缩放」策略，任意缩放下都保持圆润，不会出现尖角。
        let stroke_props = D2D1_STROKE_STYLE_PROPERTIES {
            startCap: D2D1_CAP_STYLE_ROUND,
            endCap: D2D1_CAP_STYLE_ROUND,
            dashCap: D2D1_CAP_STYLE_ROUND,
            lineJoin: D2D1_LINE_JOIN_ROUND,
            miterLimit: 4.0,
            ..Default::default()
        };
        let stroke_round = factory.CreateStrokeStyle(&stroke_props, None)?;

        Ok(CachedXiaoyuGeos {
            body,
            sparkle,
            heart,
            drop,
            smile_small,
            smile_wide,
            frown,
            arc_happy_eye,
            arc_sleepy_eye,
            anger_vein,
            question_mark,
            stroke_round,
        })
    }
}

/// 生成一条「单段三次贝塞尔」的开口路径，用于嘴、眉、笑眼等弧线。
///
/// 参数：
/// - `p0` / `p1`：起点、终点。
/// - `c1` / `c2`：两个控制点；把它们的 y 放在同一侧即可控制「向上弯」还是「向下弯」。
///
/// 返回：`HOLLOW`（空心）开口路径，只用于描边，不做填充。
///
/// 注意：调用方必须传入与本设备上下文同源的 `factory`，
/// 否则 D2D 会在绘制阶段返回 `D2DERR_WRONG_RESOURCE_DOMAIN`。
unsafe fn build_open_curve(
    factory: &ID2D1Factory,
    p0: (f32, f32),
    c1: (f32, f32),
    c2: (f32, f32),
    p1: (f32, f32),
) -> windows::core::Result<ID2D1PathGeometry> {
    let geo = factory.CreatePathGeometry()?;
    let sink = geo.Open()?;
    sink.BeginFigure(D2D_POINT_2F { x: p0.0, y: p0.1 }, D2D1_FIGURE_BEGIN_HOLLOW);
    sink.AddBezier(&D2D1_BEZIER_SEGMENT {
        point1: D2D_POINT_2F { x: c1.0, y: c1.1 },
        point2: D2D_POINT_2F { x: c2.0, y: c2.1 },
        point3: D2D_POINT_2F { x: p1.0, y: p1.1 },
    });
    sink.EndFigure(D2D1_FIGURE_END_OPEN);
    sink.Close()?;
    Ok(geo)
}
