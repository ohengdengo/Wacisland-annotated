//! 小雨（Xiaoyu）助手的表情目录与运行时表情驱动。
//!
//! 架构位置：`xiaoyu::motion`（状态机）决定「此刻应该是什么表情」，
//! 本模块负责表情枚举本身、表情附属的装饰特效映射（[`AccentVfx`]），
//! 以及逐帧推进的眨眼/过渡/特效动画状态（[`ExpressionState`]）。
//!
//! 关键设计与坑：
//! - 全部接口都是零堆分配的：表情标题返回 `&'static str`，特效映射返回 `Copy` 枚举，
//!   逐帧 `update` 只改本地标量。小雨是常驻桌面挂件，任何逐帧分配都会累积成内存抖动。
//! - 眨眼的随机性由调用方传入 `rng_unit`（`[0,1)`）驱动，模块内不持有随机源，
//!   便于测试复现与保持无状态。
//! - `eye_openness` 是「过渡挤压」与「眨眼」两条动画曲线的最小值，
//!   因此任何时刻都不会出现两条曲线叠加后眼睛「反向睁开」的问题。
/// Rich expression catalog for Xiaoyu Assistant.
/// Combines the exact prototype (`Neutral`), all 6 minimalist facial expressions from the reference sheet,
/// and expressive emotional states paired with external SVG/vector accent props that never alter Xiaoyu's silhouette.
/// 中文：表情全集。每个变体都注明了原型/参考图出处与配套特效，
/// 新增表情时记得同步 `accent_vfx` / `expanded_title_zh` 里的 `match`（编译器会提醒非穷尽）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Expression {
    /// Exact prototype look: classic vertical dark capsule eyes + natural periodic blinking.
    /// 中文：默认神情——竖长胶囊眼 + 自然眨眼。
    Neutral,
    /// Reference #2: friendly vertical pill eyes + gentle small curved smile.
    /// 中文：友好微笑。
    Happy,
    /// Reference #3: cheerful wide beaming smile + lively eyes + soft sparkles.
    /// 中文：开怀大笑，配闪光。
    BigSmile,
    /// Reference #1 & #4: relaxed / slightly smug half-lidded flat-top eyes + tiny `u` smile.
    /// 中文：惬意/小得意，半眯眼。
    Smug,
    /// Reference #6: big wide glossy gleaming eyes with white highlight rings + tiny smile + twinkling stars.
    /// 中文：两眼放光，配闪烁星点。
    Sparkle,
    /// Furrowed slanted brows + narrowed eyes + small frown + pulsing coral-red anger vein at upper-right.
    /// 中文：生气，配头顶跳动的怒气筋。
    Angry,
    /// Reference #5: droopy downcast half-lidded eyes + upside-down frown arc + falling sky-blue raindrops.
    /// 中文：难过，配下落雨滴。
    Sad,
    /// Flat deadpan horizontal/half-lidded eyes + tiny flat line mouth + sliding sweat drop at upper-right.
    /// 中文：无语，配汗滴。
    Speechless,
    /// Tall wide O-eyes + tiny `o` mouth + crisp popping `!` exclamation mark (great for jump-scare entrance!).
    /// 中文：惊讶，配感叹号——入场惊吓动画的常用表情。
    Surprised,
    /// Gently closed curved eyelids (`︶ ︶`) + rising fading `Z z` letters.
    /// 中文：睡着，配上浮的 Z z。
    Sleepy,
    /// Waking up yawn: squeezed sleepy eyelids + smoothly opening/closing wide oval yawn mouth.
    /// 中文：打哈欠（苏醒过渡）。
    Yawn,
    /// Cute glancing half-squint eyes + tiny smile + rosy cheek blushes + rising mini heart.
    /// 中文：害羞，配腮红与小爱心。
    Shy,
    /// Asymmetric curious eyes (one slightly wider/raised) + subtle tilt + bobbing `?` mark at upper-right.
    /// 中文：好奇，配头顶晃动的问号。
    Curious,
    /// Beaming crescent happy eyes (`◠ ◠`) + rosy cheeks + floating twin hearts.
    /// 中文：喜欢，配双爱心。
    Love,
    /// Energetic squeezed `> <` eyes + cheerful grin + playful sparkle burst.
    /// 中文：俏皮，配闪光爆发。
    Playful,
}

/// External decorative prop drawn around Xiaoyu's head without modifying its body or hand silhouette.
/// 中文：外部装饰特效。约定：所有特效都绘制在身体轮廓**之外**，
/// 这样无论表情怎么变，小雨的剪影都保持稳定，不会让桌面上的视觉重量跳变。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccentVfx {
    /// 无装饰。
    None,
    /// Classic anime anger vein mark (`💢`) pulsing at top-right of head.
    /// 中文：日漫风格怒气筋，位于头顶右上方并做脉动。
    AngerVein,
    /// Gentle blue raindrops falling from above inside the Dynamic Island.
    /// 中文：淡蓝色雨滴，在灵动岛区域内自上而下落。
    Raindrops,
    /// Twinkling 4-point sparkle stars around upper-right / upper-left.
    /// 中文：四角星闪光，分布在头顶两侧。
    Sparkles,
    /// Translucent cyan sweat drop sliding gently down near upper-right temple.
    /// 中文：半透明青色汗滴，沿右侧太阳穴下滑。
    SweatDrop,
    /// Crisp exclamation mark (`!`) popping at top-right.
    /// 中文：感叹号，弹跳出现。
    Exclamation,
    /// Curious question mark (`?`) bobbing gently at top-right.
    /// 中文：问号，轻微上下浮动。
    QuestionMark,
    /// Rising & fading `Z z` letters above head.
    /// 中文：上浮并淡出的 Z z 字母。
    SleepyZzz,
    /// Soft pink floating mini heart(s) drifting upward.
    /// 中文：粉色小爱心，缓缓上飘。
    FloatingHearts,
}

impl Expression {
    /// 返回该表情配套的头顶装饰特效（无配套则为 [`AccentVfx::None`]）。
    ///
    /// 注意：这里的映射是「一个表情一个特效」的硬编码策略，
    /// 若后续要做随机/组合特效，需要把返回值改成集合或加权表。
    pub fn accent_vfx(self) -> AccentVfx {
        match self {
            Self::Neutral | Self::Happy | Self::Smug | Self::Yawn => AccentVfx::None,
            Self::BigSmile | Self::Sparkle | Self::Playful => AccentVfx::Sparkles,
            Self::Angry => AccentVfx::AngerVein,
            Self::Sad => AccentVfx::Raindrops,
            Self::Speechless => AccentVfx::SweatDrop,
            Self::Surprised => AccentVfx::Exclamation,
            Self::Sleepy => AccentVfx::SleepyZzz,
            Self::Shy | Self::Love => AccentVfx::FloatingHearts,
            Self::Curious => AccentVfx::QuestionMark,
        }
    }

    /// 该表情是否需要绘制腮红。
    ///
    /// 只在偏「柔软/正向」的表情上出现；生气、无语、惊讶等表情不加腮红，
    /// 否则会削弱情绪辨识度。
    pub fn has_cheek_blush(self) -> bool {
        matches!(self, Self::Happy | Self::BigSmile | Self::Shy | Self::Love | Self::Playful)
    }

    /// 该表情是否允许自然眨眼。
    ///
    /// 睡着、打哈欠、惊讶这类表情的眼睛本身就有特定形状（闭合/圆睁），
    /// 再叠加眨眼会显得错乱，因此被排除在外。
    pub fn supports_natural_blink(self) -> bool {
        matches!(
            self,
            Self::Neutral
                | Self::Happy
                | Self::BigSmile
                | Self::Smug
                | Self::Sparkle
                | Self::Angry
                | Self::Sad
                | Self::Speechless
                | Self::Shy
                | Self::Curious
        )
    }

    /// Short cozy status title shown in the expanded idle card when Xiaoyu is active (zero allocation).
    /// 中文：展开态待机卡片上显示的中文状态标题。返回 `&'static str`，
    /// 渲染时直接当文本使用，不做任何格式化与分配。
    pub fn expanded_title_zh(self) -> &'static str {
        match self {
            Self::Neutral => "小雨助手 · 静静发呆中",
            Self::Happy => "小雨助手 · 心情不错呀",
            Self::BigSmile => "小雨助手 · 超级开心！",
            Self::Smug => "小雨助手 · 有点小得意",
            Self::Sparkle => "小雨助手 · 两眼放光中",
            Self::Angry => "小雨助手 · 哼，有点生气",
            Self::Sad => "小雨助手 · 下起小雨啦",
            Self::Speechless => "小雨助手 · 无语住了...",
            Self::Surprised => "小雨助手 · 吓你一跳！",
            Self::Sleepy => "小雨助手 · 呼呼大睡中",
            Self::Yawn => "小雨助手 · 打了个大哈欠",
            Self::Shy => "小雨助手 · 有点小害羞",
            Self::Curious => "小雨助手 · 好奇观察中",
            Self::Love => "小雨助手 · 给你比个心",
            Self::Playful => "小雨助手 · 俏皮蹦跶中",
        }
    }
}

/// Runtime expression & blink driver (zero heap allocations).
/// 中文：逐帧表情驱动状态机，包含三条互不干扰的子动画：
/// 1) 切表情时的短暂挤压（`transition_open`）；
/// 2) 随机间隔的眨眼（含偶发连眨）；
/// 3) 特效相位计时（`vfx_time`，供雨滴/闪光等循环动画使用）。
/// 三条最终在 `eye_openness` 处合并，取最小值以保证不会互相抵消。
#[derive(Debug, Clone)]
pub struct ExpressionState {
    /// 当前表情。
    pub current: Expression,
    /// Seconds elapsed since switching to `current`.
    /// 中文：当前表情已持续的秒数，切换表情时归零（挤压动画与特效应声复位）。
    pub age: f32,
    /// Continuous phase for VFX animations (raindrops, sparkles, pulse, Zzz, sweat).
    /// 中文：特效循环相位，一直累加不清零，保证切表情时特效不会突然跳位。
    pub vfx_time: f32,
    /// Eye openness multiplier in `[0.08, 1.0]` driven by natural blinks + expression transitions.
    /// 中文：眼睛张开倍率，下限 0.08 而不是 0——完全闭合会让胶囊眼变成一条线，
    /// 保留一点点厚度才符合原型的观感。
    pub eye_openness: f32,
    /// 距离下次眨眼的剩余冷却（秒），归零后开始一次眨眼。
    blink_cooldown: f32,
    /// 当前这次眨眼的已持续时长（秒）。
    blink_elapsed: f32,
    /// 是否正在眨眼。
    blinking: bool,
    /// 本次眨眼结束后是否紧接着再眨一次（模拟真人的偶发连眨）。
    double_blink_pending: bool,
}

impl ExpressionState {
    /// 以指定表情创建状态机。
    ///
    /// 初始冷却设为 2.2 秒：刚出现就眨眼会显得很急躁，
    /// 先让角色「安静地存在一会儿」更符合陪伴型助手的调性。
    pub fn new(initial: Expression) -> Self {
        Self {
            current: initial,
            age: 0.0,
            vfx_time: 0.0,
            eye_openness: 1.0,
            blink_cooldown: 2.2,
            blink_elapsed: 0.0,
            blinking: false,
            double_blink_pending: false,
        }
    }

    /// 切换表情；相同表情不做任何重置（避免上层每帧无脑调用 `set` 导致挤压动画反复播放）。
    pub fn set(&mut self, expr: Expression) {
        if self.current != expr {
            self.current = expr;
            self.age = 0.0;
        }
    }

    /// Advances blink cycle, transition squash, and VFX phase.
    /// 中文：每帧推进一次。`dt` 为帧间隔（秒），`rng_unit` 是 `[0,1)` 的随机数，
    /// 用来决定下次眨眼的间隔与是否连眨——由外部注入以便测试可复现。
    pub fn update(&mut self, dt: f32, rng_unit: f32) {
        // 夹紧 dt：与 rig 一致，避免掉帧时动画一步跳完。
        let dt = dt.clamp(0.0005, 0.05);
        self.age += dt;
        self.vfx_time += dt;

        // Subtle organic blink-squash right when changing expressions (0..0.11s)
        // 中文：切换表情的前 0.11 秒里眼睛先快速眯一下再张开，模拟真实表情切换的「肌肉收缩」，
        // 没有这一小段会显得像贴图硬切。分成「闭合段」与「张开段」两段线性插值。
        let transition_open = if self.age < 0.055 {
            1.0 - (self.age / 0.055) * 0.45
        } else if self.age < 0.12 {
            0.55 + ((self.age - 0.055) / 0.065) * 0.45
        } else {
            1.0
        };

        // Natural blinking timer
        // 中文：眨眼是一个「冷却计时 -> 开始眨眼 (145ms) -> 结束 -> 重置冷却」的小状态机。
        let mut blink_open = 1.0_f32;
        if self.current.supports_natural_blink() {
            if self.blinking {
                self.blink_elapsed += dt;
                const BLINK_DUR: f32 = 0.145;
                if self.blink_elapsed >= BLINK_DUR {
                    // 眨完一次：若标记了连眨就把冷却压到 0.13s，否则随机 2.1~5.5s。
                    self.blinking = false;
                    self.blink_elapsed = 0.0;
                    if self.double_blink_pending {
                        self.double_blink_pending = false;
                        self.blink_cooldown = 0.13;
                    } else {
                        self.blink_cooldown = 2.1 + rng_unit * 3.4;
                    }
                } else {
                    // Smooth symmetric close-open curve
                    // 中文：用正弦半周期做「闭-开」对称缓动，比线性插值自然得多；
                    // 乘 0.92 表示最多闭合到 8% 张开度，而不是完全闭合。
                    let t = self.blink_elapsed / BLINK_DUR;
                    let close = (t * std::f32::consts::PI).sin();
                    blink_open = (1.0 - close * 0.92).max(0.08);
                }
            } else {
                self.blink_cooldown -= dt;
                if self.blink_cooldown <= 0.0 {
                    // 22% 概率触发连眨，让节奏不至于像节拍器一样规律。
                    self.blinking = true;
                    self.blink_elapsed = 0.0;
                    self.double_blink_pending = rng_unit < 0.22;
                }
            }
        } else {
            // 该表情不支持眨眼：立刻结束可能残留的眨眼状态，防止切回来时眼睛卡在闭合态。
            self.blinking = false;
            self.blink_elapsed = 0.0;
        }

        // 取最小值合并两条曲线：任一条想闭眼就闭眼，不会出现相加导致的过闭。
        self.eye_openness = transition_open.min(blink_open).clamp(0.08, 1.0);
    }

    /// Pop-in entrance factor `0..1` for the current expression's accent VFX.
    /// 中文：特效的「弹入」系数，`0 -> 1` 并允许轻微过冲（最高 1.15），
    /// 让怒气筋/感叹号之类的装饰有「啪」地弹出来的可爱感。
    #[inline]
    pub fn vfx_pop(&self) -> f32 {
        let t = (self.age / 0.22).clamp(0.0, 1.0);
        // Overshooting ease-out back curve for snappy cute prop pop-in
        // 中文：标准 back-out 缓动（三次项 + 二次项），末段冲过 1.0 再回落，产生弹性收束。
        let u = t - 1.0;
        let back = 1.0 + 2.4 * u * u * u + 1.4 * u * u;
        back.clamp(0.0, 1.15)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验 4 秒内至少眨眼一次，且张开倍率始终落在合法区间内。
    #[test]
    fn natural_blink_closes_and_reopens_smoothly() {
        let mut state = ExpressionState::new(Expression::Neutral);
        let mut min_open = 1.0_f32;
        // 跑 240 帧（≈4 秒，60FPS），用确定性伪随机序列喂 rng_unit。
        for i in 0..240 {
            state.update(1.0 / 60.0, ((i * 37) % 100) as f32 / 100.0);
            min_open = min_open.min(state.eye_openness);
        }
        assert!(min_open < 0.25, "expected at least one blink within 4 seconds, min_open={min_open}");
        assert!(state.eye_openness <= 1.0 && state.eye_openness >= 0.08);
    }

    /// 校验负面/中性表情到特效的映射没有串位。
    #[test]
    fn anger_and_sad_expressions_map_to_expected_vfx() {
        assert_eq!(Expression::Angry.accent_vfx(), AccentVfx::AngerVein);
        assert_eq!(Expression::Sad.accent_vfx(), AccentVfx::Raindrops);
        assert_eq!(Expression::Speechless.accent_vfx(), AccentVfx::SweatDrop);
        assert_eq!(Expression::Sparkle.accent_vfx(), AccentVfx::Sparkles);
        assert_eq!(Expression::Sleepy.accent_vfx(), AccentVfx::SleepyZzz);
    }
}
