//! # 弹簧与缓动数学（纯 Rust，无平台依赖）
//!
//! 本模块是整个动画系统的心脏，但它是**纯计算**的：不碰 Win32、不持有全局状态，
//! 因此可以独立编译与测试（见文件末尾的 `#[cfg(test)]`）。
//!
//! 核心是 [`Spring`]：一个「解析式阻尼弹簧」（analytic damped spring）。
//! 与常见的「每帧用欧拉法积分」不同，它直接求出任意时刻的**闭式解**。
//! 好处是帧率从 60Hz 变到 240Hz 时，动画轨迹几乎完全一致 —— 见测试
//! `retarget_keeps_velocity_and_matches_across_frame_rates`。
//!
//! 数学背景：欠阻尼简谐振子
//! ```text
//! x'' + 2ζω·x' + ω²·x = 0
//! ```
//! ω 是固有角频率，ζ 是阻尼比。当 ζ < 1 时解是「指数衰减 × 余弦振荡」，
//! 这正好对应结构体里的两个私有字段：`decay`（衰减率）和 `oscillation`（振荡角频率）。

/// Analytic damped spring for Dynamic Island morphing.
///
/// 一维阻尼弹簧。灵动岛里每一个可动画的标量（宽度、高度、圆角半径、透明度……）
/// 都对应一个 `Spring`：先 [`set_target`](Spring::set_target) 设定目标，
/// 再每帧 [`update`](Spring::update) 推进，直到 [`is_active`](Spring::is_active)
/// 返回 `false` 表示已经静止。
#[derive(Debug, Clone, Copy)]
pub struct Spring {
    /// 当前值，也就是这一帧真正用于渲染的数值
    pub value: f32,
    /// 当前速度（单位/秒）。保留速度是为了「重新设目标」时不跳变（保持动量）
    pub velocity: f32,
    /// 目标值，弹簧最终会收敛到这里
    pub target: f32,
    /// 固有角频率 ω = √stiffness，决定动画「快慢」
    frequency: f32,
    /// 指数衰减率 ζω，决定振幅衰减得多快
    decay: f32,
    /// 振荡角频率 ω√(1-ζ²)，决定回弹摆动的周期；为 0 表示临界/过阻尼（不摆动）
    oscillation: f32,
}

impl Spring {
    /// 创建弹簧。`initial` 是初始值，`stiffness` 控制快慢，`bounce` 控制回弹强度（0 = 不回弹）。
    ///
    /// 这里先用全零字段构造，再调用 [`set_tuning`](Spring::set_tuning) 计算派生参数——
    /// 因为 `frequency`/`decay`/`oscillation` 都依赖 stiffness 与 bounce，分开写更清晰。
    pub fn new(initial: f32, stiffness: f32, bounce: f32) -> Self {
        let mut spring = Self {
            value: initial,
            velocity: 0.0,
            target: initial,
            frequency: 0.0,
            decay: 0.0,
            oscillation: 0.0,
        };
        spring.set_tuning(stiffness, bounce);
        spring
    }

    /// 重新设置刚度与回弹，并重算三个派生参数。
    ///
    /// 注意：改参数**不会**清零 `value`/`velocity`，所以可以在动画途中平滑地切换手感。
    pub fn set_tuning(&mut self, stiffness: f32, bounce: f32) {
        // Stiffness controls the natural frequency. Bounce reduces the damping ratio.
        // 刚度决定固有频率；回弹量等价于「降低阻尼比」——阻尼比越小，摆动越明显。
        self.frequency = stiffness.sqrt();
        let damping_ratio = 1.0 - bounce;
        self.decay = self.frequency * damping_ratio;
        self.oscillation = self.frequency * (1.0 - damping_ratio * damping_ratio).sqrt();
    }

    /// 设定新目标。只改 `target`，不动当前 `value`/`velocity`，因此过渡是连续的。
    pub fn set_target(&mut self, target: f32) {
        self.target = target;
    }

    /// 立即吸附到目标并清零速度（用于关闭动画，或不可见时直接归位）。
    pub fn snap_to_target(&mut self) {
        self.value = self.target;
        self.velocity = 0.0;
    }

    /// 判断弹簧是否还在运动。
    ///
    /// 两个条件任一满足即算「活跃」：位移超过容差，或速度超过 `容差 × 频率`。
    /// 用速度阈值兜底，避免「恰好经过目标点但速度很大」时被误判为静止。
    pub fn is_active(&self, tolerance: f32) -> bool {
        (self.value - self.target).abs() >= tolerance
            || self.velocity.abs() >= tolerance * self.frequency
    }

    /// Evaluates the exact step from the current position and velocity, including after retargets.
    ///
    /// 推进 `dt` 秒，返回推进后是否仍在运动。
    /// 位移与速度都直接使用欠阻尼振子的解析解，所以步长多大都不会「炸」，只是精度不同。
    /// 若推进后已进入静止阈值，则顺手吸附到目标，消除残余抖动。
    pub fn update(&mut self, dt: f32, tolerance: f32) -> bool {
        if self.is_active(tolerance) {
            let displacement = self.value - self.target;
            // e^(-ζω·dt)：这一帧的指数衰减因子
            let decay = (-self.decay * dt).exp();
            // 振荡项；过阻尼时 oscillation == 0，退化为线性项 (dt, 1.0)
            let (sine_over_frequency, cosine) = if self.oscillation > 0.0 {
                let (sine, cosine) = (self.oscillation * dt).sin_cos();
                (sine / self.oscillation, cosine)
            } else {
                (dt, 1.0)
            };
            // 解析解：x(t) = target + e^(-ζωt)·[x₀cos(ω_d·t) + (v₀+ζωx₀)·sin(ω_d·t)/ω_d]
            self.value = self.target
                + decay
                    * (displacement * cosine
                        + (self.velocity + self.decay * displacement) * sine_over_frequency);
            // 对时间求导得到速度的解析解，保证每一步都自洽（不会产生能量漂移）
            self.velocity = decay
                * (self.velocity * cosine
                    - (self.decay * self.velocity
                        + self.frequency * self.frequency * displacement)
                        * sine_over_frequency);
        }
        let active = self.is_active(tolerance);
        if !active {
            self.snap_to_target();
        }
        active
    }
}

/// 把数值夹到 `[0, 1]`。
#[inline]
pub fn clamp01(v: f32) -> f32 {
    v.clamp(0.0, 1.0)
}

/// 线性插值：`t=0` 返回 `a`，`t=1` 返回 `b`。调用方需保证 `t ∈ [0,1]`。
#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

/// 平滑阶跃（smoothstep）：在 `[edge0, edge1]` 内用 3t²-2t³ 做 S 形过渡。
/// 首尾一阶导为 0，常用来让动画「起步和收尾都很软」。
#[inline]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    let t = clamp01((x - edge0) / (edge1 - edge0));
    t * t * (3.0 - 2.0 * t)
}

#[cfg(test)]
mod tests {
    use super::Spring;

    /// 验证：改变 bounce 只影响回弹幅度，不影响固有频率；且最终一定收敛到目标。
    #[test]
    fn bounce_changes_overshoot_without_changing_the_natural_frequency() {
        let mut smooth = Spring::new(0.0, 290.0, 0.0);
        let mut bouncy = Spring::new(0.0, 290.0, 0.34);
        // 两者固有频率应完全一致（bounce 只改阻尼比）
        assert_eq!(smooth.frequency, bouncy.frequency);
        smooth.set_target(1.0);
        bouncy.set_target(1.0);
        let mut peak = 1.0_f32;
        for _ in 0..280 {
            smooth.update(1.0 / 280.0, 0.0001);
            bouncy.update(1.0 / 280.0, 0.0001);
            // 无回弹的弹簧永远不应冲过目标
            assert!(smooth.value <= 1.0);
            peak = peak.max(bouncy.value);
        }
        // 有回弹的弹簧应冲过头约 6%~7%
        assert!((1.06..1.07).contains(&peak));
        assert_eq!(bouncy.value, 1.0);
        assert_eq!(bouncy.velocity, 0.0);
    }

    /// 验证两个关键性质：
    /// 1. 重新设目标时不改变当前值/速度（连续、不跳变）；
    /// 2. 60Hz 与 240Hz 的推进结果一致（解析解与帧率无关）。
    #[test]
    fn retarget_keeps_velocity_and_matches_across_frame_rates() {
        let mut coarse = Spring::new(28.0, 290.0, 0.34);
        // Spring 实现了 Copy，这里是一次位拷贝
        let mut fine = coarse;
        for target in [142.0, 28.0] {
            let before = (coarse.value, coarse.velocity);
            coarse.set_target(target);
            fine.set_target(target);
            // set_target 不得触碰 value/velocity
            assert_eq!((coarse.value, coarse.velocity), before);
            for _ in 0..6 {
                coarse.update(1.0 / 60.0, 0.05);
                // 同样的时长，用 4 个 1/240 秒的小步推进
                for _ in 0..4 {
                    fine.update(1.0 / 240.0, 0.05);
                }
            }
            assert!((coarse.value - fine.value).abs() < 0.001);
            assert!((coarse.velocity - fine.velocity).abs() < 0.002);
        }
    }
}
