//! 小雨（Xiaoyu）助手的三节点骨骼绑定（rig）与解算器。
//!
//! 架构位置：位于 `xiaoyu::motion`（状态机/动画曲线）与 `xiaoyu::render`（D2D 绘制）之间。
//! 运动层只产出「目标姿态」([`RigPoseTarget`])，rig 负责用弹簧做二阶平滑并解算出
//! 世界空间的仿射矩阵 ([`SolvedRig`])，渲染层再拿矩阵去变形预制的路径。
//!
//! 关键设计与坑：
//! - 采用**单位空间**（unit space）建模：`unit = 1.0` 等于身体高度的一半，
//!   身体占 `y ∈ [-1, 1]`，因此所有常数都与分辨率无关，最后只乘一个 `unit_dip` 缩放。
//! - 仿射矩阵按 Direct2D 的行向量约定（`p * M`），字段顺序与 `Matrix3x2` 完全一致，
//!   可以直接按内存布局交给 D2D，不需要转置。
//! - 手是**悬浮**的独立节点，不挂在身体骨骼下（不是真正的层级父子），而是：
//!   位置 = 身体平移 + 绕身体旋转 45% 的「跟随角」；这样头部大幅倾斜时手不会甩飞，
//!   但仍有明显的跟随感。手的相对位移再叠加一层惯性滞后（`lag_x/lag_y`）。
//! - 阻尼系数的选取偏「临界阻尼略过」，避免落地挤压时出现可见的回弹震颤。
use crate::physics::Spring;

/// Normalized unit-space geometry constants derived directly from Xiaoyu's prototype silhouette.
/// In unit space, `unit = 1.0` equals half of Xiaoyu's body height:
/// - Body spans `y in [-1.00, +1.00]`, `x in [-1.04, +1.04]`
/// - Bottom center gentle concave arch reaches `y = +0.908`
/// - Floating hands rest outside the body with a crisp visible gap at `x = +-1.32, y = +0.24`
///
/// 中文：以下常数是「单位空间」的几何真源，全部由原型剪影量取。改动任一常数都会
/// 同时影响渲染形状与手部防穿插的判定，务必同步检查测试。
///
/// 身体半宽（仅测试用来校验手不会插进身体，因此只在 `cfg(test)` 下编译）。
#[cfg(test)]
pub const BODY_HALF_W: f32 = 1.04;
/// 悬浮手的静止水平位置（绝对值，左右对称）。
pub const HAND_REST_X: f32 = 1.32;
/// 悬浮手的静止垂直位置（向下为正）。
pub const HAND_REST_Y: f32 = 0.24;
/// 手的椭圆半径 X（手是一个扁椭圆而非圆形）。
pub const HAND_RADIUS_X: f32 = 0.155;
/// 手的椭圆半径 Y。
pub const HAND_RADIUS_Y: f32 = 0.124;
/// 眼睛中心相对身体中心的水平偏移（静止值）。
pub const EYE_REST_X: f32 = 0.325;
/// 眼睛中心相对身体中心的垂直偏移（向上为负）。
pub const EYE_REST_Y: f32 = -0.166;
/// 单只眼睛的半宽。
pub const EYE_HALF_W: f32 = 0.134;
/// 单只眼睛的半高（眼睛是竖长胶囊，因此半高远大于半宽）。
pub const EYE_HALF_H: f32 = 0.297;

/// Lightweight 2D affine matrix (`[m11 m12; m21 m22; dx dy]`), layout-identical to Direct2D `Matrix3x2`.
/// 中文：轻量 2D 仿射矩阵，字段顺序与 Direct2D `Matrix3x2` 一致（行向量约定），
/// 因此可以直接传给 `SetTransform` 而不需要转置。纯 `Copy` 值类型，逐帧构造无堆分配。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Affine2D {
    /// 第一行第一列：X 轴基向量的 X 分量。
    pub m11: f32,
    /// 第一行第二列：X 轴基向量的 Y 分量。
    pub m12: f32,
    /// 第二行第一列：Y 轴基向量的 X 分量。
    pub m21: f32,
    /// 第二行第二列：Y 轴基向量的 Y 分量。
    pub m22: f32,
    /// 平移量 X。
    pub dx: f32,
    /// 平移量 Y。
    pub dy: f32,
}

impl Affine2D {
    /// Builds `Scale(sx, sy) * Rotate(rot) * Translate(tx, ty)` (row-vector convention matching Direct2D).
    /// 中文：按「先缩放、再旋转、最后平移」的行向量顺序合成矩阵。
    /// 注意 `m21` 带负号：行向量约定下旋转矩阵的第二行第一列是 `-sin`，漏掉符号会导致旋转方向反转。
    #[inline]
    pub fn srt(sx: f32, sy: f32, rot: f32, tx: f32, ty: f32) -> Self {
        let (s, c) = rot.sin_cos();
        Self {
            m11: sx * c,
            m12: sx * s,
            m21: -sy * s,
            m22: sy * c,
            dx: tx,
            dy: ty,
        }
    }

    /// Transforms a local 2D point `(x, y)` into world space (row-vector multiplication `p * M`).
    /// 中文：把局部坐标点变换到世界坐标（行向量右乘，与 D2D 一致）。
    #[inline]
    pub fn transform_point(self, x: f32, y: f32) -> (f32, f32) {
        (
            x * self.m11 + y * self.m21 + self.dx,
            x * self.m12 + y * self.m22 + self.dy,
        )
    }
}

/// Local target offset for one floating hand node (in normalized character units).
/// 中文：单只悬浮手的「局部目标偏移」，单位是归一化的角色单位（不是 DIP）。
///
/// 这里的 `dx/dy` 是相对静止手位的偏移而非绝对位置，因此默认值全为 0（位置）
/// 加 1（缩放），可以安全地作为 `..Default::default()` 的基底。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HandTarget {
    /// 相对静止手位的水平偏移（单位空间）。
    pub dx: f32,
    /// 相对静止手位的垂直偏移（单位空间）。
    pub dy: f32,
    /// 附加旋转角（弧度），叠加在跟随角之上。
    pub rot: f32,
    /// 手的水平缩放（1.0 为原始大小）。
    pub sx: f32,
    /// 手的垂直缩放（1.0 为原始大小）。
    pub sy: f32,
}

impl Default for HandTarget {
    /// 默认即「静止手位、无附加旋转、原始大小」。
    fn default() -> Self {
        Self {
            dx: 0.0,
            dy: 0.0,
            rot: 0.0,
            sx: 1.0,
            sy: 1.0,
        }
    }
}

/// Complete target pose fed into the 3-node rig solver each frame.
/// 中文：每帧喂给解算器的完整目标姿态。由运动层（`motion`）根据当前动画阶段计算，
/// rig 只负责平滑逼近，不关心姿态是怎么来的。
#[derive(Debug, Clone, Copy)]
pub struct RigPoseTarget {
    /// Body center offset in pill-local DIPs (`x = 0` is pill horizontal center).
    /// 中文：身体中心相对舞台原点的水平偏移（DIP）。
    pub body_x: f32,
    /// Body center offset in pill-local DIPs (`y = 0` is pill vertical center, `+` is down).
    /// 中文：身体中心相对舞台原点的垂直偏移（DIP，向下为正）。
    pub body_y: f32,
    /// Body tilt rotation in radians.
    /// 中文：身体倾斜角（弧度）。
    pub body_rot: f32,
    /// Body squash/stretch scale X (around 1.0).
    /// 中文：身体水平挤压/拉伸系数（围绕 1.0）。
    pub body_sx: f32,
    /// Body squash/stretch scale Y (around 1.0).
    /// 中文：身体垂直挤压/拉伸系数（围绕 1.0）。
    pub body_sy: f32,
    /// Normalized gaze offset in `[-1.0, 1.0]` for subtle pseudo-3D head turn on facial features.
    /// 中文：归一化视线偏移，范围约 `[-1, 1]`，仅用于五官的伪 3D 位移，不改变身体形状。
    pub gaze_x: f32,
    /// 视线偏移的垂直分量（范围同上）。
    pub gaze_y: f32,
    /// Floating left hand local pose offset (normalized units).
    /// 中文：左手（画面左侧）的局部姿态偏移。
    pub left_hand: HandTarget,
    /// Floating right hand local pose offset (normalized units).
    /// 中文：右手（画面右侧）的局部姿态偏移。
    pub right_hand: HandTarget,
}

impl Default for RigPoseTarget {
    /// 默认姿态：身体居中、无旋转、原始比例、视线朝正前方、双手静止。
    fn default() -> Self {
        Self {
            body_x: 0.0,
            body_y: 0.0,
            body_rot: 0.0,
            body_sx: 1.0,
            body_sy: 1.0,
            gaze_x: 0.0,
            gaze_y: 0.0,
            left_hand: HandTarget::default(),
            right_hand: HandTarget::default(),
        }
    }
}

/// Evaluated world-space transforms for all 3 skeletal nodes + anchor points for expressions & VFX.
/// 中文：解算结果——三个节点的世界空间变换，外加表情/VFX 需要的锚点。
/// 渲染层只读这个结构，不应再回头访问 rig 内部状态。
#[derive(Debug, Clone, Copy)]
pub struct SolvedRig {
    /// Unit scale (DIPs per normalized character unit, e.g. `~8.6 dp` in compact pill, `~17.0 dp` expanded).
    /// 中文：一个单位空间长度对应多少 DIP，已做下限保护（不小于 2.0）。
    pub unit_dip: f32,
    /// Node 0: Body bone world transform (maps normalized body coordinates to screen/pill DIPs).
    /// 中文：节点 0——身体骨骼的世界变换（单位空间 -> DIP）。
    pub body: Affine2D,
    /// Node 1: Floating Left Hand bone world transform (maps normalized hand-local coords to DIPs).
    /// 中文：节点 1——左手骨骼的世界变换（手部局部坐标 -> DIP）。
    pub left_hand: Affine2D,
    /// Node 2: Floating Right Hand bone world transform (maps normalized hand-local coords to DIPs).
    /// 中文：节点 2——右手骨骼的世界变换（手部局部坐标 -> DIP）。
    pub right_hand: Affine2D,
    /// World-space body center in DIPs.
    /// 中文：身体中心的世界坐标（DIP）。
    pub body_center: (f32, f32),
    /// World-space upper-right anchor outside the head for anger vein / `!` / `?` / sparkle / sweat.
    /// 中文：头顶右上方、身体轮廓之外的特效锚点（怒气筋/感叹号/问号/闪光/汗滴都挂在这里）。
    pub fx_top_right: (f32, f32),
    /// Smoothed normalized gaze `(gaze_x, gaze_y)` for facial feature offset inside the body.
    /// 中文：平滑后的视线偏移，五官渲染时按它做小幅位移。
    pub gaze: (f32, f32),
}

/// 3-node hierarchical skeletal rig (`Body`, `LeftHand`, `RightHand`) with spring-damped
/// secondary inertia so the floating hands levitate organically behind body movement.
/// 中文：三节点骨骼 + 弹簧阻尼的二级惯性。所有 `Spring` 目标值来自 [`RigPoseTarget`]，
/// 每帧 `step_and_solve` 推进一次。
pub struct XiaoyuRig {
    // Smoothed body channels
    /// 身体倾斜角的弹簧。
    body_rot: Spring,
    /// 身体水平缩放的弹簧。
    body_sx: Spring,
    /// 身体垂直缩放的弹簧。
    body_sy: Spring,
    /// 视线水平偏移的弹簧。
    gaze_x: Spring,
    /// 视线垂直偏移的弹簧。
    gaze_y: Spring,

    // Previous body position in DIPs to derive translational velocity for floating hand lag
    /// 上一帧的身体 X 位置（DIP），用于差分求速度。
    prev_body_x: f32,
    /// 上一帧的身体 Y 位置（DIP）。
    prev_body_y: f32,
    /// 是否已有上一帧位置；首帧没有参照，速度按 0 处理以避免突兀甩手。
    has_prev_pos: bool,

    // Left floating hand node springs (normalized units)
    /// 左手的水平偏移弹簧。
    lh_dx: Spring,
    /// 左手的垂直偏移弹簧。
    lh_dy: Spring,
    /// 左手的附加旋转弹簧。
    lh_rot: Spring,
    /// 左手的水平缩放（用指数平滑而非弹簧，缩放不需要过冲）。
    lh_sx: f32,
    /// 左手的垂直缩放（同上）。
    lh_sy: f32,

    // Right floating hand node springs (normalized units)
    /// 右手的水平偏移弹簧。
    rh_dx: Spring,
    /// 右手的垂直偏移弹簧。
    rh_dy: Spring,
    /// 右手的附加旋转弹簧。
    rh_rot: Spring,
    /// 右手的水平缩放。
    rh_sx: f32,
    /// 右手的垂直缩放。
    rh_sy: f32,

    // Smoothed inertial velocity lag applied to floating hands
    /// 手部惯性滞后的水平分量（单位空间），正值表示相对目标向后拖。
    lag_x: f32,
    /// 手部惯性滞后的垂直分量（单位空间）。
    lag_y: f32,
}

impl XiaoyuRig {
    /// 创建一套处于静止状态的 rig。
    ///
    /// `Spring::new(初始值, 刚度, 阻尼)`：刚度越大跟随越快，阻尼越大越不易过冲。
    /// 手部 `dx/dy` 的刚度略低于身体通道，让悬浮手的拖尾感更明显；缩放通道不走弹簧。
    pub fn new() -> Self {
        Self {
            body_rot: Spring::new(0.0, 210.0, 0.20),
            body_sx: Spring::new(1.0, 260.0, 0.24),
            body_sy: Spring::new(1.0, 260.0, 0.24),
            gaze_x: Spring::new(0.0, 160.0, 0.12),
            gaze_y: Spring::new(0.0, 160.0, 0.12),
            prev_body_x: 0.0,
            prev_body_y: 0.0,
            has_prev_pos: false,
            lh_dx: Spring::new(0.0, 185.0, 0.22),
            lh_dy: Spring::new(0.0, 185.0, 0.24),
            lh_rot: Spring::new(0.0, 200.0, 0.18),
            lh_sx: 1.0,
            lh_sy: 1.0,
            rh_dx: Spring::new(0.0, 185.0, 0.22),
            rh_dy: Spring::new(0.0, 185.0, 0.24),
            rh_rot: Spring::new(0.0, 200.0, 0.18),
            rh_sx: 1.0,
            rh_sy: 1.0,
            lag_x: 0.0,
            lag_y: 0.0,
        }
    }

    /// Snaps rig state immediately to a starting pose (used when beginning a brand-new entrance).
    /// 中文：把弹簧状态「瞬移」到目标值，用于全新入场动画的起点。
    /// 之所以需要它：入场时若仍用弹簧过渡，会看到小雨从上一段动画遗留的姿势缓慢漂移过来。
    /// 同时重置惯性滞后与上一帧位置，避免把上一段的残速带进新动画。
    pub fn snap_to(&mut self, target: &RigPoseTarget) {
        self.body_rot.set_target(target.body_rot);
        self.body_rot.snap_to_target();
        self.body_sx.set_target(target.body_sx);
        self.body_sx.snap_to_target();
        self.body_sy.set_target(target.body_sy);
        self.body_sy.snap_to_target();
        self.gaze_x.set_target(target.gaze_x);
        self.gaze_x.snap_to_target();
        self.gaze_y.set_target(target.gaze_y);
        self.gaze_y.snap_to_target();

        self.prev_body_x = target.body_x;
        self.prev_body_y = target.body_y;
        self.has_prev_pos = true;
        self.lag_x = 0.0;
        self.lag_y = 0.0;

        self.lh_dx.set_target(target.left_hand.dx);
        self.lh_dx.snap_to_target();
        self.lh_dy.set_target(target.left_hand.dy);
        self.lh_dy.snap_to_target();
        self.lh_rot.set_target(target.left_hand.rot);
        self.lh_rot.snap_to_target();
        self.lh_sx = target.left_hand.sx;
        self.lh_sy = target.left_hand.sy;

        self.rh_dx.set_target(target.right_hand.dx);
        self.rh_dx.snap_to_target();
        self.rh_dy.set_target(target.right_hand.dy);
        self.rh_dy.snap_to_target();
        self.rh_rot.set_target(target.right_hand.rot);
        self.rh_rot.snap_to_target();
        self.rh_sx = target.right_hand.sx;
        self.rh_sy = target.right_hand.sy;
    }

    /// Advances all 3 skeletal node springs and solves final world transforms in DIPs.
    /// 中文：推进全部弹簧并按结果解算世界变换。
    ///
    /// - `dt`：帧间隔（秒），内部夹到 `[0.5ms, 50ms]`，防止掉帧或断点导致弹簧数值爆炸。
    /// - `target`：本帧目标姿态。
    /// - `stage_origin_x/y`：舞台（胶囊）原点在屏幕上的位置，DIP。
    /// - `unit_dip`：单位空间到 DIP 的缩放。
    ///
    /// 返回解算结果，供渲染层直接使用。
    pub fn step_and_solve(
        &mut self,
        dt: f32,
        target: &RigPoseTarget,
        stage_origin_x: f32,
        stage_origin_y: f32,
        unit_dip: f32,
    ) -> SolvedRig {
        // 夹紧 dt：弹簧的显式积分对大步长极不稳定，掉帧时宁可「慢动作」也不能过冲。
        let dt = dt.clamp(0.0005, 0.05);
        let safe_unit = unit_dip.max(2.0);

        // Compute inertial velocity lag in normalized character units so floating hands trail
        // behind sudden leaps, stops, and side-to-side hops.
        // 中文：先用「本帧目标位置 - 上帧目标位置」差分出速度（除以 unit 转成单位空间），
        // 再取负值作为滞后量——手要往运动的反方向拖，才像被身体甩着走。
        let (vx_u, vy_u) = if self.has_prev_pos {
            (
                (target.body_x - self.prev_body_x) / (dt * safe_unit),
                (target.body_y - self.prev_body_y) / (dt * safe_unit),
            )
        } else {
            self.has_prev_pos = true;
            (0.0, 0.0)
        };
        self.prev_body_x = target.body_x;
        self.prev_body_y = target.body_y;

        // 系数 0.038/0.044 控制拖尾幅度，`clamp` 上限防止瞬移时手飞到身体外太远。
        let target_lag_x = (-vx_u * 0.038).clamp(-0.28, 0.28);
        let target_lag_y = (-vy_u * 0.044).clamp(-0.34, 0.34);
        // 指数平滑系数：与帧率无关（14 是衰减速率），避免高刷新率下拖尾变弱。
        let lag_alpha = 1.0 - (-14.0 * dt).exp();
        self.lag_x += (target_lag_x - self.lag_x) * lag_alpha;
        self.lag_y += (target_lag_y - self.lag_y) * lag_alpha;

        // Update body node springs
        // 中文：身体各通道先夹紧到物理上合理的区间，防止动画曲线出错时把角色拉成面条。
        self.body_rot.set_target(target.body_rot);
        self.body_sx.set_target(target.body_sx.clamp(0.68, 1.38));
        self.body_sy.set_target(target.body_sy.clamp(0.68, 1.38));
        self.gaze_x.set_target(target.gaze_x.clamp(-1.0, 1.0));
        self.gaze_y.set_target(target.gaze_y.clamp(-1.0, 1.0));

        // 第二个参数是「静止阈值」：差值小于它就直接吸附到目标，消除浮点残留抖动。
        self.body_rot.update(dt, 0.0008);
        self.body_sx.update(dt, 0.0008);
        self.body_sy.update(dt, 0.0008);
        self.gaze_x.update(dt, 0.001);
        self.gaze_y.update(dt, 0.001);

        // Update floating left & right hand node springs
        // 中文：手部目标 = 动画给的目标偏移 + 惯性滞后；缩放走指数平滑（不需要过冲手感）。
        self.lh_dx.set_target(target.left_hand.dx + self.lag_x);
        self.lh_dy.set_target(target.left_hand.dy + self.lag_y);
        self.lh_rot.set_target(target.left_hand.rot);
        self.lh_dx.update(dt, 0.001);
        self.lh_dy.update(dt, 0.001);
        self.lh_rot.update(dt, 0.001);
        self.lh_sx += (target.left_hand.sx.clamp(0.6, 1.4) - self.lh_sx) * lag_alpha;
        self.lh_sy += (target.left_hand.sy.clamp(0.6, 1.4) - self.lh_sy) * lag_alpha;

        self.rh_dx.set_target(target.right_hand.dx + self.lag_x);
        self.rh_dy.set_target(target.right_hand.dy + self.lag_y);
        self.rh_rot.set_target(target.right_hand.rot);
        self.rh_dx.update(dt, 0.001);
        self.rh_dy.update(dt, 0.001);
        self.rh_rot.update(dt, 0.001);
        self.rh_sx += (target.right_hand.sx.clamp(0.6, 1.4) - self.rh_sx) * lag_alpha;
        self.rh_sy += (target.right_hand.sy.clamp(0.6, 1.4) - self.rh_sy) * lag_alpha;

        // 用「目标位置」而不是「弹簧当前位置」求解身体坐标：位置本身不需要弹性，
        // 弹性只作用在旋转与缩放上，否则入场时会看到身体从画布外缓慢飘入。
        self.solve_current(stage_origin_x, stage_origin_y, target.body_x, target.body_y, safe_unit)
    }

    /// Evaluates the current 3-node bone matrices for a given stage origin & unit size without stepping time.
    /// Useful when rendering Xiaoyu in both compact and expanded views with consistent rig state.
    /// 中文：只解算、不推进时间。用于同一帧内在紧凑态/展开态等多处同时绘制，
    /// 保证这些绘制共享完全一致的骨骼状态（否则弹簧被推两次会导致两处画面不同步）。
    pub fn solve_current(
        &self,
        stage_origin_x: f32,
        stage_origin_y: f32,
        body_x: f32,
        body_y: f32,
        unit_dip: f32,
    ) -> SolvedRig {
        let u = unit_dip.max(2.0);
        // 世界坐标下的身体中心 = 舞台原点 + 身体偏移。
        let cx = stage_origin_x + body_x;
        let cy = stage_origin_y + body_y;

        // Node 0: Body transform (scales unit space by `u * body_s`, rotates by `body_rot`, translates to `(cx, cy)`)
        // 中文：身体矩阵把单位空间直接映射到 DIP——缩放里已经含了 `u`，
        // 因此后续所有身体局部坐标都应以「单位」为单位书写。
        let body = Affine2D::srt(
            u * self.body_sx.value,
            u * self.body_sy.value,
            self.body_rot.value,
            cx,
            cy,
        );

        // Floating hand parent anchor follows body translation + 45% of body tilt so hands remain
        // clearly detached & levitating around the body without swinging excessively during head tilts.
        // 中文：手只跟随 45% 的身体倾斜——完全跟随会像焊在身体上，完全不跟随又显得脱节。
        let follow_rot = self.body_rot.value * 0.45;
        let (fs, fc) = follow_rot.sin_cos();

        // Subtle width coupling so hands never clip into the body during landing squash (`body_sx > 1`).
        // 中文：落地挤压时身体会变宽，手要同步外推，否则会被身体边缘「吃掉」。
        // 取 `max(0.0)` 是因为拉长（`body_sx < 1`）时不需要把手往里收。
        let body_expand_push = (self.body_sx.value - 1.0).max(0.0) * 0.90;

        // Node 1: Left floating hand
        // 中文：左手在单位空间中的局部位置 = 静止位（含外推）+ 弹簧偏移；
        // 再用 `follow_rot` 绕身体中心旋转到世界空间（手位置本身不参与身体缩放）。
        let lh_local_x = (-HAND_REST_X - body_expand_push) + self.lh_dx.value;
        let lh_local_y = HAND_REST_Y + self.lh_dy.value;
        let lh_world_x = cx + (lh_local_x * fc - lh_local_y * fs) * u;
        let lh_world_y = cy + (lh_local_x * fs + lh_local_y * fc) * u;
        let left_hand = Affine2D::srt(
            u * self.lh_sx,
            u * self.lh_sy,
            follow_rot + self.lh_rot.value,
            lh_world_x,
            lh_world_y,
        );

        // Node 2: Right floating hand
        // 中文：右手与左手结构完全对称，只是静止水平位置取正号。
        let rh_local_x = (HAND_REST_X + body_expand_push) + self.rh_dx.value;
        let rh_local_y = HAND_REST_Y + self.rh_dy.value;
        let rh_world_x = cx + (rh_local_x * fc - rh_local_y * fs) * u;
        let rh_world_y = cy + (rh_local_x * fs + rh_local_y * fc) * u;
        let right_hand = Affine2D::srt(
            u * self.rh_sx,
            u * self.rh_sy,
            follow_rot + self.rh_rot.value,
            rh_world_x,
            rh_world_y,
        );

        // External VFX anchors outside Xiaoyu's head (keeps body silhouette 100% untouched)
        // 中文：特效锚点用身体矩阵变换一个位于轮廓外的单位坐标点，
        // 这样它会自动跟随身体的倾斜与缩放，且永远落在轮廓之外。
        let fx_top_right = body.transform_point(1.12, -0.82);

        SolvedRig {
            unit_dip: u,
            body,
            left_hand,
            right_hand,
            body_center: (cx, cy),
            fx_top_right,
            gaze: (self.gaze_x.value, self.gaze_y.value),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验身体落地挤压（变宽变扁）时，双手内侧边缘仍在身体轮廓之外——
    /// 悬浮手一旦与身体重叠，视觉上就变成「粘在身上」，失去漂浮感。
    #[test]
    fn hands_remain_floating_outside_body_even_under_landing_squash() {
        let mut rig = XiaoyuRig::new();
        let target = RigPoseTarget {
            body_sx: 1.24,
            body_sy: 0.80,
            ..Default::default()
        };
        rig.snap_to(&target);
        let solved = rig.solve_current(100.0, 20.0, 0.0, 0.0, 10.0);

        // 身体右边缘 vs 右手最内侧点。
        let body_right_edge = solved.body.transform_point(BODY_HALF_W, 0.0).0;
        let right_hand_inner_edge = solved.right_hand.transform_point(-HAND_RADIUS_X, 0.0).0;
        assert!(
            right_hand_inner_edge > body_right_edge,
            "right hand should stay floating outside body: hand_inner={right_hand_inner_edge:.2} vs body_right={body_right_edge:.2}"
        );

        // 左侧同理，取对称点。
        let body_left_edge = solved.body.transform_point(-BODY_HALF_W, 0.0).0;
        let left_hand_inner_edge = solved.left_hand.transform_point(HAND_RADIUS_X, 0.0).0;
        assert!(
            left_hand_inner_edge < body_left_edge,
            "left hand should stay floating outside body: hand_inner={left_hand_inner_edge:.2} vs body_left={body_left_edge:.2}"
        );
    }

    /// 校验身体快速右移时，右手在首帧仍落后于理想静止位置（存在二级惯性），
    /// 这是「悬浮手被身体甩着走」观感的核心，删掉滞后逻辑会让动画变得僵硬。
    #[test]
    fn floating_hands_exhibit_secondary_inertia_when_body_moves_rapidly() {
        let mut rig = XiaoyuRig::new();
        let mut target = RigPoseTarget::default();
        rig.snap_to(&target);

        // Rapid rightward hop
        // 中文：一帧内从 0 跳到 12 DIP，相当于一次很快的位移，用于触发滞后。
        target.body_x = 12.0;
        let solved = rig.step_and_solve(1.0 / 60.0, &target, 100.0, 20.0, 10.0);
        // Right hand should lag slightly behind its rest offset (+1.32 * 10 = +13.2 from body_x)
        let ideal_rh_x = 100.0 + 12.0 + HAND_REST_X * 10.0;
        assert!(
            solved.right_hand.dx < ideal_rh_x,
            "expected inertial trail behind rightward move: {} < {}",
            solved.right_hand.dx,
            ideal_rh_x
        );
    }
}
