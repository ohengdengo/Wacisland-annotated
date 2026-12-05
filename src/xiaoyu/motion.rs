//! 虚拟角色「小雨」的行为导演模块（Motion Director）。
//!
//! 本模块是整个小雨动画系统的“大脑”：它不负责像素绘制，只负责*决策*与*姿态求解*，
//! 每帧产出一个不可变的 `XiaoyuFrame` 快照交给渲染层（`render.rs`）与灵动岛渲染器使用。
//!
//! 职责分层：
//! - 生命周期状态机 `XiaoyuLifecycle`：控制显隐（Hidden / Entering / Active / Exiting）；
//! - 自主行为编排：呼吸、踱步、跳跃、生气、害羞、困倦等十几种动作（`ActionKind`）；
//! - 情绪惯性：`PetMood` 每隔数十秒缓慢漂移，让表现更像“有心情的活物”而非随机播放器；
//! - 互动节奏：首次进入的自我介绍、按时段问候、周期性陪伴闲聊、一分钟无操作后入睡；
//! - 形态统一：`frame_for_unified_morph` 把紧凑态与展开态按 `morph_t` 连续插值。
//!
//! 设计约定（改动本文件时请务必遵守）：
//! - 控制器内部只保存“意图坐标”（紧凑胶囊局部 DIP 单位），真正的屏幕坐标由
//!   `frame_for_unified_morph` 在每帧根据胶囊实时位置/宽度换算，因此展开收起不会跳变；
//! - 所有随机性都走确定性的 `TinyRng`（xorshift64），方便单元测试复现；
//! - `tick` 只推进状态，绝不渲染；`frame_*` 是纯读取函数，不修改内部状态。
use std::f32::consts::PI;

use crate::physics::{clamp01, lerp, smoothstep};
use crate::xiaoyu::expression::{Expression, ExpressionState};
use crate::xiaoyu::rig::{HandTarget, RigPoseTarget, SolvedRig, XiaoyuRig};

/// Compact resting pill dimensions for Xiaoyu Assistant (sleek 28dp height matching media compact).
/// 紧凑态（收起胶囊）下小雨默认休息时的标称宽度（dp）。
/// 注意：这是“标称值”，实际宽度由灵动岛弹簧动画驱动，可临时拉宽到约 200dp 用于聊天字幕。
pub const XIAOYU_COMPACT_REST_W: f32 = 124.0;
/// 紧凑胶囊的高度，直接复用灵动岛的紧凑高度，保证两套系统不会出现像素级错位。
pub const XIAOYU_COMPACT_H: f32 = crate::island::COMPACT_PILL_H;
/// 展开态卡片的高度（dp）。展开后小雨的舞台更高，可以尽情跳跃拉伸。
pub const XIAOYU_EXPANDED_H: f32 = 72.0;
/// 紧凑态下 1 个“骨骼单位”对应的屏幕 DIP 长度，骨骼动效全部以此为单位做等比缩放。
pub const XIAOYU_COMPACT_UNIT_DIP: f32 = 8.4;
/// 展开态下的骨骼单位长度，比紧凑态大，角色会被整体放大以获得更近的展示效果。
pub const XIAOYU_EXPANDED_UNIT_DIP: f32 = 13.4;

/// Seconds of no user interaction with the Dynamic Island before Xiaoyu curls up to sleep.
/// 无人交互多少秒后小雨会自动蜷缩入睡（随后还会醒来打哈欠、伸懒腰并主动搭话）。
pub const INACTIVITY_SLEEP_SECS: f32 = 60.0;

/// 入场风格枚举：决定小雨以何种“戏剧化”方式钻进灵动岛。
///
/// 三种风格共享同一状态机入口（`XiaoyuLifecycle::Entering`），
/// 但时长、起始坐标、关键帧曲线完全不同，全部在 `eval_entering` 内分派。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnterStyle {
    /// 从裁剪边下沿猛地窜上来，先是一脸“!”的惊吓表情，随后破涕为笑——出场约 0.96s。
    /// Explosively leaps up from outside the clipped bottom rim with a startled `!`, then beams!
    JumpScare,
    /// 先慢慢把脑袋和眼睛探出下边缘，鬼鬼祟祟左右张望，再轻快跳进来——节奏最慢（1.88s）。
    /// Slowly peeks dome & eyes over the bottom edge, looks left & right furtively, then hops in!
    SneakCrawl,
    /// 从左侧或右侧裁剪边界横向探头，然后一路小跳滑进岛内。
    /// `from_left` 为真表示从左边缘进入，为假则从右边缘进入。
    /// Peeks horizontally from the left or right clipped edge, then scoots happily inside!
    SlidePeek { from_left: bool },
}

/// 退场风格枚举：用户切走闲置显示项时，小雨如何离开。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitStyle {
    /// 先下蹲蓄力（挤压形变），然后沿抛物线欢快地跃出画面。`to_right` 决定跳跃方向。
    /// Quick anticipation crouch followed by a joyful parabolic leap right out of the clipped island!
    LeapOut { to_right: bool },
    /// 先挥手道别，再顺着下边缘缓缓沉下去，像躲进被窝一样离场。
    /// Cute goodbye wave, then smoothly sinks below the clipped bottom rim!
    SneakOut,
}

/// 宠物情绪（内部状态，不对外暴露）。
///
/// 情绪本身不直接产生动画，而是作为“采样权重”影响两件事：
/// 1) 闲置时挑选哪一档表情（见 `eval_active` 中的 `rest_expr`）；
/// 2) 挑选下一段表情动作时的候选动作池（见 `pick_next_action` 中的 `pool`）。
/// 大约每 24~48 秒按权重重新抽样一次，形成缓慢的情绪惯性。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PetMood {
    /// 平静：动作幅度最小，偏好呼吸与发呆。
    Calm,
    /// 愉悦：偏好跳跃、害羞、伸懒腰等正向动作。
    Cheerful,
    /// 好奇：偏好张望、惊讶、无语呆滞。
    Curious,
    /// 顽皮：偏好跳跃、得意摇摆。
    Playful,
    /// 赌气：偏好跺脚、叹气等负向动作。
    Pouty,
}

/// 苏醒后续动作队列：把“打哈欠 → 伸懒腰 → 搭话”串成一个不可打断的小序列。
///
/// 之所以单独建模（而不是用普通 `ActionKind` 串起来），是因为这些阶段需要跨动作携带上下文，
/// 例如“醒来后的第一句话”必须走 `pick_post_sleep_chat` 而不是普通闲聊池。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WakeFollowUp {
    /// 没有待执行的后续动作。
    None,
    /// 下一步先伸懒腰，再进入搭话。
    StretchThenChat,
    /// 下一步直接搭话。
    ChatNow,
}

/// 活跃阶段的具体动作种类，由 `pick_next_action` 每隔一段时间重新挑选。
///
/// 这是一个“带数据变体”的枚举：`Wander` / `WaveGreet` 需要记住起点与终点，
/// 否则动作切换瞬间角色会因为重新采样目标坐标而发生位置跳变。
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ActionKind {
    /// 原地呼吸：默认的“空闲”动作，也承担动作之间的过渡落点。
    IdleBreathe,
    /// 横向踱步：`from_x` 为起点、`to_x` 为终点（紧凑胶囊局部坐标）。
    Wander { from_x: f32, to_x: f32 },
    /// 挥手打招呼并展示聊天字幕：`from_x` 是挥手前的站位，结束后会柔和回中。
    WaveGreet { from_x: f32 },
    /// 开心连跳。
    JoyJump,
    /// 生气跺脚（带高频抖动）。
    AngryStomp,
    /// 失落叹气。
    SadSigh,
    /// 好奇张望。
    CuriousLook,
    /// 深度睡眠（一分钟无交互后进入）。
    DeepSleep,
    /// 醒来打哈欠。
    WakeYawn,
    /// 伸懒腰。
    Stretch,
    /// 害羞扭动。
    ShyWiggle,
    /// 无语僵住。
    SpeechlessFreeze,
    /// 得意摇摆。
    SmugGroove,
}

/// 小雨生命周期状态机（核心状态机）。
///
/// 迁移路径严格单向循环：
/// `Hidden → Entering(style) → Active → Exiting(style) → Hidden`
///
/// 关键设计点：
/// - `Entering` / `Exiting` **带数据变体**，把“用哪种风格进出”这一决策固化在状态里，
///   避免外部再传一遍 style 参数，也避免每帧重新抽样导致动画中途变脸；
/// - 只有 `Active` 状态才允许做横向上限钳制（`frame_for_unified_morph` 里判断），
///   因为进出场时角色*故意*要越过裁剪边界，钳制会破坏演出效果；
/// - `Hidden` 是唯一允许“不推进时间”的状态，`tick` 一开始就直接 return。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XiaoyuLifecycle {
    /// 完全隐藏：不渲染、不推进动画。
    Hidden,
    /// 进场动画中，携带本次使用的进场风格。
    Entering(EnterStyle),
    /// 活跃：正常自主行为阶段。
    Active,
    /// 退场动画中，携带本次使用的退场风格。
    Exiting(ExitStyle),
}

/// 聊天字幕的“逐字符波浪”阶段，用于驱动迷你胶囊里的文字逐个弹入/剥离。
///
/// 渲染侧只认这个阶段 + `chat_wave_elapsed`，自行计算每个字的延迟与偏移，
/// 因此本模块不必知道文字排版细节，只需要把时间轴整理干净。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum XiaoyuChatWave {
    /// 没有字幕（或字幕已完全消失）。
    None,
    /// 逐字符弹入中。
    /// Per-character spring wave rising in (`elapsed` in seconds from wave start).
    Entering,
    /// 稳定可读的停留期。
    /// Fully settled crisp reading hold.
    Holding,
    /// 逐字符向上剥离中。
    /// Per-character C1 wave peeling upward out (`elapsed` in seconds from exit start).
    Exiting,
}

/// 每帧交给渲染层的**不可变**快照。
///
/// 之所以做成纯数据快照而非“让渲染层反向查询控制器”，是为了：
/// - 零分配：全部字段都是 `Copy`，`Option<&'static str>` 不持有堆内存；
/// - 线程/时机安全：渲染线程拿到的这一帧数据在整个绘制过程中保持一致，
///   不会出现“画到一半控制器又 tick 了一次”的撕裂。
///
/// Snapshot passed to `IslandRenderer` for zero-allocation GPU drawing.
/// Represents ONE single continuous Xiaoyu across compact, morphing, and expanded states.
#[derive(Debug, Clone, Copy)]
pub struct XiaoyuFrame {
    /// 当前是否需要绘制（`Hidden` 时为 false）。
    pub visible: bool,
    /// 已求解完成的骨骼姿态（各关节最终屏幕坐标）。
    pub rig: SolvedRig,
    /// 当前表情枚举。
    pub expression: Expression,
    /// 眼睛开合度 0..1（睡觉/眨眼时降低）。
    pub eye_openness: f32,
    /// 特效动画时间轴（供 VFX 着色器使用）。
    pub vfx_time: f32,
    /// 特效弹出强度 0..1（例如感叹号、爱心、星星的爆出程度）。
    pub vfx_pop: f32,
    /// 紧凑态下要显示的字幕文本（若有）。
    pub greeting: Option<&'static str>,
    /// 展开态下要显示的字幕文本（若有），与紧凑态字幕互相独立。
    pub expanded_greeting: Option<&'static str>,
    /// 字幕逐字符波浪的当前阶段。
    pub chat_wave: XiaoyuChatWave,
    /// 波浪阶段内已流逝的秒数，供渲染层计算逐字延迟。
    pub chat_wave_elapsed: f32,
}

/// 极简确定性伪随机数发生器（xorshift64），为自主行为提供随机性。
///
/// 为什么不直接用系统随机：行为导演需要**可复现**——同一个 seed 跑同样的 tick 序列，
/// 得到的表情与走位必须完全一致，否则单元测试与 GPU 基准都会抖动。
/// 这里只用三行移位异或，无任何依赖，代价极低（每次 tick 只取一两个随机数）。
///
/// Deterministic zero-dependency xorshift64 PRNG for rich autonomous behaviors.
struct TinyRng(u64);

impl TinyRng {
    /// 构造随机数发生器；seed 为 0 时会替换成一个固定的非零常量，
    /// 因为 xorshift64 的状态一旦为 0 就永远输出 0（会退化成“没有随机性”）。
    fn new(seed: u64) -> Self {
        Self(if seed == 0 { 0x9E37_79B9_7F4A_7C15 } else { seed })
    }

    /// 推进一次内部状态并返回 64 位随机值（xorshift64 的三个标准移位步）。
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// 返回 [0, 1) 的均匀浮点数：取高 24 位（f32 尾数宽度）避免精度浪费。
    fn unit(&mut self) -> f32 {
        ((self.next_u64() >> 40) as f32) / ((1u32 << 24) as f32)
    }

    /// 返回 [lo, hi) 区间的均匀浮点数，用于时长、坐标、阈值等范围采样。
    fn range(&mut self, lo: f32, hi: f32) -> f32 {
        lo + (hi - lo) * self.unit()
    }

    /// 返回 [0, len) 的随机下标；`len <= 1` 时直接返回 0（避免取模除零与无意义抽样）。
    fn index(&mut self, len: usize) -> usize {
        if len <= 1 {
            return 0;
        }
        (self.next_u64() as usize) % len
    }
}

/// 小雨助手的完整自主行为导演。
///
/// 一个控制器实例 = 一只小雨。它持有状态机、骨骼、表情系统与全部行为计时器，
/// 外部只需要按帧调用 `tick` 推进时间，再调用 `frame_for_unified_morph` 取快照绘制。
///
/// 坐标约定（很重要，改代码前先读）：
/// 所有 `body_*` / `anchor_*` 都是**紧凑胶囊局部坐标**（原点在胶囊中心，y 向下为正，单位 DIP），
/// 而非屏幕坐标。屏幕坐标只在 `frame_*` 输出阶段才由胶囊实时几何换算得出。
///
/// Complete autonomous director for Xiaoyu Assistant:
/// - Manages lifecycle (`Hidden` -> `Entering` -> `Active` -> `Exiting` -> `Hidden`)
/// - Drives the 3-node skeletal rig (`XiaoyuRig`) + 15-expression system (`ExpressionState`)
/// - Simulates organic mood inertia, 1-minute inactivity sleep -> wake yawn -> stretch -> chat
/// - Coordinates time-of-day greetings & continuous periodic companionship chatting
pub struct XiaoyuController {
    /// 当前生命周期状态；决定 `tick` 走哪条求值分支。
    lifecycle: XiaoyuLifecycle,
    /// 三节点骨骼（身体 + 左右手），负责把姿态目标平滑弹簧化并最终求解关节坐标。
    rig: XiaoyuRig,
    /// 表情状态机（含眼睛开合、特效计时），负责表情之间的淡入淡出。
    expr: ExpressionState,
    /// 确定性随机源，所有“随机”决策都从这里取，保证可复现。
    rng: TinyRng,

    // Current body position in COMPACT pill-local DIPs (`x=0` center, `y=0` vertical center)
    /// 站立基准横坐标：踱步结束时会把当前 x 记为新的 `anchor_x`，
    /// 让后续动作（呼吸/跳跃）围绕新站位展开，而不是每次都跳回原点。
    anchor_x: f32,
    /// 本帧身体横向偏移（紧凑局部坐标）。
    body_x: f32,
    /// 本帧身体纵向偏移（紧凑局部坐标，正值向下）。
    body_y: f32,
    /// 当前动作/阶段已流逝时间（秒）。
    phase_elapsed: f32,
    /// 当前动作/阶段总时长（秒）；`eval_*` 用它把进度归一化成 0..1 的 t。
    phase_duration: f32,

    // Active behavior choreography + organic mood inertia
    /// 当前正在表演的动作；`eval_active` 用它分派到对应关键帧曲线。
    action: ActionKind,
    /// 当前情绪，作为动作池与表情选择的软约束。
    mood: PetMood,
    /// 距离下一次情绪漂移还剩多少秒（初始 28 秒，之后在 24~48 秒之间随机重置）。
    mood_timer: f32,
    /// 连续“强表现”动作的计数；达到阈值后强制回到平静动作，防止情绪抽搐式连播。
    consecutive_active_emotes: u8,
    /// 上一次选中的表情动作标签（动作池下标），用于避免同一个表情连续出现两次。
    last_emote_tag: u8,
    /// 自进场以来累计的秒表，供呼吸、摇摆等“永不重置”的周期曲线取相位。
    idle_clock: f32,
    /// 视线目标横坐标（-1..1），会定期随机变化，制造自然的“东张西望”。
    glance_target: f32,
    /// 距离下一次更换视线目标还剩多少秒。
    glance_timer: f32,

    // 1-minute inactivity sleep & wake-up sequence
    /// 连续无交互秒数；达到 `INACTIVITY_SLEEP_SECS` 就进入深度睡眠。
    no_interaction_secs: f32,
    /// 苏醒后待执行的后续动作（打哈欠 → 伸懒腰 → 搭话）。
    wake_follow_up: WakeFollowUp,
    /// 标记“这次醒来是睡够了自然醒还是被叫醒”，决定醒来第一句话从哪个话术池里取。
    woke_from_sleep_chat: bool,

    // Greeting & continuous chat state (synchronized with pill width & per-character wave)
    /// 紧凑态字幕文本；仅在 `WaveGreet` 动作期间会被填充。
    greeting_text: Option<&'static str>,
    /// 展开态字幕文本；与紧凑态字幕彼此独立，互不覆盖。
    expanded_greeting_text: Option<&'static str>,
    /// 上一次展开问候的下标，用于避免连续两次抽到同一句（初始化成 usize::MAX 保证首句必换）。
    last_expanded_idx: usize,
    /// 字幕逐字符波浪的当前阶段，供渲染层决定每个字的入场/退场延迟。
    chat_wave: XiaoyuChatWave,
    /// 波浪阶段内已流逝秒数。
    chat_wave_elapsed: f32,
    /// 是否希望胶囊保持“聊天加宽”状态；置 false 后胶囊会开始收缩回 124dp。
    pill_wants_chat_width: bool,
    /// 聊天时把角色钉在胶囊左缘的插值因子（0=自由漫游，1=完全贴左缘）。
    /// 用浮点插值而非硬切，是为了让角色跟着胶囊宽度弹簧一起滑，不会突然瞬移。
    chat_left_pin: f32,
    /// 距离下一次主动搭话还剩多少秒（睡眠期间暂停倒计时）。
    chat_cooldown: f32,
    /// 本次进场后是否已经做过自我介绍；保证每只小雨进场只自我介绍一次。
    greeted_since_enter: bool,
    /// 上一次聊天文本的 FNV-1a 哈希，用于文本级去重（比下标比较更可靠，因为话术池会混用）。
    last_chat_hash: u64,
}

/// 行为导演的公开接口 + 内部编排实现。
///
/// 方法分成四类：
/// - 构造/查询：`new`、`is_visible`、`active_greeting` 等零副作用读取；
/// - 外部事件：`on_expanded_changed`、`notify_user_activity`、`start_enter`、`start_exit`；
/// - 时间推进：`tick`（唯一会改变“动画进度”的入口）；
/// - 帧输出：`frame_for_unified_morph`、`frame_for_stage`（纯读取，不推进状态）。
impl XiaoyuController {
    /// 构造一只处于 `Hidden` 状态的小雨。
    ///
    /// `seed` 决定这只小雨的全部随机决策序列（走位、表情、话术），同一个 seed 行为完全可复现。
    /// 初始 `body_y = 26.0` 是“藏在胶囊裁剪线下方”的坐标，正是各进场动画的起点。
    pub fn new(seed: u64) -> Self {
        Self {
            lifecycle: XiaoyuLifecycle::Hidden,
            rig: XiaoyuRig::new(),
            expr: ExpressionState::new(Expression::Neutral),
            rng: TinyRng::new(seed),
            anchor_x: 0.0,
            body_x: 0.0,
            body_y: 26.0,
            phase_elapsed: 0.0,
            phase_duration: 1.0,
            action: ActionKind::IdleBreathe,
            mood: PetMood::Calm,
            mood_timer: 28.0,
            consecutive_active_emotes: 0,
            last_emote_tag: 0,
            idle_clock: 0.0,
            glance_target: 0.0,
            glance_timer: 2.5,
            no_interaction_secs: 0.0,
            wake_follow_up: WakeFollowUp::None,
            woke_from_sleep_chat: false,
            greeting_text: None,
            expanded_greeting_text: None,
            last_expanded_idx: usize::MAX,
            chat_wave: XiaoyuChatWave::None,
            chat_wave_elapsed: 0.0,
            pill_wants_chat_width: false,
            chat_left_pin: 0.0,
            chat_cooldown: 1.2,
            greeted_since_enter: false,
            last_chat_hash: 0,
        }
    }

    /// 仅测试用：读取当前生命周期状态，供断言使用。
    #[cfg(test)]
    pub fn lifecycle(&self) -> XiaoyuLifecycle {
        self.lifecycle
    }

    /// 仅测试用：读取当前动作种类，供断言“是否按预期进入睡眠/打哈欠”等。
    #[cfg(test)]
    pub fn current_action(&self) -> ActionKind {
        self.action
    }

    /// 是否需要绘制：除 `Hidden` 之外都算可见（包括正在进场/退场的半透明阶段）。
    pub fn is_visible(&self) -> bool {
        self.lifecycle != XiaoyuLifecycle::Hidden
    }

    /// 是否处于退场动画中；外部据此避免重复触发退场或误判为“已消失”。
    pub fn is_exiting(&self) -> bool {
        matches!(self.lifecycle, XiaoyuLifecycle::Exiting(_))
    }

    /// 当前表情枚举（已包含表情状态机推演出的结果）。
    pub fn current_expression(&self) -> Expression {
        self.expr.current
    }

    /// 紧凑态字幕文本；无字幕时为 `None`。
    pub fn active_greeting(&self) -> Option<&'static str> {
        self.greeting_text
    }

    /// 展开态字幕文本；无字幕时为 `None`。
    pub fn expanded_greeting(&self) -> Option<&'static str> {
        self.expanded_greeting_text
    }

    /// 用户展开/收起灵动岛时的回调。
    ///
    /// 之所以在这里挑一句问候：展开是用户“主动看向小雨”的强信号，属于最值得回应的时刻。
    /// 行为：
    /// - 收起时清空展开字幕并直接返回（收起本身不打扰角色）；
    /// - 隐藏/退场中也返回，避免给看不见的角色准备台词；
    /// - 展开时从话术池随机抽一句，并用 `last_expanded_idx` 避免与上一句重复。
    /// 副作用：会重置无交互计时，并且如果角色在睡觉会被温柔唤醒。
    ///
    /// Called when the user expands or collapses the Dynamic Island while Xiaoyu is active.
    /// Picks a fresh personal greeting when expanded ("Hi~ 还忙吗？", "你总算来看我啦~", etc.).
    pub fn on_expanded_changed(&mut self, expanded: bool) {
        self.notify_user_activity();
        if !expanded {
            self.expanded_greeting_text = None;
            return;
        }
        if !self.is_visible() || self.is_exiting() {
            return;
        }
        const EXPANDED_GREET_POOL: &[(&str, Expression)] = &[
            ("Hi~ 还忙吗？", Expression::Happy),
            ("你总算来看我啦~", Expression::BigSmile),
            ("嘿嘿，近距离看看小雨嘛~", Expression::Sparkle),
            ("嗨呀~ 找小雨有什么事吗？", Expression::Curious),
            ("终于点开我啦，想你了呢~", Expression::Love),
            ("Hi~ 累了就歇一会儿吧", Expression::Happy),
            ("哇，见到你真开心！", Expression::BigSmile),
            ("小雨一直在等你展开呢~", Expression::Shy),
            ("嗨~ 今天过得顺心吗？", Expression::Curious),
            ("来啦来啦，小雨随时待命~", Expression::Playful),
        ];
        let mut idx = self.rng.index(EXPANDED_GREET_POOL.len());
        if idx == self.last_expanded_idx && EXPANDED_GREET_POOL.len() > 1 {
            idx = (idx + 1) % EXPANDED_GREET_POOL.len();
        }
        self.last_expanded_idx = idx;
        let (msg, expr) = EXPANDED_GREET_POOL[idx];
        self.expanded_greeting_text = Some(msg);
        if self.lifecycle == XiaoyuLifecycle::Active && self.action != ActionKind::WakeYawn {
            self.expr.set(expr);
        }
    }

    /// 当前是否应该“撑住胶囊宽度”来显示字幕。
    ///
    /// 注意这个值与字幕文本是**两个独立信号**：`pill_wants_chat_width` 会在波浪退场刚开始时
    /// 就置 false，让胶囊一边收缩、文字一边剥离，两者同步收尾而不是先收胶囊再收字。
    ///
    /// Greeting phrase that should currently hold the compact pill widened.
    /// Releases slightly after wave-out begins so pill contraction and character peel stay in sync.
    pub fn compact_width_greeting(&self) -> Option<&'static str> {
        if self.pill_wants_chat_width {
            self.greeting_text
        } else {
            None
        }
    }

    /// 是否建议以高刷新率驱动（高刷屏上看不出卡顿，但省电屏上会关掉）。
    ///
    /// 判定逻辑：进出场跳跃与逐字波浪过渡期间，位移变化率极高，若用 30/60fps 会明显抖动，
    /// 因此这些阶段返回 true；而静止呼吸阶段变化极慢，降频几乎无感，返回 false 省电。
    /// 参数 `compact_speech_visible` 表示紧凑字幕当前是否可见——字幕不可见时波浪状态无意义。
    ///
    /// True during snappy enter/exit leaps, brief per-character subtitle wave transitions,
    /// and left-rim pin glides so high-refresh monitors stay butter-smooth while settled
    /// states run on low-CPU 60/30 FPS timers.
    pub fn wants_high_refresh(&self, compact_speech_visible: bool) -> bool {
        match self.lifecycle {
            XiaoyuLifecycle::Entering(_) | XiaoyuLifecycle::Exiting(_) => true,
            XiaoyuLifecycle::Active => {
                compact_speech_visible && (matches!(
                    self.chat_wave,
                    XiaoyuChatWave::Entering | XiaoyuChatWave::Exiting
                ) || (self.chat_left_pin > 0.005 && self.chat_left_pin < 0.995))
            }
            XiaoyuLifecycle::Hidden => false,
        }
    }

    /// 通知小雨“用户刚刚有过交互”（悬停、点击、展开、收起）。
    ///
    /// 两件事：重置 1 分钟睡眠倒计时；如果它正睡得香，则立刻切成 `WakeYawn` 并排队一句醒来后的搭话
    /// （`woke_from_sleep_chat = true`，让醒来第一句走“刚睡醒”话术池而不是普通闲聊池）。
    ///
    /// Notifies Xiaoyu that the user interacted with the island (hover, click, expand, collapse).
    /// Resets the 1-minute sleep timer and gently wakes Xiaoyu up if it was deep sleeping!
    pub fn notify_user_activity(&mut self) {
        self.no_interaction_secs = 0.0;
        if self.lifecycle == XiaoyuLifecycle::Active && self.action == ActionKind::DeepSleep {
            self.action = ActionKind::WakeYawn;
            self.phase_elapsed = 0.0;
            self.phase_duration = 2.0;
            self.wake_follow_up = WakeFollowUp::ChatNow;
            self.woke_from_sleep_chat = true;
            self.expr.set(Expression::Yawn);
        }
    }

    /// 立即隐藏，不播放退场动画（例如媒体播放要接管灵动岛，需要马上腾出空间）。
    ///
    /// 这里把所有与“对话/字幕/宽胶囊”相关的字段一并清零，避免下次进场时残留上一轮的台词
    /// 或让胶囊莫名其妙地保持加宽状态。
    ///
    /// Immediately hides Xiaoyu without an exit animation (e.g. when media playback takes over the island).
    pub fn hide_immediately(&mut self) {
        self.lifecycle = XiaoyuLifecycle::Hidden;
        self.greeting_text = None;
        self.expanded_greeting_text = None;
        self.chat_wave = XiaoyuChatWave::None;
        self.chat_wave_elapsed = 0.0;
        self.pill_wants_chat_width = false;
        self.chat_left_pin = 0.0;
        self.greeted_since_enter = false;
        self.wake_follow_up = WakeFollowUp::None;
        self.woke_from_sleep_chat = false;
        self.no_interaction_secs = 0.0;
    }

    /// 开始一次随机进场（`JumpScare` / `SneakCrawl` / 左右 `SlidePeek` 各约 1/3 概率）。
    ///
    /// `compact_pill_w` 用来算本次进场的横向活动范围（花粉式滑入需要知道胶囊半边宽度）。
    /// 想固定风格（例如测试或调试）请用 `start_enter_with_style`。
    ///
    /// Starts a fresh entrance into the Dynamic Island (randomly picking JumpScare, SneakCrawl, or SlidePeek).
    pub fn start_enter(&mut self, compact_pill_w: f32) {
        let style = match self.rng.index(3) {
            0 => EnterStyle::JumpScare,
            1 => EnterStyle::SneakCrawl,
            _ => EnterStyle::SlidePeek {
                from_left: self.rng.unit() < 0.5,
            },
        };
        self.start_enter_with_style(style, compact_pill_w);
    }

    /// 以指定风格开始进场，并把状态机切到 `Entering(style)`。
    ///
    /// 流程：
    /// 1) 把胶囊宽度夹到合法区间，算出可漫游半宽 `half_roam`；
    /// 2) 清空所有“对话/宽胶囊/苏醒”相关状态，保证新一次进场从干净上下文开始；
    /// 3) 按风格设置时长、起始坐标与表情，并 `snap_to` 立即把骨骼摆到起始姿态——
    ///    必须是瞬时吸附而不是弹簧过渡，否则角色会从上一帧的残留姿态滑进来，像“卡顿”。
    ///
    /// 参数 `compact_pill_w`：紧凑胶囊宽度，仅用于计算横向起点与漫游范围。
    pub fn start_enter_with_style(&mut self, style: EnterStyle, compact_pill_w: f32) {
        let safe_w = compact_pill_w.clamp(XIAOYU_COMPACT_REST_W, 240.0);
        let half_roam = roam_half_limit(safe_w);
        self.lifecycle = XiaoyuLifecycle::Entering(style);
        self.phase_elapsed = 0.0;
        self.greeting_text = None;
        self.expanded_greeting_text = None;
        self.chat_wave = XiaoyuChatWave::None;
        self.chat_wave_elapsed = 0.0;
        self.pill_wants_chat_width = false;
        self.chat_left_pin = 0.0;
        self.greeted_since_enter = false;
        self.chat_cooldown = 1.0;
        self.no_interaction_secs = 0.0;
        self.wake_follow_up = WakeFollowUp::None;
        self.woke_from_sleep_chat = false;
        self.consecutive_active_emotes = 0;

        let start_pose = match style {
            EnterStyle::JumpScare => {
                self.phase_duration = 0.96;
                self.anchor_x = self.rng.range(-half_roam * 0.35, half_roam * 0.35);
                self.body_x = self.anchor_x;
                self.body_y = 26.0;
                self.expr.set(Expression::Surprised);
                RigPoseTarget {
                    body_x: self.body_x,
                    body_y: self.body_y,
                    body_sx: 0.84,
                    body_sy: 1.22,
                    left_hand: HandTarget { dx: -0.10, dy: -0.65, rot: -0.4, ..Default::default() },
                    right_hand: HandTarget { dx: 0.10, dy: -0.65, rot: 0.4, ..Default::default() },
                    ..Default::default()
                }
            }
            EnterStyle::SneakCrawl => {
                self.phase_duration = 1.88;
                self.anchor_x = self.rng.range(-half_roam * 0.4, half_roam * 0.4);
                self.body_x = self.anchor_x;
                self.body_y = 25.0;
                self.expr.set(Expression::Curious);
                RigPoseTarget {
                    body_x: self.body_x,
                    body_y: self.body_y,
                    body_sx: 1.05,
                    body_sy: 0.96,
                    left_hand: HandTarget { dx: -0.05, dy: -0.25, ..Default::default() },
                    right_hand: HandTarget { dx: 0.05, dy: -0.25, ..Default::default() },
                    ..Default::default()
                }
            }
            EnterStyle::SlidePeek { from_left } => {
                self.phase_duration = 1.25;
                let dir = if from_left { -1.0 } else { 1.0 };
                let start_x = dir * (safe_w * 0.5 + 22.0);
                self.anchor_x = dir * (half_roam * 0.25);
                self.body_x = start_x;
                self.body_y = 0.0;
                self.expr.set(Expression::Curious);
                RigPoseTarget {
                    body_x: self.body_x,
                    body_y: 0.0,
                    body_rot: -dir * 0.24,
                    gaze_x: -dir * 0.8,
                    ..Default::default()
                }
            }
        };
        self.rig.snap_to(&start_pose);
    }

    /// 开始一次随机退场（约 55% 概率抛物线跃出，否则挥手沉下），并自动朝“离自己更近的一侧”跳。
    ///
    /// 若当前不可见或已在退场中则直接忽略，保证退场不会被打断、也不会重入。
    ///
    /// Starts an exit animation (when user switches idle display mode away from Xiaoyu).
    pub fn start_exit(&mut self) {
        if !self.is_visible() || self.is_exiting() {
            return;
        }
        let style = if self.rng.unit() < 0.55 {
            ExitStyle::LeapOut {
                to_right: self.body_x >= 0.0,
            }
        } else {
            ExitStyle::SneakOut
        };
        self.start_exit_with_style(style);
    }

    /// 以指定风格开始退场，并把状态机切到 `Exiting(style)`。
    ///
    /// 注意这里用 `body_x.clamp(roam_half_limit(REST_W), ...)` 把当前站位拉回紧凑胶囊的合法范围：
    /// 如果角色刚才在展开态的宽舞台上（或正在聊天贴边），直接沿用旧坐标跃出会飞出屏幕外太多。
    /// 同时清空字幕与宽胶囊请求，并按时长为退场设置基础表情（跃出=顽皮，沉下=害羞）。
    pub fn start_exit_with_style(&mut self, style: ExitStyle) {
        self.lifecycle = XiaoyuLifecycle::Exiting(style);
        self.anchor_x = self.body_x.clamp(
            -roam_half_limit(XIAOYU_COMPACT_REST_W),
            roam_half_limit(XIAOYU_COMPACT_REST_W),
        );
        self.phase_elapsed = 0.0;
        self.greeting_text = None;
        self.expanded_greeting_text = None;
        self.chat_wave = XiaoyuChatWave::None;
        self.chat_wave_elapsed = 0.0;
        self.pill_wants_chat_width = false;
        self.chat_left_pin = 0.0;
        self.wake_follow_up = WakeFollowUp::None;
        match style {
            ExitStyle::LeapOut { .. } => {
                self.phase_duration = 0.66;
                self.expr.set(Expression::Playful);
            }
            ExitStyle::SneakOut => {
                self.phase_duration = 0.76;
                self.expr.set(Expression::Shy);
            }
        }
    }

    /// 每帧推进：把导演、骨骼弹簧、表情状态机、睡眠周期与闲聊节奏整体向前推 `dt` 秒。
    ///
    /// 本函数**只改内部状态，不做任何绘制**，输出的姿态会留在 `self.body_x/body_y` 里，
    /// 供随后的 `frame_for_unified_morph` 换算成屏幕坐标。
    ///
    /// 参数：
    /// - `dt`：帧间隔秒数，内部夹到 [0.0005, 0.05]；
    /// - `compact_pill_w`：**必须是紧凑胶囊宽度**（绝不能传展开宽度！），
    ///   否则反复展开/收起后角色会慢慢“漂”到胶囊外面；
    /// - `local_hour` / `local_minute`：本地时间，用于按时段挑选问候语；
    /// - `expanded`：灵动岛当前是否展开（展开期间不计无交互时长，也不会入睡）。
    ///
    /// Advances choreography, rig springs, expressions, sleep cycle, and chatting by `dt` seconds.
    /// `compact_pill_w` MUST always be the COMPACT pill width (never expanded width!) so Xiaoyu
    /// never wanders outside the compact capsule on repeated expand/collapse.
    pub fn tick(
        &mut self,
        dt: f32,
        compact_pill_w: f32,
        local_hour: u16,
        local_minute: u16,
        expanded: bool,
    ) {
        // `Hidden` 状态下什么都不推进：既省 CPU，也避免“隐藏期间偷偷积累了 1 分钟无交互”
        // 导致下次一进场就立刻睡着这种诡异行为。
        if self.lifecycle == XiaoyuLifecycle::Hidden {
            return;
        }
        // 夹紧 dt：既防御首帧巨大间隔（例如窗口从最小化恢复）造成动画瞬移，
        // 也保证极小的 dt 不会让归一化进度 t 恒为 0 而使弹簧停滞。
        let dt = dt.clamp(0.0005, 0.05);
        let safe_compact_w = compact_pill_w.clamp(XIAOYU_COMPACT_REST_W, 260.0);
        self.idle_clock += dt;
        self.phase_elapsed += dt;

        // Track inactivity while island is un-expanded and Xiaoyu is awake
        // 展开期间视为“用户正在看着”，直接清零；否则只有在已清醒（非睡/非醒/非伸懒腰）时才累加。
        if expanded {
            self.no_interaction_secs = 0.0;
        } else if self.lifecycle == XiaoyuLifecycle::Active
            && !matches!(
                self.action,
                ActionKind::DeepSleep | ActionKind::WakeYawn | ActionKind::Stretch
            )
        {
            self.no_interaction_secs += dt;
        }

        // 表情状态机每次 tick 只消费一个随机数，用于随机眨眼的判定期。
        let rng_u = self.rng.unit();
        self.expr.update(dt, rng_u);

        // 按生命周期分派到三条互斥的求值路径，各自返回本帧的骨骼姿态目标：
        // Entering -> 进场关键帧；Active -> 动作编排；Exiting -> 退场关键帧。
        let pose = match self.lifecycle {
            XiaoyuLifecycle::Hidden => return,
            XiaoyuLifecycle::Entering(style) => self.eval_entering(style, safe_compact_w),
            XiaoyuLifecycle::Active => {
                self.eval_active(dt, safe_compact_w, local_hour, local_minute, expanded)
            }
            XiaoyuLifecycle::Exiting(style) => self.eval_exiting(style, safe_compact_w),
        };

        // 把目标姿态写回控制器：下一帧若发生动作切换，`body_x` 就是新动作的起始站位，
        // 因此这里必须在骨骼求解前更新，保证“意图坐标”与“实际视觉”同源。
        self.body_x = pose.body_x;
        self.body_y = pose.body_y;

        // 骨骼弹簧在此刻积分：`0.0, 0.0` 表示本阶段不使用额外的水平/垂直外部偏移，
        // 所有位移都已经包含在 pose 里；单位长度固定用紧凑态 DIP。
        let _ = self.rig.step_and_solve(dt, &pose, 0.0, 0.0, XIAOYU_COMPACT_UNIT_DIP);
    }

    /// 输出**唯一一份**统一帧：在紧凑态（`morph_t = 0`）与展开态（`morph_t = 1`）之间连续插值，
    /// 并把 `Active` 阶段的横坐标严格钳制在实时胶囊内，避免反复展开/收起时中心闪烁或边缘被裁。
    ///
    /// 姿态数据从头到尾只有一份（同一个 `SolvedRig`），所以形态过渡时角色不会“分裂成两只”，
    /// 这就是本模块“一个连续小雨”的核心：插值的是**舞台坐标与缩放**，而不是两份独立动画。
    ///
    /// 参数：
    /// - `pill_x` / `pill_y` / `pill_w` / `pill_h`：灵动岛当前的实时矩形（已在动画弹簧中）；
    /// - `morph_t`：形态进度，0=紧凑胶囊，1=展开卡片；内部再做一次 smoothstep 去掉端点生硬加速；
    /// - `side_stage`：当角色被安置到“侧边小舞台”时的 `(舞台边长, 是否贴右)`，
    ///   用于媒体小组件等场景，此时不再做形变插值（`p` 无效，换算走方框映射）。
    ///
    /// Produces ONE unified, zero-allocation `XiaoyuFrame` smoothly interpolated across compact (`morph_t=0`)
    /// and expanded (`morph_t=1`) stages, strictly clamped inside the live pill during `Active` so repeated
    /// expand/collapse can never cause center flashing or edge clipping.
    #[allow(clippy::too_many_arguments)]
    pub fn frame_for_unified_morph(
        &self,
        pill_x: f32,
        pill_y: f32,
        pill_w: f32,
        pill_h: f32,
        morph_t: f32,
        side_stage: Option<(f32, bool)>,
    ) -> XiaoyuFrame {
        // 形态进度再做一次 smoothstep：胶囊弹簧本身已经是缓动曲线，若线性插值放大比例，
        // 过渡中段会显得机械；二次缓动让“放大/缩小”的节奏和胶囊膨胀更贴合。
        let p = smoothstep(0.0, 1.0, clamp01(morph_t));
        // 侧边舞台保持紧凑单位尺度（不随 morph 放大），否则小组件里角色会顶出边框。
        let unit_dip = if side_stage.is_some() {
            XIAOYU_COMPACT_UNIT_DIP
        } else {
            lerp(XIAOYU_COMPACT_UNIT_DIP, XIAOYU_EXPANDED_UNIT_DIP, p)
        };
        // 纵向位移按同一比例缩放，保证单位换算后“抬起的像素高度”与放大倍数一致。
        let y_scale = unit_dip / XIAOYU_COMPACT_UNIT_DIP;

        // Compact X strictly clamped to the live pill width during `Active` (Entering/Exiting
        // intentionally cross the clipped outer edge!).
        // 注意：只有 Active 才钳制。进场/退场时角色是**故意**越界再被裁剪的，
        // 若这里也钳制，JumpScare 从下沿窜出、SlidePeek 从侧边探头都会失效。
        let compact_x = if self.lifecycle == XiaoyuLifecycle::Active {
            let live_limit = roam_half_limit(if side_stage.is_some() {
                XIAOYU_COMPACT_REST_W
            } else {
                pill_w
            });
            self.body_x.clamp(-live_limit, live_limit)
        } else {
            self.body_x
        };

        // 侧边舞台：把紧凑阶段“装进一个正方形框”里。做法是保留角色超出休息宽度的那部分距离，
        // 只对框内部分等比缩放，这样侧边小舞台上的进出场依然能超出裁剪边界。
        let (compact_center, compact_x) = if let Some((size, right)) = side_stage {
            let half = size.min(pill_w) * 0.5;
            let center = pill_x + if right { pill_w - half } else { half };
            // Map the compact stage into the square, preserving the distance
            // traveled offstage so entrances and exits still clear the clip.
            let rest_half = XIAOYU_COMPACT_REST_W * 0.5;
            let distance = compact_x.abs();
            let x = compact_x.signum()
                * (distance.min(rest_half) * (half / rest_half) + (distance - rest_half).max(0.0));
            (center, x)
        } else {
            (pill_x + pill_w * 0.5, compact_x)
        };
        let cx_roam = compact_center + compact_x;
        // During chat, smoothly pin Xiaoyu to the live left rim (`pill_x + 22.5`) so it rides
        // the pill width spring with zero jitter or edge-clamp fighting on entry and exit!
        let cx_left_pin = pill_x + 22.5;
        let chat_pin = if side_stage.is_some() {
            0.0
        } else {
            clamp01(self.chat_left_pin)
        };
        // 用 `chat_left_pin` 在“自由漫游位置”和“左缘钉住位置”之间做连续插值。
        // 关键在“连续”：胶囊宽度是弹簧动画，钉住点 `pill_x + 22.5` 每帧都在变，
        // 只要插值因子也是连续的，角色就会跟着胶囊一起滑，不会出现位移跳变。
        let cx_compact = lerp(cx_roam, cx_left_pin, chat_pin);
        let cy_compact = pill_y + pill_h * 0.5 + 0.5;

        // Expanded showcase stage on left of expanded idle card (40dp from left edge, generous room for hands+VFX)
        // 展开态舞台固定在卡片左侧 40dp 处，给左右手与特效留足空间；
        // 横向漫游只保留 8% 的余量，让展开后角色几乎站定（大舞台上乱跑反而显得闹腾）。
        let stage_center = if side_stage.is_some() { 23.0 } else { 40.0 };
        let cx_expanded =
            pill_x + stage_center + compact_x * 0.08 * (1.0 - clamp01(self.chat_left_pin));
        let cy_expanded = pill_y + pill_h * 0.5 + 1.0;

        // 舞台原点（角色默认站立点）在两个形态之间线性插值，这是“一个连续小雨”的核心所在。
        let origin_x = lerp(cx_compact, cx_expanded, p);
        let origin_y = lerp(cy_compact, cy_expanded, p);

        // Gently soften vertical offset slightly in expanded stage so tall leaps/stretches stay unclipped
        // Active 阶段把纵向位移再夹一次（±22% 卡高），防止大幅跳跃/拉伸在展开态顶出卡片；
        // 进出场不夹，因为那些动作本就是要“冲出画面”被裁剪掉的。
        let body_y_scaled = if self.lifecycle == XiaoyuLifecycle::Active {
            (self.body_y * y_scale).clamp(-pill_h * 0.22, pill_h * 0.22)
        } else {
            self.body_y * y_scale
        };

        // 最后一步才真正求解骨骼关节坐标：把局部意图 -> 舞台原点 -> 缩放后的偏移合成为屏幕坐标。
        let solved = self.rig.solve_current(origin_x, origin_y, 0.0, body_y_scaled, unit_dip);
        XiaoyuFrame {
            visible: self.is_visible(),
            rig: solved,
            expression: self.expr.current,
            eye_openness: self.expr.eye_openness,
            vfx_time: self.expr.vfx_time,
            vfx_pop: self.expr.vfx_pop(),
            greeting: self.greeting_text,
            expanded_greeting: self.expanded_greeting_text,
            chat_wave: self.chat_wave,
            chat_wave_elapsed: self.chat_wave_elapsed,
        }
    }

    /// 仅供单测与硬件 GPU 基准使用的“舞台定点”帧输出。
    ///
    /// 与 `frame_for_unified_morph` 的区别：这里不做胶囊几何换算，直接把舞台原点与额外缩放交给调用方，
    /// 好处是测试可以脱离灵动岛布局，单纯验证骨骼/表情是否正确。
    ///
    /// Stage-positioned frame helper used by unit tests and hardware GPU benchmark.
    #[cfg(test)]
    pub fn frame_for_stage(
        &self,
        stage_origin_x: f32,
        stage_origin_y: f32,
        unit_dip: f32,
        x_motion_scale: f32,
    ) -> XiaoyuFrame {
        let y_scale = unit_dip / XIAOYU_COMPACT_UNIT_DIP;
        let solved = self.rig.solve_current(
            stage_origin_x,
            stage_origin_y,
            self.body_x * x_motion_scale,
            self.body_y * y_scale,
            unit_dip,
        );
        XiaoyuFrame {
            visible: self.is_visible(),
            rig: solved,
            expression: self.expr.current,
            eye_openness: self.expr.eye_openness,
            vfx_time: self.expr.vfx_time,
            vfx_pop: self.expr.vfx_pop(),
            greeting: self.greeting_text,
            expanded_greeting: self.expanded_greeting_text,
            chat_wave: self.chat_wave,
            chat_wave_elapsed: self.chat_wave_elapsed,
        }
    }

    /// 进场阶段求值：把进度 t（0..1）映射成骨骼姿态。
    ///
    /// 返回值是**目标姿态**而非最终坐标——真正的关节位置由骨骼弹簧在 `tick` 里积分得到，
    /// 因此这里设计的曲线可以适度“过冲”（例如落地时的挤压回弹），弹簧会把它柔化成自然动作。
    ///
    /// 每种风格都是“分段关键帧”结构：每段内部再叠一层缓动函数，
    /// 段与段之间必须保证数值连续（上一段末值 == 下一段起值），否则会看到跳帧。
    ///
    /// 全部完成后（`t >= 1.0`）在此处完成状态迁移到 `Active`，
    /// 并把末姿态的 x 记为新的 `anchor_x`，让活跃阶段从这个落点继续。
    fn eval_entering(&mut self, style: EnterStyle, pill_w: f32) -> RigPoseTarget {
        let t = clamp01(self.phase_elapsed / self.phase_duration.max(0.01));
        let mut pose = RigPoseTarget::default();

        match style {
            // JumpScare 分三段：0..0.36 窜出（y 从裁剪线下方 26 冲到 -4.2，越界被裁），
            // 0.36..0.62 落地（二次加速下坠 + 挤压回弹），0.62..1 站定（带阻尼的余振）。
            EnterStyle::JumpScare => {
                pose.body_x = self.anchor_x;
                if t < 0.36 {
                    let u = t / 0.36;
                    // 三次缓出 `1-(1-u)^3`：起跳瞬间速度最大，随后迅速减速，制造“弹射感”。
                    let ease = 1.0 - (1.0 - u).powi(3);
                    pose.body_y = lerp(26.0, -4.2, ease);
                    // `sin(u*PI)` 在段内形成 0→1→0 的包络：起跳拉长、顶点恢复，避免起止突变。
                    let stretch = (u * PI).sin();
                    pose.body_sx = 1.0 - 0.16 * stretch;
                    pose.body_sy = 1.0 + 0.22 * stretch;
                    pose.left_hand = HandTarget {
                        dx: -0.14 * stretch,
                        dy: -0.78 * ease,
                        rot: -0.45 * ease,
                        ..Default::default()
                    };
                    pose.right_hand = HandTarget {
                        dx: 0.14 * stretch,
                        dy: -0.78 * ease,
                        rot: 0.45 * ease,
                        ..Default::default()
                    };
                    self.expr.set(Expression::Surprised);
                } else if t < 0.62 {
                    let u = (t - 0.36) / 0.26;
                    // `u*u` 是加速下落：重力不会让你匀速落地而是越落越快。
                    let land = u * u;
                    pose.body_y = lerp(-4.2, 2.2, land);
                    // 落地冲击在段后半才拉满（0.45..1），于是先“贴地”再“压扁”，层次更清楚。
                    let impact = smoothstep(0.45, 1.0, u);
                    pose.body_sx = 1.0 + 0.20 * impact;
                    pose.body_sy = 1.0 - 0.18 * impact;
                    pose.left_hand = HandTarget {
                        dx: -0.12 * impact,
                        dy: lerp(-0.78, 0.20, u),
                        rot: lerp(-0.45, 0.15, u),
                        ..Default::default()
                    };
                    pose.right_hand = HandTarget {
                        dx: 0.12 * impact,
                        dy: lerp(-0.78, 0.20, u),
                        rot: lerp(0.45, -0.15, u),
                        ..Default::default()
                    };
                    if u > 0.55 {
                        self.expr.set(Expression::BigSmile);
                    }
                } else {
                    let u = (t - 0.62) / 0.38;
                    // `sin(u*PI)*(1-u)` = 衰减振荡包络：先向上过冲，再逐渐收敛到 0，
                    // 这就是“站定后还晃两下”的自然余振，纯线性插值做不到这种感觉。
                    let settle = (u * PI).sin() * (1.0 - u);
                    pose.body_y = lerp(2.2, 0.0, smoothstep(0.0, 0.7, u)) - settle * 2.2;
                    pose.body_sx = 1.0 - settle * 0.08;
                    pose.body_sy = 1.0 + settle * 0.08;
                    // 3 倍频率的摆动同样带 `(1-u)` 衰减，让两只手交错小幅摆动，像在得意地甩手。
                    let wiggle = (u * PI * 3.0).sin() * (1.0 - u);
                    pose.left_hand = HandTarget {
                        dx: -0.05,
                        dy: -0.25 * (1.0 - u) + wiggle * 0.15,
                        rot: -0.2 * wiggle,
                        ..Default::default()
                    };
                    pose.right_hand = HandTarget {
                        dx: 0.05,
                        dy: -0.25 * (1.0 - u) - wiggle * 0.15,
                        rot: 0.2 * wiggle,
                        ..Default::default()
                    };
                    self.expr.set(Expression::BigSmile);
                }
            }
            // SneakCrawl 分三段，整体节奏最慢：0..0.34 探头（下沿到 9.2，带轻微左右摇晃），
            // 0.34..0.68 左右张望（先看左再看右，注意力转向），0.68..1 小跳进岛（抛物线 + 落地压扁）。
            EnterStyle::SneakCrawl => {
                pose.body_x = self.anchor_x;
                if t < 0.34 {
                    let u = smoothstep(0.0, 1.0, t / 0.34);
                    pose.body_y = lerp(25.0, 9.2, u);
                    pose.body_rot = (t * 20.0).sin() * 0.04;
                    pose.body_sx = 1.04;
                    pose.body_sy = 0.96;
                    pose.left_hand = HandTarget { dx: -0.04, dy: -0.34, rot: 0.15, ..Default::default() };
                    pose.right_hand = HandTarget { dx: 0.04, dy: -0.34, rot: -0.15, ..Default::default() };
                    self.expr.set(Expression::Curious);
                } else if t < 0.68 {
                    let u = (t - 0.34) / 0.34;
                    // 段内加一点正弦起伏，模拟“趴着往上顶”的呼吸感，避免姿态完全静止。
                    pose.body_y = 9.2 + (u * PI * 2.0).sin() * 0.5;
                    // 视线时间线：前 35% 缓缓转向左侧，50%~85% 从最左扫到最右，
                    // 中间用 smoothstep 保证转向有加速—减速，不会像机械云台。
                    let look = if u < 0.5 {
                        -smoothstep(0.0, 0.35, u)
                    } else {
                        lerp(-1.0, 1.0, smoothstep(0.5, 0.85, u))
                    };
                    pose.gaze_x = look * 0.85;
                    pose.gaze_y = -0.25;
                    pose.body_rot = look * 0.12;
                    pose.left_hand = HandTarget { dx: -0.05, dy: -0.32, ..Default::default() };
                    pose.right_hand = HandTarget { dx: 0.05, dy: -0.32, ..Default::default() };
                    if u > 0.48 {
                        self.expr.set(Expression::Smug);
                    }
                } else {
                    let u = (t - 0.68) / 0.32;
                    let arc = (u * PI).sin();
                    // 主体上升用 smoothstep 收尾，再叠加一段 `arc` 抛物线让“跳”的感觉更明显；
                    // 后两项是落地瞬间（0.75..0.92）的压扁 + 回弹，幅度随 `(1-u)` 衰减到 0。
                    pose.body_y = lerp(9.2, 0.0, smoothstep(0.0, 0.85, u)) - arc * 4.5;
                    pose.body_sx = 1.0 - 0.10 * arc + smoothstep(0.75, 0.92, u) * (1.0 - u) * 0.35;
                    pose.body_sy = 1.0 + 0.12 * arc - smoothstep(0.75, 0.92, u) * (1.0 - u) * 0.35;
                    pose.left_hand = HandTarget { dx: -0.08 * arc, dy: -0.45 * arc, rot: -0.25 * arc, ..Default::default() };
                    pose.right_hand = HandTarget { dx: 0.08 * arc, dy: -0.45 * arc, rot: 0.25 * arc, ..Default::default() };
                    self.expr.set(Expression::Happy);
                }
            }
            // SlidePeek 分两段：0..0.42 横向探入（从胶囊外侧 22dp 外滑到只露出一点点），
            // 0.42..1 小跳滑进（两拍跳动 + 残余倾角/视线逐渐回正）。
            EnterStyle::SlidePeek { from_left } => {
                let dir = if from_left { -1.0 } else { 1.0 };
                // `start_x` 完全在胶囊外（被裁剪不可见），`peek_x` 只露出 8.5dp 的边缘，形成“探头”。
                let start_x = dir * (pill_w * 0.5 + 22.0);
                let peek_x = dir * (pill_w * 0.5 - 8.5);
                if t < 0.42 {
                    let u = smoothstep(0.0, 1.0, t / 0.42);
                    pose.body_x = lerp(start_x, peek_x, u);
                    pose.body_y = 0.5;
                    pose.body_rot = -dir * 0.24 * (1.0 - u * 0.2);
                    pose.gaze_x = -dir * 0.85;
                    let wave = (t * 16.0).sin();
                    if from_left {
                        pose.right_hand = HandTarget {
                            dx: 0.15,
                            dy: -0.45 + wave * 0.12,
                            rot: 0.3 * wave,
                            ..Default::default()
                        };
                    } else {
                        pose.left_hand = HandTarget {
                            dx: -0.15,
                            dy: -0.45 + wave * 0.12,
                            rot: -0.3 * wave,
                            ..Default::default()
                        };
                    }
                    self.expr.set(Expression::Curious);
                } else {
                    let u = (t - 0.42) / 0.58;
                    // 横向用 smoothstep 滑入（先快后慢自然减速），纵向用 `|sin|` 形成两拍小跳。
                    let ease = smoothstep(0.0, 1.0, u);
                    pose.body_x = lerp(peek_x, self.anchor_x, ease);
                    let hop = (u * PI * 2.0).sin().abs();
                    pose.body_y = -hop * 3.2;
                    pose.body_rot = -dir * 0.14 * (1.0 - u);
                    pose.gaze_x = -dir * 0.6 * (1.0 - u);
                    pose.body_sx = 1.0 - 0.08 * hop;
                    pose.body_sy = 1.0 + 0.10 * hop;
                    let swing = (u * PI * 2.0).sin();
                    pose.left_hand = HandTarget { dy: -0.25 * hop + swing * 0.14, ..Default::default() };
                    pose.right_hand = HandTarget { dy: -0.25 * hop - swing * 0.14, ..Default::default() };
                    self.expr.set(Expression::Happy);
                }
            }
        }

        // 进场结束：状态迁移到 Active，并把落点写回 anchor_x（同时夹回可漫游范围，
        // 防止某一风格结束时身体停在边缘之外，导致下一帧呼吸动作被钳制拉扯一下）。
        if t >= 1.0 {
            self.lifecycle = XiaoyuLifecycle::Active;
            let limit = roam_half_limit(XIAOYU_COMPACT_REST_W);
            self.anchor_x = pose.body_x.clamp(-limit, limit);
            self.action = ActionKind::IdleBreathe;
            self.phase_elapsed = 0.0;
            self.phase_duration = 0.9;
        }
        pose
    }

    /// 退场阶段求值：与 `eval_entering` 对称，但缓动方向相反。
    ///
    /// 两种风格的共同点：都先做“预备动作”（anticipation，向下压/蓄力），再放开。
    /// 这是动画十二条原则之一——没有预备动作的离场会显得突然，像被“删掉”而非“离开”。
    ///
    /// 完成（`t >= 1.0`）时直接把状态置为 `Hidden`，此时角色已在裁剪线之外，
    /// 停止推进时间也不会看到“卡在半空”的画面。
    fn eval_exiting(&mut self, style: ExitStyle, pill_w: f32) -> RigPoseTarget {
        let t = clamp01(self.phase_elapsed / self.phase_duration.max(0.01));
        let mut pose = RigPoseTarget::default();

        match style {
            // LeapOut 分两段：0..0.30 下蹲蓄力（纵向下沉 3.2、横向压胖），
            // 0.30..1 抛物线跃出（横向再推 18% 胶囊宽，纵向冲到 -29 直接飞出裁剪区）。
            ExitStyle::LeapOut { to_right } => {
                let dir = if to_right { 1.0 } else { -1.0 };
                if t < 0.30 {
                    let u = smoothstep(0.0, 1.0, t / 0.30);
                    pose.body_x = self.anchor_x;
                    pose.body_y = lerp(0.0, 3.2, u);
                    // 蓄力时横向拉宽、纵向压扁：体积守恒的“肌肉挤压”暗示，为起跳蓄势。
                    pose.body_sx = lerp(1.0, 1.22, u);
                    pose.body_sy = lerp(1.0, 0.78, u);
                    pose.body_rot = -dir * 0.08 * u;
                    pose.left_hand = HandTarget { dy: 0.24 * u, ..Default::default() };
                    pose.right_hand = HandTarget { dy: 0.24 * u, ..Default::default() };
                } else {
                    let u = (t - 0.30) / 0.70;
                    // 二次加速 `u*u`：起跳先慢后快，与真实抛物线一致（顶点附近速度最小）。
                    let ease = u * u;
                    pose.body_x = self.anchor_x + dir * (pill_w * 0.18) * u;
                    pose.body_y = lerp(3.2, -29.0, ease);
                    pose.body_sx = lerp(1.10, 0.82, u);
                    pose.body_sy = lerp(0.88, 1.24, u);
                    pose.body_rot = dir * 0.28 * u;
                    pose.left_hand = HandTarget { dx: -0.10 * u, dy: -0.75 * u, rot: -0.4 * u, ..Default::default() };
                    pose.right_hand = HandTarget { dx: 0.10 * u, dy: -0.75 * u, rot: 0.4 * u, ..Default::default() };
                }
            }
            // SneakOut 分两段：0..0.42 挥手道别（右手 4 拍摆动 + 轻微上浮），
            // 0.42..1 向下沉没（加速下沉到 27，即裁剪线以下，同时略微压扁变矮）。
            ExitStyle::SneakOut => {
                pose.body_x = self.anchor_x;
                if t < 0.42 {
                    let u = t / 0.42;
                    // 4 拍正弦 = 快速挥手；叠加到右手 `dx`/`rot` 上形成左右扇动。
                    let wave = (u * PI * 4.0).sin();
                    pose.body_y = (u * PI).sin() * -1.0;
                    pose.body_rot = -0.07;
                    pose.right_hand = HandTarget {
                        dx: 0.12 + wave * 0.14,
                        dy: -0.72,
                        rot: 0.4 * wave,
                        ..Default::default()
                    };
                } else {
                    let u = (t - 0.42) / 0.58;
                    // 二次加速下沉，模拟“放弃抵抗、被重力拖下去”的手感。
                    let ease = u * u;
                    pose.body_y = lerp(0.0, 27.0, ease);
                    pose.body_sx = lerp(1.0, 0.94, u);
                    pose.body_sy = lerp(1.0, 1.06, u);
                    pose.left_hand = HandTarget { dy: -0.35 * u, ..Default::default() };
                    pose.right_hand = HandTarget { dy: -0.35 * u, ..Default::default() };
                }
            }
        }

        // 退场结束：角色已经完全在裁剪区之外，直接切 Hidden 停止渲染与推进。
        if t >= 1.0 {
            self.lifecycle = XiaoyuLifecycle::Hidden;
        }
        pose
    }

    /// 活跃阶段求值：本模块最核心的“导演”函数，每帧做四件事——
    /// 1) 维护情绪与各项计时器（情绪漂移、聊天冷却、视线漂移）；
    /// 2) 判断是否该入睡或换动作（调用 `pick_next_action`）；
    /// 3) 按当前 `ActionKind` 生成姿态关键帧；
    /// 4) 返回目标姿态交给骨骼弹簧。
    ///
    /// 注意 `dt` 会在此处被直接消费（用于倒计时），而 `_compact_pill_w` 目前未使用，
    /// 因为横向活动范围统一按 `XIAOYU_COMPACT_REST_W` 计算，避免胶囊因聊天加宽时角色跟着乱跑。
    fn eval_active(
        &mut self,
        dt: f32,
        _compact_pill_w: f32,
        local_hour: u16,
        local_minute: u16,
        expanded: bool,
    ) -> RigPoseTarget {
        // Slowly drift mood over 22..48s for believable human-like emotional continuity
        // 权重刻意偏向 Calm（4/10），其余情绪各占 1~2 份：真实的人大部分时间处于平静，
        // 若五种情绪等概率，观感会像一个不停抽搐的表情播放器。
        self.mood_timer -= dt;
        if self.mood_timer <= 0.0 {
            self.mood_timer = self.rng.range(24.0, 48.0);
            self.mood = match self.rng.index(10) {
                0..=3 => PetMood::Calm,
                4..=5 => PetMood::Cheerful,
                6..=7 => PetMood::Curious,
                8 => PetMood::Playful,
                _ => PetMood::Pouty,
            };
        }

        // Countdown chat cooldown while awake (pauses while sleeping)
        // 睡眠时暂停倒计时：否则睡上 60 秒醒来会发现“聊天冷却早就结束了”，
        // 一睁眼就急着说话，不符合“刚睡醒还在发呆”的状态。
        if !matches!(self.action, ActionKind::DeepSleep) {
            self.chat_cooldown = (self.chat_cooldown - dt).max(0.0);
        }

        // Subtle organic gaze wander during calm breathing
        // 视线分布刻意做成 45% 正中、27% 偏左、28% 偏右：居中概率最高，让角色“看起来在看你”，
        // 但又不至于死盯一个方向（那样会显得像个摄像头）。
        self.glance_timer -= dt;
        if self.glance_timer <= 0.0 {
            self.glance_timer = self.rng.range(1.6, 4.2);
            let r = self.rng.unit();
            self.glance_target = if r < 0.45 {
                0.0
            } else if r < 0.72 {
                self.rng.range(-0.68, -0.22)
            } else {
                self.rng.range(0.22, 0.68)
            };
        }

        // Trigger 1-minute inactivity sleep gracefully once current action settles
        // 入睡必须等“当前动作播完并已在呼吸状态停留 1.5 秒”才触发：
        // 如果动作中途强行入睡，角色会在跳跃半空突然蜷起来，观感非常突兀。
        if self.no_interaction_secs >= INACTIVITY_SLEEP_SECS
            && !expanded
            && self.action == ActionKind::IdleBreathe
            && self.phase_elapsed >= 1.5
        {
            self.enter_deep_sleep();
        } else if self.phase_elapsed >= self.phase_duration {
            self.pick_next_action(_compact_pill_w, local_hour, local_minute, expanded);
        }

        let t = clamp01(self.phase_elapsed / self.phase_duration.max(0.01));
        let clk = self.idle_clock;
        let rest_limit = roam_half_limit(XIAOYU_COMPACT_REST_W);
        let mut pose = RigPoseTarget::default();

        if !matches!(self.action, ActionKind::WaveGreet { .. }) {
            // 只有“挥手+字幕”这个动作有权持有台词与宽胶囊请求。
            // 其余动作一律在此集中清理，避免某个动作忘了清字幕，导致文字残留在屏幕上。
            self.greeting_text = None;
            self.chat_wave = XiaoyuChatWave::None;
            self.chat_wave_elapsed = 0.0;
            self.pill_wants_chat_width = false;
            self.chat_left_pin = 0.0;
        }

        match self.action {
            // 呼吸：所有相位都取自 `idle_clock`（永不重置），所以从任何动作切回呼吸时
            // 都不会出现“相位归零导致的顿挫”，这是让待机看起来连续流畅的关键。
            ActionKind::IdleBreathe => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let breath = (clk * 1.9).sin();
                pose.body_x = self.anchor_x;
                pose.body_y = breath * 0.95;
                pose.body_rot = (clk * 0.85).sin() * 0.032 + self.glance_target * 0.04;
                pose.body_sx = 1.0 + breath * 0.022;
                pose.body_sy = 1.0 - breath * 0.022;
                pose.gaze_x = self.glance_target;
                pose.left_hand = HandTarget {
                    dx: (clk * 1.35).cos() * 0.05,
                    dy: (clk * 1.9 + 0.9).sin() * 0.12,
                    rot: (clk * 1.35).sin() * 0.08,
                    ..Default::default()
                };
                pose.right_hand = HandTarget {
                    dx: -(clk * 1.35 + 0.5).cos() * 0.05,
                    dy: (clk * 1.9 + 2.1).sin() * 0.12,
                    rot: -(clk * 1.35 + 0.5).sin() * 0.08,
                    ..Default::default()
                };
            }
            // 踱步：把“走”拆成「横向缓动位移 + 按距离自适应的跳跃拍数 + 左右手交替摆动」。
            // `steps` 随距离自适应（每 16dp 一拍，夹在 2~4 拍），所以短距离不会显得在原地狂跳。
            ActionKind::Wander { from_x, to_x } => {
                let ease = smoothstep(0.0, 1.0, t);
                let dist = to_x - from_x;
                let dir = if dist >= 0.0 { 1.0 } else { -1.0 };
                let steps = (dist.abs() / 16.0).clamp(2.0, 4.0).round();
                let hop_phase = t * steps * PI;
                // `|sin|` 把正弦翻折成“连拍弹跳”，每一拍都是向上的半弧，永远不会“往下陷”。
                let hop = hop_phase.sin().abs();
                let step_alt = (t * steps * PI).sin();

                pose.body_x = lerp(from_x, to_x, ease).clamp(-rest_limit, rest_limit);
                // 每帧把当前位置回写 anchor_x：这样动作被打断时，站立基准就是“走到的位置”，
                // 不会像某些实现那样一打断就弹回出发原点。
                self.anchor_x = pose.body_x;
                pose.body_y = -hop * 2.5 + 0.4;
                // `sin(t*PI)` 整体包络：起步和停步时晃动幅度为 0，避免“瞬间开始摇摆”。
                let move_env = (t * PI).sin();
                pose.body_rot = dir * 0.12 * move_env;
                pose.body_sx = 1.0 - 0.06 * hop;
                pose.body_sy = 1.0 + 0.07 * hop;
                pose.gaze_x = dir * 0.68 * move_env;
                pose.left_hand = HandTarget {
                    dx: step_alt * 0.13 * move_env,
                    dy: -0.18 * hop + step_alt * 0.14 * move_env,
                    rot: step_alt * 0.22 * move_env,
                    ..Default::default()
                };
                pose.right_hand = HandTarget {
                    dx: -step_alt * 0.13 * move_env,
                    dy: -0.18 * hop - step_alt * 0.14 * move_env,
                    rot: -step_alt * 0.22 * move_env,
                    ..Default::default()
                };
            }
            ActionKind::WaveGreet { from_x } => {
                // Choreographed timeline (total ~4.65s):
                // 0.00..0.28s: pill springs open & Xiaoyu glides onto left rim (`chat_left_pin: 0 -> 1`)
                // 0.08..0.82s: per-character spring wave rises in left-to-right (`XiaoyuChatWave::Entering`)
                // 0.82..3.75s: crisp reading hold (`XiaoyuChatWave::Holding`) while Xiaoyu waves
                // 3.75..4.20s: per-character wave peels upward out (`XiaoyuChatWave::Exiting`)
                // 3.92..4.65s: pill contracts smoothly back to 124dp in sync while `chat_left_pin: 1 -> 0`
                //              glides Xiaoyu cleanly into its resting `anchor_x` (ZERO jump or stutter!)
                //
                // 中文对照（这张时间轴是本模块最容易改坏的地方，改动前请对照单测
                // `speech_wave_exits_and_contracts_pill_smoothly_without_position_jump`）：
                // 0.00~0.28s 胶囊弹开、角色滑到左缘 → 0.08~0.82s 文字逐字弹入 →
                // 0.82~3.75s 角色挥手、文字稳定可读 → 3.75~4.20s 文字逐字剥离 →
                // 3.92~4.65s 胶囊收缩、角色被平滑送回 anchor_x（必须零跳变）。
                // 注意 `shrink_start` 比文字剥离开始晚 0.16s：先开始剥字再收胶囊，
                // 让文字改变宽度之前先有“离开”的动作，视觉上更顺。
                let e = self.phase_elapsed;
                let dur = self.phase_duration;
                let exit_start = (dur - 0.90).max(2.4);
                let shrink_start = exit_start + 0.16;

                // `pin_in * pin_out` 是一条“进—稳—出”的三角包络：
                // 进场用 smoothstep 滑入，退场再用 1-smoothstep 滑出，中间保持 1（稳稳贴在左缘）。
                // 两条曲线相乘保证端点值为 0，天然避免角色在动作结束时“残留”半个身位偏移。
                let pin_in = smoothstep(0.0, 0.42, e);
                let pin_out = 1.0 - smoothstep(shrink_start, dur, e);
                self.chat_left_pin = (pin_in * pin_out).clamp(0.0, 1.0);
                // 胶囊加宽与剥字同步：`shrink_start` 一过就松开宽度请求，胶囊随即开始收缩。
                self.pill_wants_chat_width = e < shrink_start;

                // Keep resting `body_x` gently moving from `from_x` to a cozy centered return spot
                // 回到“偏向中心”的位置（原站位 × 0.45），既不会退回原处显得没动过，
                // 也不会每次都精准停在中线显得机械。
                let return_x = (from_x * 0.45).clamp(-rest_limit * 0.65, rest_limit * 0.65);
                pose.body_x = lerp(from_x, return_x, smoothstep(0.0, dur, e));
                self.anchor_x = pose.body_x;

                // Drive per-character wave phase cleanly
                // 三段时间常量：弹入起点 0.08s、弹入收尾 0.84s、剥离时长 0.44s。
                // 它们与时间轴注释一一对应，改任一值都要同步检查渲染侧的逐字延迟。
                const WAVE_IN_START: f32 = 0.08;
                const WAVE_IN_SETTLE: f32 = 0.84;
                const WAVE_OUT_DUR: f32 = 0.44;
                if e < WAVE_IN_START {
                    self.chat_wave = XiaoyuChatWave::Entering;
                    self.chat_wave_elapsed = 0.0;
                } else if e < WAVE_IN_SETTLE {
                    self.chat_wave = XiaoyuChatWave::Entering;
                    self.chat_wave_elapsed = e - WAVE_IN_START;
                } else if e < exit_start {
                    self.chat_wave = XiaoyuChatWave::Holding;
                    self.chat_wave_elapsed = 1.0;
                } else if e < exit_start + WAVE_OUT_DUR {
                    self.chat_wave = XiaoyuChatWave::Exiting;
                    self.chat_wave_elapsed = e - exit_start;
                } else {
                    self.chat_wave = XiaoyuChatWave::None;
                    self.chat_wave_elapsed = WAVE_OUT_DUR;
                    self.greeting_text = None;
                }

                // `wave_env` 是挥手/弹跳的整体包络：进场后 0.10~0.26s 淡入，
                // 退场前（exit_start 起）淡出，包络为 0 时角色姿态完全静止，
                // 这样下一段动作接手时不会“抢戏”。`wave` 与 `bounce` 是同频的两路信号：
                // 前者带正负（左右摇），后者取绝对值（只向上弹）。
                let wave_env = smoothstep(0.10, 0.26, e) * (1.0 - smoothstep(exit_start, shrink_start + 0.25, e));
                let wave = (e * 9.5).sin();
                let bounce = (e * 4.75).sin().abs();

                // 主体高度 = 弹跳项（受包络控制）+ 呼吸项（永远存在，用 2Hz 的轻起伏）。
                // 呼吸项不加包络，是为了让角色在“安静听你说话”时依然有活着的气息。
                pose.body_y = -bounce * 1.20 * wave_env + (clk * 2.0).sin() * 0.45;
                pose.body_rot = -0.07 * wave_env + wave * 0.025 * wave_env;
                pose.body_sx = 1.0 - 0.025 * bounce * wave_env;
                pose.body_sy = 1.0 + 0.035 * bounce * wave_env;
                pose.gaze_x = 0.38 * wave_env;
                pose.left_hand = HandTarget {
                    dx: -0.05 * wave_env,
                    dy: 0.08 * wave_env + (clk * 2.6).sin() * 0.07,
                    ..Default::default()
                };
                // 右手是“挥手”的主力：频率比左手高、幅度更大，左右不对称才像真人挥手。
                // `dx` 的正负摆动 + `rot` 的同步旋转，让手掌像在左右扇风而不是平移。
                pose.right_hand = HandTarget {
                    dx: (0.14 + wave * 0.18) * wave_env,
                    dy: (-0.74 + wave.abs() * 0.08) * wave_env,
                    rot: (0.34 + wave * 0.38) * wave_env,
                    ..Default::default()
                };
            }
            // 深度睡眠：整体向下沉（+1.55）、身体轻微起伏、头略微低垂。
            // `enter_env` 在 6% 进度内快速拉满，作用是“1~2 帧内就趴下去”，
            // 避免入睡瞬间还有个缓慢下蹲的过程（那会看起来像在蹲马桶）。
            ActionKind::DeepSleep => {
                // Cozy deep breathing sleep after 1 minute of inactivity
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let enter_env = smoothstep(0.0, 0.06, t);
                // 睡眠呼吸频率 1.15 rad/s，比清醒时的 1.9 慢近一半，是“熟睡”的关键差异。
                let slow_breath = (self.phase_elapsed * 1.15).sin();
                let gentle_nod = (self.phase_elapsed * 0.55).sin() * 0.05;
                pose.body_x = self.anchor_x;
                pose.body_y = (1.55 + slow_breath * 0.65) * enter_env;
                pose.body_rot = (0.10 + gentle_nod) * enter_env;
                pose.body_sx = 1.0 + (0.04 + slow_breath * 0.038) * enter_env;
                pose.body_sy = 1.0 - (0.04 + slow_breath * 0.038) * enter_env;
                pose.left_hand = HandTarget {
                    dx: 0.06 * enter_env,
                    dy: (0.32 + slow_breath * 0.07) * enter_env,
                    rot: 0.12 * enter_env,
                    ..Default::default()
                };
                pose.right_hand = HandTarget {
                    dx: -0.06 * enter_env,
                    dy: (0.32 + slow_breath * 0.07) * enter_env,
                    rot: -0.12 * enter_env,
                    ..Default::default()
                };
            }
            // 打哈欠：`peak = sin(t*PI)` 是做“张开—最大—收回”的标准单峰包络，
            // `env` 再在其两端做淡入淡出（0.18 淡入、0.82 后淡出），
            // 于是动作从静止出发、到峰值最大、最后平稳归零，不会在开头/结尾“弹一下”。
            ActionKind::WakeYawn => {
                // Adorable waking yawn: gentle tilt back, tall soft stretch, right hand rises near face!
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.18, t) * (1.0 - smoothstep(0.82, 1.0, t));
                let peak = (t * PI).sin();
                pose.body_x = self.anchor_x;
                pose.body_y = lerp(1.0, -1.2, peak) * env;
                pose.body_rot = -0.12 * peak * env;
                pose.body_sx = 1.0 - 0.09 * peak * env;
                pose.body_sy = 1.0 + 0.13 * peak * env;
                pose.gaze_y = -0.25 * peak * env;
                pose.left_hand = HandTarget {
                    dx: -0.08 * peak * env,
                    dy: (-0.18 * peak + 0.15 * (1.0 - peak)) * env,
                    rot: -0.2 * peak * env,
                    ..Default::default()
                };
                pose.right_hand = HandTarget {
                    dx: -0.34 * peak * env,
                    dy: -0.14 * peak * env,
                    rot: -0.32 * peak * env,
                    ..Default::default()
                };
            }
            // 伸懒腰：`stretch_env` 控制“举起双手”的主阶段，`relax_drop` 是一个很窄的
            // 回落窗口（0.76~1.0 之间抬起又落下），于是动作读起来是“举手 → 用力 → 松手放松”。
            // 之所以拆成两条包络，是因为单纯的三角波会让“松手”和“举手”一样慢，缺少泄力感。
            ActionKind::Stretch => {
                // Big satisfying overhead stretch! Both hands reach way up & wide, swaying left then right!
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let stretch_env = smoothstep(0.0, 0.22, t) * (1.0 - smoothstep(0.76, 0.94, t));
                let relax_drop = smoothstep(0.76, 0.90, t) * (1.0 - smoothstep(0.90, 1.0, t));
                let sway = (t * PI * 2.0).sin() * stretch_env;
                pose.body_x = self.anchor_x + sway * 1.4;
                pose.body_y = -2.2 * stretch_env + 1.5 * relax_drop;
                pose.body_rot = sway * 0.16;
                pose.body_sx = 1.0 - 0.12 * stretch_env + 0.12 * relax_drop;
                pose.body_sy = 1.0 + 0.17 * stretch_env - 0.10 * relax_drop;
                pose.gaze_y = -0.30 * stretch_env;
                pose.left_hand = HandTarget {
                    dx: -0.24 * stretch_env,
                    dy: -0.88 * stretch_env + 0.18 * relax_drop,
                    rot: -0.45 * stretch_env,
                    ..Default::default()
                };
                pose.right_hand = HandTarget {
                    dx: 0.24 * stretch_env,
                    dy: -0.88 * stretch_env + 0.18 * relax_drop,
                    rot: 0.45 * stretch_env,
                    ..Default::default()
                };
            }
            // 连跳：`(t * 2.0).fract()` 把整个动作切成两拍，每拍内部再分三段
            // （下沉蓄力 22% → 腾空抛物线 56% → 落地回弹 22%）。
            // 用 `fract` 而不是两条独立动画，保证两拍之间无缝衔接、周期严格相等。
            ActionKind::JoyJump => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let hop_u = (t * 2.0).fract();
                // 整体包络只在末尾 12% 淡出，让“跳完两下才落地站好”，不会跳到一半突然静止。
                let env = 1.0 - smoothstep(0.88, 1.0, t);
                let (y, sx, sy, hand_y) = if hop_u < 0.22 {
                    let u = hop_u / 0.22;
                    let s = (u * PI).sin();
                    (1.6 * s, 1.0 + 0.15 * s, 1.0 - 0.13 * s, 0.20 * s)
                } else if hop_u < 0.78 {
                    let u = (hop_u - 0.22) / 0.56;
                    let arc = (u * PI).sin();
                    (-4.2 * arc, 1.0 - 0.11 * arc, 1.0 + 0.14 * arc, -0.78 * arc)
                } else {
                    let u = (hop_u - 0.78) / 0.22;
                    let s = (u * PI).sin();
                    (1.4 * s, 1.0 + 0.13 * s, 1.0 - 0.11 * s, 0.15 * s)
                };
                pose.body_x = self.anchor_x;
                pose.body_y = y * env;
                pose.body_rot = (t * PI * 4.0).sin() * 0.065 * env;
                pose.body_sx = lerp(1.0, sx, env);
                pose.body_sy = lerp(1.0, sy, env);
                pose.left_hand = HandTarget { dx: -0.14 * env, dy: hand_y * env, rot: -0.35 * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: 0.14 * env, dy: hand_y * env, rot: 0.35 * env, ..Default::default() };
            }
            // 生气跺脚：三条独立的高频信号叠加——`shake`（38rad/s 横向抖动）、
            // `stomp`（4 拍上下踩踏）、`fist`（15rad/s 捏拳）。
            // 频率刻意取得互质且很高，读起来就是“气到发抖”，而不是有节奏的舞蹈。
            ActionKind::AngryStomp => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.12, t) * (1.0 - smoothstep(0.86, 1.0, t));
                // 抖动幅度 0.70dp：足够被看见，又不会让角色“跳出”可漫游范围。
                let shake = (self.phase_elapsed * 38.0).sin() * 0.70 * env;
                let stomp = (t * PI * 4.0).sin().abs();
                let fist = (self.phase_elapsed * 15.0).sin();

                pose.body_x = (self.anchor_x + shake).clamp(-rest_limit, rest_limit);
                pose.body_y = -stomp * 1.7 * env + 0.7 * env;
                pose.body_rot = (self.phase_elapsed * 15.0).cos() * 0.055 * env;
                pose.body_sx = 1.0 + 0.07 * (1.0 - stomp) * env;
                pose.body_sy = 1.0 - 0.06 * (1.0 - stomp) * env;
                pose.left_hand = HandTarget { dx: 0.08 * env, dy: (-0.22 + fist * 0.26) * env, rot: 0.22 * fist * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: -0.08 * env, dy: (-0.22 - fist * 0.26) * env, rot: -0.22 * fist * env, ..Default::default() };
            }
            // 叹气：整体下沉、身体横向略微变胖（1.05）纵向变矮（0.93）——泄气时的“塌陷感”，
            // 视线向下（gaze_y 为正表示向下看），双手下垂。`sigh` 给出两次缓慢起伏。
            ActionKind::SadSigh => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.18, t) * (1.0 - smoothstep(0.82, 1.0, t));
                let sigh = (t * PI * 2.0).sin();
                pose.body_x = self.anchor_x;
                pose.body_y = (1.6 + sigh * 0.55) * env;
                pose.body_rot = -0.08 * env;
                pose.body_sx = 1.0 + 0.05 * env;
                pose.body_sy = 1.0 - 0.07 * env;
                pose.gaze_y = 0.45 * env;
                pose.left_hand = HandTarget { dx: 0.08 * env, dy: (0.34 + sigh * 0.06) * env, rot: 0.18 * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: -0.08 * env, dy: (0.34 + sigh * 0.06) * env, rot: -0.18 * env, ..Default::default() };
            }
            // 好奇张望：身体左右转动 + 视线同向扫视（`look` 同时驱动 body_rot 与 gaze_x），
            // 头部与眼睛同向运动才像“真的在看”，若只动眼睛会像恐怖片。
            ActionKind::CuriousLook => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.15, t) * (1.0 - smoothstep(0.85, 1.0, t));
                let look = (t * PI * 2.0).sin();
                pose.body_x = self.anchor_x;
                pose.body_y = (clk * 1.9).sin() * 0.65;
                pose.body_rot = look * 0.16 * env;
                pose.gaze_x = look * 0.78 * env;
                pose.gaze_y = -0.18 * env;
                pose.left_hand = HandTarget { dx: 0.10 * env, dy: -0.12 * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: -0.20 * env, dy: -0.25 * env, rot: -0.24 * env, ..Default::default() };
            }
            // 害羞扭动：4.4rad/s 的横向摆动 + 双手向内收（dx 分别为 +0.22 / -0.22，即互相靠拢），
            // 视线偏向右上（gaze_x 正、gaze_y 正），构成“不好意思地瞟一眼再移开”。
            ActionKind::ShyWiggle => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.16, t) * (1.0 - smoothstep(0.84, 1.0, t));
                let wiggle = (self.phase_elapsed * 4.4).sin();
                pose.body_x = (self.anchor_x + wiggle * 1.1 * env).clamp(-rest_limit, rest_limit);
                pose.body_y = wiggle.abs() * 0.50 * env;
                pose.body_rot = wiggle * 0.11 * env;
                pose.gaze_x = 0.55 * env;
                pose.gaze_y = 0.15 * env;
                pose.left_hand = HandTarget { dx: 0.22 * env, dy: (-0.16 + wiggle * 0.08) * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: -0.22 * env, dy: (-0.16 - wiggle * 0.08) * env, ..Default::default() };
            }
            // 无语僵住：几乎不动，只把身体压扁一点点（sx 1.02 / sy 0.98），
            // 视线固定朝左（-0.35），双手僵直下垂。这里刻意不加任何周期项——
            // “完全静止”本身就是笑点，加上摇摆就变成害羞了。
            ActionKind::SpeechlessFreeze => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.14, t) * (1.0 - smoothstep(0.86, 1.0, t));
                pose.body_x = self.anchor_x;
                pose.body_y = 0.8 * env;
                pose.body_rot = -0.06 * env;
                pose.body_sx = 1.02 * env + (1.0 - env);
                pose.body_sy = 0.98 * env + (1.0 - env);
                pose.gaze_x = -0.35 * env;
                pose.left_hand = HandTarget { dy: 0.22 * env, ..Default::default() };
                pose.right_hand = HandTarget { dy: 0.22 * env, ..Default::default() };
            }
            // 得意摇摆：`groove`（sin）负责左右摇摆，`beat`（cos 取绝对值）负责上下弹动。
            // 两者同频但相位差 90°，合起来就是“踩点起舞”的循环轨迹；
            // 视线与摆动反向（-groove），像在“侧着头挑眉看你”。
            ActionKind::SmugGroove => {
                self.anchor_x = self.anchor_x.clamp(-rest_limit, rest_limit);
                let env = smoothstep(0.0, 0.15, t) * (1.0 - smoothstep(0.85, 1.0, t));
                let groove = (self.phase_elapsed * 4.8).sin();
                let beat = (self.phase_elapsed * 4.8).cos().abs();
                pose.body_x = (self.anchor_x + groove * 2.0 * env).clamp(-rest_limit, rest_limit);
                pose.body_y = -beat * 1.1 * env;
                pose.body_rot = groove * 0.10 * env;
                pose.gaze_x = -groove * 0.35 * env;
                pose.left_hand = HandTarget { dx: -0.06 * env, dy: (-0.14 + groove * 0.24) * env, rot: groove * 0.22 * env, ..Default::default() };
                pose.right_hand = HandTarget { dx: 0.06 * env, dy: (-0.14 - groove * 0.24) * env, rot: -groove * 0.22 * env, ..Default::default() };
            }
        }

        pose
    }

    /// 进入深度睡眠。
    ///
    /// 睡眠时长在 42~75 秒之间随机：既避免每次睡醒的节奏完全一样，
    /// 也保证“自然醒”不会晚到用户都以为角色死了。
    /// 同时清空所有字幕/宽胶囊状态（睡着还挂着台词会很怪）。
    fn enter_deep_sleep(&mut self) {
        self.action = ActionKind::DeepSleep;
        self.phase_elapsed = 0.0;
        self.phase_duration = self.rng.range(42.0, 75.0);
        self.greeting_text = None;
        self.chat_wave = XiaoyuChatWave::None;
        self.chat_wave_elapsed = 0.0;
        self.pill_wants_chat_width = false;
        self.chat_left_pin = 0.0;
        self.wake_follow_up = WakeFollowUp::None;
        self.expr.set(Expression::Sleepy);
    }

    /// 启动一次“带字幕的打招呼”：把动作切成 `WaveGreet`，并设置 4.65 秒的完整时间轴。
    ///
    /// 参数 `text` 必须是 `'static str`（话术全部是编译期字面量，零分配）；
    /// `expr` 是这段话对应的表情，会在演出的同时切换。
    /// 注意这里不直接置 `pill_wants_chat_width` 之外的任何宽度——胶囊实际宽度由外部弹簧按
    /// `compact_width_greeting()` 决定，控制器只表达“想要宽”。
    fn start_chat(&mut self, text: &'static str, expr: Expression) {
        self.greeting_text = Some(text);
        self.chat_wave = XiaoyuChatWave::Entering;
        self.chat_wave_elapsed = 0.0;
        self.pill_wants_chat_width = true;
        self.chat_left_pin = 0.0;
        self.action = ActionKind::WaveGreet { from_x: self.anchor_x };
        self.phase_elapsed = 0.0;
        self.phase_duration = 4.65;
        self.expr.set(expr);
    }

    /// 当前动作播放完毕后，挑选下一个动作（动作选择策略，全模块的“性格”都在这里）。
    ///
    /// 优先级严格从上到下，前面的规则一旦命中就直接 return，后面的规则不再评估：
    /// 1. 苏醒序列：睡着 → 打哈欠；`WakeFollowUp` 非空则依序推进（伸懒腰 → 搭话）；
    /// 2. 睡眠判定：累计无交互超过一分钟就睡；
    /// 3. 说话：本次进场还没自我介绍 → 自我介绍；冷却到期 → 主动陪伴闲聊；
    /// 4. 平静优先：连续强表现 ≥1 次，或 46% 概率，回到呼吸/踱步；
    /// 5. 否则从当前情绪的候选池里抽一个表情动作，且保证不与上次相同。
    ///
    /// 设计意图：让角色**大部分时间安静**，偶尔才有表情“高光时刻”。
    /// 若第 4 步不存在，角色会每秒换一个夸张动作，观感从“有个小宠物”变成“故障的表情轮播”。
    fn pick_next_action(
        &mut self,
        _compact_pill_w: f32,
        local_hour: u16,
        local_minute: u16,
        expanded: bool,
    ) {
        self.phase_elapsed = 0.0;
        let rest_limit = roam_half_limit(XIAOYU_COMPACT_REST_W);

        // 1. Handle multi-stage wake-up routine: DeepSleep -> WakeYawn -> Stretch -> Post-Nap Chat!
        // 苏醒是一条不可跳过的三段式流水线：深度睡眠 → 打哈欠 → 伸懒腰 → 说一句“刚睡醒”的话。
        // 用 `wake_follow_up` 记录“下一步该干什么”，因为跨动作传递上下文不能靠局部变量。
        if self.action == ActionKind::DeepSleep {
            self.no_interaction_secs = 0.0;
            self.action = ActionKind::WakeYawn;
            self.phase_duration = 2.5;
            self.wake_follow_up = WakeFollowUp::StretchThenChat;
            self.woke_from_sleep_chat = true;
            self.expr.set(Expression::Yawn);
            return;
        }
        match self.wake_follow_up {
            // 打哈欠结束 → 伸懒腰，并把后续标记改成 ChatNow，形成“一口气走完”的链。
            WakeFollowUp::StretchThenChat => {
                self.wake_follow_up = WakeFollowUp::ChatNow;
                self.action = ActionKind::Stretch;
                self.phase_duration = 2.6;
                self.expr.set(if self.rng.unit() < 0.5 {
                    Expression::BigSmile
                } else {
                    Expression::Playful
                });
                return;
            }
            WakeFollowUp::ChatNow => {
                self.wake_follow_up = WakeFollowUp::None;
                // 醒来第一句话分两种情况：睡够了自然醒（走“刚睡醒”话术池），
                // 或被用户叫醒（走按时段的普通陪伴话术），后者更适合直接回应“你来了”。
                let (text, expr) = if self.woke_from_sleep_chat {
                    self.woke_from_sleep_chat = false;
                    self.pick_post_sleep_chat()
                } else {
                    self.pick_companionship_chat(local_hour, local_minute)
                };
                self.chat_cooldown = self.rng.range(18.0, 30.0);
                self.start_chat(text, expr);
                return;
            }
            WakeFollowUp::None => {}
        }

        // 2. If 1 minute of inactivity has elapsed, curl up to sleep!
        // 展开状态下永不入睡（`!expanded`）：用户把岛展开了说明正在关注，此时睡着会很失礼。
        if self.no_interaction_secs >= INACTIVITY_SLEEP_SECS && !expanded {
            self.enter_deep_sleep();
            return;
        }

        // 3. Startup self-introduction + greeting OR periodic companionship chatting (every ~16..28s)!
        // 自我介绍只在每次进场后的第一次触发（`greeted_since_enter` 保证只讲一遍），
        // 说完顺便把下一次闲聊的冷却设在 16~26 秒，节奏不至于太吵。
        if !self.greeted_since_enter {
            self.greeted_since_enter = true;
            self.chat_cooldown = self.rng.range(16.0, 26.0);
            let (text, expr) = self.pick_startup_intro(local_hour, local_minute);
            self.start_chat(text, expr);
            return;
        }
        // 冷却到期 → 主动搭话。这里把 `consecutive_active_emotes` 清零，
        // 因为“说话”本身已经是强表现了，不该再叠加计分导致后续动作被压制。
        if self.chat_cooldown <= 0.0 {
            self.chat_cooldown = self.rng.range(17.0, 29.0);
            let (text, expr) = self.pick_companionship_chat(local_hour, local_minute);
            self.consecutive_active_emotes = 0;
            self.start_chat(text, expr);
            return;
        }

        // 4. Organic human-like pacing: after an expressive emote, naturally settle back into calm
        //    resting or a leisurely stroll rather than whiplash-cycling emotions every 2 seconds!
        // 翻译：这是“人性化节奏”规则。连续超过一次强表现后（或干脆 46% 概率）强制回平静，
        // 所以典型序列是「表情 → 呼吸/散步 → 表情 → …」，而不是「表情 → 表情 → 表情」。
        // 注意 `r` 只取一次随机数却复用于两个判断（<0.46 与 <0.24），因此两者严格相关：
        // 一旦进入平静分支，散步（24%）与呼吸（22%）的占比是固定的，不会因为多抽一次而漂移。
        let r = self.rng.unit();
        if self.consecutive_active_emotes >= 1 || r < 0.46 {
            self.consecutive_active_emotes = 0;
            if r < 0.24 {
                // Leisurely stroll across the compact capsule
                // 若随机目标离当前位置不足 15dp，就改去“对面较远处”：
                // 距离太短的踱步看起来像原地抽搐，还不如走一趟明显的。
                let mut target_x = self.rng.range(-rest_limit, rest_limit);
                if (target_x - self.anchor_x).abs() < 15.0 {
                    target_x = if self.anchor_x >= 0.0 {
                        -rest_limit * self.rng.range(0.40, 0.92)
                    } else {
                        rest_limit * self.rng.range(0.40, 0.92)
                    };
                }
                let dist = (target_x - self.anchor_x).abs();
                self.action = ActionKind::Wander {
                    from_x: self.anchor_x,
                    to_x: target_x,
                };
                self.phase_duration = (1.0 + dist / 34.0).clamp(1.15, 2.4);
                let walk_expr = match self.mood {
                    PetMood::Cheerful | PetMood::Playful if self.rng.unit() < 0.45 => Expression::Happy,
                    PetMood::Curious if self.rng.unit() < 0.35 => Expression::Curious,
                    _ => Expression::Neutral,
                };
                self.expr.set(walk_expr);
            } else {
                // Peaceful natural breathing / looking around (irregular 4.2..8.4s dwell!)
                // 停留时长取 4.2~8.4 秒且随机，是刻意避免形成“每 5 秒动一下”的可预测节拍；
                // 人的停顿本来就不等长，规律节拍会立刻暴露这是程序。
                self.action = ActionKind::IdleBreathe;
                self.phase_duration = self.rng.range(4.2, 8.4);
                let rest_expr = match self.mood {
                    PetMood::Calm => Expression::Neutral,
                    PetMood::Cheerful => {
                        if self.rng.unit() < 0.60 { Expression::Neutral } else { Expression::Happy }
                    }
                    PetMood::Curious => {
                        if self.rng.unit() < 0.68 { Expression::Neutral } else { Expression::Smug }
                    }
                    PetMood::Playful => {
                        if self.rng.unit() < 0.55 { Expression::Neutral } else { Expression::Smug }
                    }
                    PetMood::Pouty => Expression::Neutral,
                };
                self.expr.set(rest_expr);
            }
            return;
        }

        // 5. Pick a mood-coherent expressive moment (lasting a natural 3.0..4.8s, never repeating back-to-back)
        // 候选池按情绪写死（下标即 tag），顺序即“该情绪下最想做的动作”的优先级列表。
        // 池里同一动作在不同情绪下顺序不同，因此同样的标签在不同心情下出现频率也不同。
        self.consecutive_active_emotes += 1;
        let pool: &[u8] = match self.mood {
            PetMood::Calm => &[1, 6, 8, 10, 11],       // Wander, Curious, Shy, Stretch, Yawn
            PetMood::Cheerful => &[3, 8, 10, 1, 9],    // JoyJump, Shy/Love, Stretch, Wander, SmugGroove
            PetMood::Curious => &[6, 1, 7, 9, 10],     // Curious, Wander, Speechless, SmugGroove, Stretch
            PetMood::Playful => &[3, 9, 1, 10, 6],     // JoyJump, SmugGroove, Wander, Stretch, Curious
            PetMood::Pouty => &[4, 5, 7, 11, 1],       // Angry, Sad, Speechless, Yawn, Wander
        };
        let mut tag = pool[self.rng.index(pool.len())];
        // 去重策略：若抽到与上次相同的标签，就从池里取“下一个”候选（而不是重抽）。
        // 重抽有概率连续抽到同一个导致死循环式重复；顺序顺延一定不会与上次相同。
        if tag == self.last_emote_tag {
            tag = pool[(self.rng.index(pool.len()) + 1) % pool.len()];
        }
        self.last_emote_tag = tag;

        match tag {
            1 => {
                let target_x = self.rng.range(-rest_limit, rest_limit);
                let dist = (target_x - self.anchor_x).abs();
                self.action = ActionKind::Wander { from_x: self.anchor_x, to_x: target_x };
                self.phase_duration = (1.0 + dist / 34.0).clamp(1.15, 2.4);
                self.expr.set(if self.rng.unit() < 0.5 { Expression::Neutral } else { Expression::Happy });
            }
            3 => {
                self.action = ActionKind::JoyJump;
                self.phase_duration = self.rng.range(2.4, 3.1);
                let expr = match self.rng.index(3) {
                    0 => Expression::BigSmile,
                    1 => Expression::Sparkle,
                    _ => Expression::Playful,
                };
                self.expr.set(expr);
            }
            4 => {
                self.action = ActionKind::AngryStomp;
                self.phase_duration = self.rng.range(2.8, 3.6);
                self.expr.set(Expression::Angry);
            }
            5 => {
                self.action = ActionKind::SadSigh;
                self.phase_duration = self.rng.range(3.6, 4.6);
                self.expr.set(Expression::Sad);
            }
            6 => {
                self.action = ActionKind::CuriousLook;
                self.phase_duration = self.rng.range(3.0, 4.2);
                self.expr.set(Expression::Curious);
            }
            7 => {
                self.action = ActionKind::SpeechlessFreeze;
                self.phase_duration = self.rng.range(3.0, 3.9);
                self.expr.set(Expression::Speechless);
            }
            8 => {
                self.action = ActionKind::ShyWiggle;
                self.phase_duration = self.rng.range(3.0, 4.0);
                self.expr.set(if self.rng.unit() < 0.52 { Expression::Shy } else { Expression::Love });
            }
            9 => {
                self.action = ActionKind::SmugGroove;
                self.phase_duration = self.rng.range(3.0, 4.0);
                self.expr.set(Expression::Smug);
            }
            10 => {
                self.action = ActionKind::Stretch;
                self.phase_duration = 2.6;
                self.expr.set(Expression::BigSmile);
            }
            // 兜底分支 = tag 11（打哈欠）。把它放在 `_` 上，保证日后新增 tag 时
            // 不会因为漏写分支而编译失败，只会退化成打哈欠（无危害的默认动作）。
            _ => {
                self.action = ActionKind::WakeYawn;
                self.phase_duration = 2.4;
                self.expr.set(Expression::Yawn);
            }
        }
    }

    /// 从「(文本, 表情)」话术池里抽一条，并尽量避免与上一次说过的完全一样。
    ///
    /// 为什么用哈希而不是下标去重：话术池有多个（自我介绍、时段问候、闲聊、睡醒），
    /// 不同池的下标含义不同（下标 0 在不同池里是不同的话）。用文本的 FNV-1a 哈希比较，
    /// 可以跨池判断“这句是不是刚说过”，比维护多套下标状态简单且更可靠。
    ///
    /// 参数 `pool` 必须非空；返回选中的文本与配套表情。
    fn pick_from_pairs(&mut self, pool: &[(&'static str, Expression)]) -> (&'static str, Expression) {
        let mut idx = self.rng.index(pool.len());
        // 内联的 FNV-1a 64 位哈希：偏移基准 + 质数乘子，字节级异或累乘，无需依赖。
        let hash = |s: &str| {
            let mut h = 0xcbf2_9ce4_8422_2325_u64;
            for b in s.bytes() {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x1000_0000_01b3);
            }
            h
        };
        if hash(pool[idx].0) == self.last_chat_hash && pool.len() > 1 {
            idx = (idx + 1) % pool.len();
        }
        self.last_chat_hash = hash(pool[idx].0);
        pool[idx]
    }

    /// 挑选“首次进场的自我介绍”，按时段区分语气。
    ///
    /// 时段划分（分钟数比较）：清晨 05:00~11:30 早安版；11:30~18:00 白天版；
    /// 18:00~22:00 晚间版；其余（22:00~次日 05:00）深夜版。
    /// 每档 4 句，都强调“我是小雨”以完成自我介绍任务。
    fn pick_startup_intro(&mut self, hour: u16, minute: u16) -> (&'static str, Expression) {
        let mins = hour * 60 + minute;
        let pool: &[(&'static str, Expression)] = if (5 * 60..11 * 60 + 30).contains(&mins) {
            &[
                ("早安！我是小雨，今天也来陪你啦~", Expression::BigSmile),
                ("嗨~ 我是小雨助手，新的一天请多关照！", Expression::Happy),
                ("你好呀，我是你的灵动岛小搭档小雨~", Expression::Sparkle),
                ("锵锵~ 小雨报到！早起也要元气满满哦", Expression::BigSmile),
            ]
        } else if (11 * 60 + 30..18 * 60).contains(&mins) {
            &[
                ("嗨~ 我是小雨，初次见面请多关照！", Expression::BigSmile),
                ("你好呀！我是灵动岛的小雨助手~", Expression::Happy),
                ("哈喽！我是小雨，今天来陪你摸鱼啦~", Expression::Sparkle),
                ("你好呀，我是你的桌面小搭档小雨~", Expression::Love),
            ]
        } else if (18 * 60..22 * 60).contains(&mins) {
            &[
                ("晚上好呀！我是小雨，来陪你放松啦~", Expression::Happy),
                ("嗨~ 我是灵动岛的小雨助手，辛苦一天啦！", Expression::Love),
                ("哈喽！我是小雨，晚上也由我陪着你哦~", Expression::BigSmile),
                ("你好呀，我是小雨，很高兴在岛上见到你~", Expression::Sparkle),
            ]
        } else {
            &[
                ("嗨~ 我是小雨，夜深了也来陪你守夜哦~", Expression::Sparkle),
                ("你好呀，我是小雨助手，别熬太晚啦~", Expression::Love),
                ("哈喽！我是你的灵动岛小搭档小雨~", Expression::Happy),
                ("小雨报到~ 深夜有我陪着你不会孤单哦", Expression::Shy),
            ]
        };
        self.pick_from_pairs(pool)
    }

    /// 按时段挑一句“时间点问候”，划分比自我介绍更细（把午休、下午单独拆出来）。
    ///
    /// 六个档位：05:00~09:00 早晨、09:00~11:30 上午、11:30~13:30 午间、
    /// 13:30~18:00 下午、18:00~22:00 晚上、其余为深夜。
    /// 这些句子也会被 `pick_companionship_chat` 以约 25% 概率借用，让闲聊偶尔“看时间说话”。
    fn pick_time_greeting(&mut self, hour: u16, minute: u16) -> (&'static str, Expression) {
        let mins = hour * 60 + minute;
        let pool: &[(&'static str, Expression)] = if (5 * 60..9 * 60).contains(&mins) {
            &[
                ("早上好呀~", Expression::Happy),
                ("早安，元气满满！", Expression::BigSmile),
                ("新的一天加油哦~", Expression::Sparkle),
                ("嗨，小雨来陪你啦", Expression::Happy),
            ]
        } else if (9 * 60..11 * 60 + 30).contains(&mins) {
            &[
                ("上午好呀~", Expression::Happy),
                ("今天也要开心哦", Expression::BigSmile),
                ("嗨~ 小雨在这里", Expression::Sparkle),
                ("忙碌也要记得喝水~", Expression::Happy),
            ]
        } else if (11 * 60 + 30..13 * 60 + 30).contains(&mins) {
            &[
                ("中午好，记得吃饭~", Expression::Happy),
                ("午休一下吧~", Expression::Smug),
                ("干饭时间到啦！", Expression::BigSmile),
                ("小雨陪你午休~", Expression::Love),
            ]
        } else if (13 * 60 + 30..18 * 60).contains(&mins) {
            &[
                ("下午好呀~", Expression::Happy),
                ("喝口水休息一下吧", Expression::Happy),
                ("加油，小雨在呢~", Expression::Sparkle),
                ("稍微伸个懒腰吧~", Expression::BigSmile),
            ]
        } else if (18 * 60..22 * 60).contains(&mins) {
            &[
                ("晚上好呀~", Expression::Happy),
                ("辛苦一天啦~", Expression::Love),
                ("放松一下吧~", Expression::Smug),
                ("小雨给你比心~", Expression::Love),
            ]
        } else {
            &[
                ("夜深啦，早点休息~", Expression::Shy),
                ("别熬太晚哦~", Expression::Happy),
                ("晚安，祝你好梦~", Expression::Love),
                ("小雨陪你守夜呢~", Expression::Sparkle),
            ]
        };
        self.pick_from_pairs(pool)
    }

    /// 挑选一句“陪伴式闲聊”（日常陪伴的主力话术池，共 20 句）。
    ///
    /// 约 25% 概率改走 `pick_time_greeting`，让晚上的闲聊偶尔变成“晚上好呀~”，
    /// 否则天天都是同一批日常台词，用户很快就能背下来了。
    fn pick_companionship_chat(&mut self, hour: u16, minute: u16) -> (&'static str, Expression) {
        // Occasionally weave a time-aware remark into ongoing chat (~25%)
        // 25% 这个比例是“偶尔”与“太突兀”之间的折中：再高就会显得每次都在报时。
        if self.rng.unit() < 0.25 {
            return self.pick_time_greeting(hour, minute);
        }
        // 20 句日常闲聊覆盖“关心身体 / 玩笑调侃 / 陪在身边”三类，
        // 表情也跟着句子走（关心类多为 Happy/Love，玩笑类为 Smug/Playful）。
        const CHAT_POOL: &[(&str, Expression)] = &[
            ("今天过得怎么样呀？", Expression::Curious),
            ("你在忙什么好玩的事呀？", Expression::Curious),
            ("偷偷瞄你一眼~", Expression::Smug),
            ("我在这里陪你呢~", Expression::Happy),
            ("别一直盯着屏幕啦，眨眨眼~", Expression::Happy),
            ("喝口水润润嗓子吧~", Expression::Sparkle),
            ("摸鱼被小雨发现啦~", Expression::Smug),
            ("哼哼，我可是灵动岛常驻嘉宾", Expression::Smug),
            ("要不要听点音乐放松下？", Expression::Curious),
            ("能陪着你真好呀~", Expression::Love),
            ("给你一点点小能量！", Expression::Sparkle),
            ("辛苦啦，摸摸头~", Expression::Love),
            ("稍微活动下肩膀吧~", Expression::BigSmile),
            ("今天天气怎么样呢？", Expression::Curious),
            ("嗯...突然想和你聊两句~", Expression::Shy),
            ("小雨随时都在岛上等你哦", Expression::Happy),
            ("专注的时候你超酷的！", Expression::Sparkle),
            ("累了就停下来歇两分钟吧", Expression::Love),
            ("嘿嘿，猜猜我现在什么心情？", Expression::Playful),
            ("有没有想好下一顿吃什么呀？", Expression::Curious),
        ];
        self.pick_from_pairs(CHAT_POOL)
    }

    /// 挑选“睡醒后的第一句话”（独立话术池，共 6 句）。
    ///
    /// 与普通闲聊分开，是因为刚睡醒的语气（“呼~ 睡得好香呀”）放到平时会显得莫名其妙，
    /// 而普通闲聊放到刚睡醒时又会像没睡过——两种语境不能混用。
    fn pick_post_sleep_chat(&mut self) -> (&'static str, Expression) {
        const WAKE_POOL: &[(&str, Expression)] = &[
            ("呼~ 睡得好香呀", Expression::Happy),
            ("唔...伸个大懒腰，满血复活！", Expression::BigSmile),
            ("发呆好久啦，你在忙什么呢？", Expression::Curious),
            ("偷偷睡了一觉，没被发现吧~", Expression::Shy),
            ("唔...刚刚眯了一小会儿~", Expression::Happy),
            ("醒啦醒啦，继续陪你呀！", Expression::Sparkle),
        ];
        self.pick_from_pairs(WAKE_POOL)
    }
}

/// 计算胶囊宽度为 `pill_w` 时，角色可安全左右漫游的**半宽**上限。
///
/// 减去 23.0 是为了给左右两只悬浮手留出余量：手在身体两侧展开，加上朝向胶囊端部圆弧的内缩，
/// 如果按 `pill_w/2` 满幅漫游，手会被胶囊端部裁掉。`max(0.0)` 保证极窄胶囊时不出负数。
///
/// Computes the maximum safe horizontal roam half-width inside a pill of width `pill_w`
/// so both floating hands remain cleanly visible inside the capsule curve.
#[inline]
pub fn roam_half_limit(pill_w: f32) -> f32 {
    (pill_w * 0.5 - 23.0).max(0.0)
}

/// 行为导演的回归测试集。
///
/// 因为这些测试依赖“确定性的随机序列”，所有用例都必须传固定 seed；
/// 若修改了 `pick_next_action` 的抽样次数或顺序，部分用例的断言可能会失败，
/// 那说明行为分布真的变了，而不是测试“太脆弱”——请先确认这是想要的改动。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jump_scare_and_sneak_crawl_enter_from_clipped_outside_and_become_active() {
        for style in [
            EnterStyle::JumpScare,
            EnterStyle::SneakCrawl,
            EnterStyle::SlidePeek { from_left: true },
            EnterStyle::SlidePeek { from_left: false },
        ] {
            let mut ctrl = XiaoyuController::new(42);
            ctrl.start_enter_with_style(style, XIAOYU_COMPACT_REST_W);
            assert!(matches!(ctrl.lifecycle(), XiaoyuLifecycle::Entering(_)));

            for _ in 0..160 {
                ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 10, 0, false);
            }
            assert_eq!(ctrl.lifecycle(), XiaoyuLifecycle::Active);
            let limit = roam_half_limit(XIAOYU_COMPACT_REST_W) + 1.0;
            assert!(
                ctrl.body_x.abs() <= limit,
                "after entering with {:?}, body_x={} exceeded roam limit {}",
                style,
                ctrl.body_x,
                limit
            );
        }
    }

    #[test]
    fn exit_animations_finish_cleanly_to_hidden() {
        for style in [ExitStyle::LeapOut { to_right: true }, ExitStyle::SneakOut] {
            let mut ctrl = XiaoyuController::new(99);
            ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);
            for _ in 0..80 {
                ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 14, 30, false);
            }
            ctrl.start_exit_with_style(style);
            assert!(ctrl.is_exiting());

            for _ in 0..80 {
                ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 14, 30, false);
            }
            assert_eq!(ctrl.lifecycle(), XiaoyuLifecycle::Hidden);
            assert!(!ctrl.is_visible());
        }
    }

    #[test]
    fn ongoing_chat_continues_beyond_initial_greeting_with_natural_rhythm() {
        let mut ctrl = XiaoyuController::new(123456);
        ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);

        let mut distinct_chats = std::collections::HashSet::new();
        for _ in 0..(60 * 55) {
            // Keep awake with periodic activity
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 14, 15, false);
            if let Some(msg) = ctrl.active_greeting() {
                distinct_chats.insert(msg);
            }
        }
        assert!(
            distinct_chats.len() >= 2,
            "expected Xiaoyu to chat again after initial greeting, only saw {:?}",
            distinct_chats
        );
    }

    #[test]
    fn inactivity_for_one_minute_triggers_sleep_then_wake_yawn_stretch_and_chat() {
        let mut ctrl = XiaoyuController::new(777);
        ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);

        let mut saw_sleep = false;
        let mut saw_yawn = false;
        let mut saw_stretch = false;
        let mut saw_post_sleep_chat = false;

        // Simulate 160 seconds with zero user interaction
        for _ in 0..(60 * 160) {
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 15, 0, false);
            match ctrl.current_action() {
                ActionKind::DeepSleep => saw_sleep = true,
                ActionKind::WakeYawn if saw_sleep => saw_yawn = true,
                ActionKind::Stretch if saw_yawn => saw_stretch = true,
                ActionKind::WaveGreet { .. } if saw_stretch && ctrl.active_greeting().is_some() => {
                    saw_post_sleep_chat = true;
                }
                _ => {}
            }
        }
        assert!(saw_sleep, "Xiaoyu should fall asleep after 1 minute of inactivity");
        assert!(saw_yawn, "Xiaoyu should wake up with a yawn after sleeping");
        assert!(saw_stretch, "Xiaoyu should stretch after yawning");
        assert!(saw_post_sleep_chat, "Xiaoyu should chat with the user after waking & stretching");
    }

    #[test]
    fn repeated_expand_and_collapse_never_overflows_compact_pill_bounds() {
        let mut ctrl = XiaoyuController::new(2026);
        ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);
        for _ in 0..80 {
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 11, 0, false);
        }

        let pill_x = 278.0_f32;
        let pill_y = 10.0_f32;
        for step in 0..600 {
            let expanded = (step / 25) % 2 == 1;
            let morph_t = if expanded { 1.0 } else { 0.0 };
            let pill_w = if expanded { 320.0 } else { XIAOYU_COMPACT_REST_W };
            let pill_h = if expanded { XIAOYU_EXPANDED_H } else { XIAOYU_COMPACT_H };
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 11, 0, expanded);
            let frame = ctrl.frame_for_unified_morph(pill_x, pill_y, pill_w, pill_h, morph_t, None);
            let (cx, _) = frame.rig.body_center;
            assert!(
                cx >= pill_x + 20.0 && cx <= pill_x + pill_w - 20.0,
                "step {step} (expanded={expanded}): Xiaoyu center {cx:.1} overflowed pill [{:.1}, {:.1}]",
                pill_x,
                pill_x + pill_w
            );
        }
    }

    #[test]
    fn speech_wave_exits_and_contracts_pill_smoothly_without_position_jump() {
        let mut ctrl = XiaoyuController::new(20261204);
        ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);
        // Advance until first WaveGreet begins
        let mut started = false;
        for _ in 0..300 {
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 12, 0, false);
            if matches!(ctrl.current_action(), ActionKind::WaveGreet { .. }) {
                started = true;
                break;
            }
        }
        assert!(started, "expected WaveGreet to start after entering");

        let mut saw_entering = false;
        let mut saw_holding = false;
        let mut saw_exiting = false;
        let mut saw_shrink_during_exit = false;
        let mut prev_local_x: Option<f32> = None;
        let mut max_local_dx = 0.0_f32;
        let mut pill_w_spring = crate::physics::Spring::new(XIAOYU_COMPACT_REST_W, 290.0, 0.28);

        for _ in 0..340 {
            let target_w = if ctrl.compact_width_greeting().is_some() {
                200.0
            } else {
                XIAOYU_COMPACT_REST_W
            };
            pill_w_spring.set_target(target_w);
            pill_w_spring.update(1.0 / 60.0, 0.05);
            let pill_w = pill_w_spring.value;
            let pill_x = (680.0 - pill_w) * 0.5;

            ctrl.tick(1.0 / 60.0, target_w, 12, 0, false);
            let frame =
                ctrl.frame_for_unified_morph(pill_x, 10.0, pill_w, XIAOYU_COMPACT_H, 0.0, None);
            match frame.chat_wave {
                XiaoyuChatWave::Entering => saw_entering = true,
                XiaoyuChatWave::Holding => saw_holding = true,
                XiaoyuChatWave::Exiting => {
                    saw_exiting = true;
                    if ctrl.compact_width_greeting().is_none() {
                        saw_shrink_during_exit = true;
                    }
                }
                XiaoyuChatWave::None => {}
            }
            let local_x = frame.rig.body_center.0 - pill_x;
            if let Some(prev) = prev_local_x {
                max_local_dx = max_local_dx.max((local_x - prev).abs());
            }
            prev_local_x = Some(local_x);
        }

        assert!(saw_entering && saw_holding && saw_exiting, "expected full Entering -> Holding -> Exiting wave cycle");
        assert!(saw_shrink_during_exit, "pill should start contracting cleanly during wave exit");
        assert!(
            max_local_dx < 4.5,
            "Xiaoyu should glide smoothly relative to pill rim with zero jump on chat enter/exit, max_local_dx={max_local_dx:.2}"
        );
    }
}
