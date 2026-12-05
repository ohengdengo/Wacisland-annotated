//! 歌词模块总入口：负责歌词的抓取、缓存、评分择优与时间轴推进。
//!
//! 整体结构自下而上分为三层：
//! - **网络层**（`http` / `sources`）：对接 QQ 音乐、网易云、LRCLIB 等歌词源；
//! - **控制层**（本文件）：`LyricController` 以「命令通道 + 独立 worker 线程」的方式
//!   异步抓取歌词，并用 `generation` 计数做取消，避免旧请求回写覆盖新歌；
//! - **展示层**（`lrc` / `scoring`）：LRC 解析、匹配打分，以及 `LyricTimeline`
//!   把 SMTC 播放进度平滑成「可用的当前秒数」，供 UI 逐帧取当前行。
//!
//! 线程模型：控制器只做轻量派发（含 0ms 同步缓存命中），真正的网络请求在
//! `wacisland-lyrics` worker 线程内串行执行；自动模式下再由该 worker 派生
//! 3 个 `wacisland-lrc-src` 线程并发请求各歌词源。

pub mod http;
pub mod lrc;
pub mod scoring;
pub mod sources;

use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::{self, Receiver, RecvTimeoutError, Sender},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, ThreadMemoryPriority, MEMORY_PRIORITY_BELOW_NORMAL,
    MEMORY_PRIORITY_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::config::{AppConfig, LyricSource, LyricSourceMode};
use crate::logger;
use crate::lyrics::lrc::{is_credit_line, LyricLine};
use crate::lyrics::scoring::{
    auto_source_priority_bonus, build_track_query, is_eligible_for_lyrics, source_tiebreak_rank,
    TrackQuery,
};
use crate::lyrics::sources::{fetch_from_source, SourceMatch};
use crate::smtc::MediaSnapshot;

/// 自定义窗口消息：歌词内容已更新，通知 UI 线程重绘。
/// 取 `WM_APP + 103` 而非注册消息，避免额外的 `RegisterWindowMessageW` 调用。
pub const WM_APP_LYRICS_UPDATED: u32 = 0x8000 + 103;

/// 自动模式下的「快速决策窗口」：只要已有至少一个源返回同步歌词，就最多再等 900ms。
/// 目的：在保证多源覆盖的同时，把切歌后的歌词出现延迟压到用户无感的水平。
/// Auto-mode fast decision budget (< 1.0s) when >= 1 source already returned synced lyrics.
const AUTO_FAST_WINDOW: Duration = Duration::from_millis(900);
/// 硬超时上限（< 3.0s）：无论多慢/被墙的源，都不能拖住整轮匹配。
/// Strict hard timeout (< 3.0s) so slow/blocked sources never stall matching.
const HARD_TIMEOUT: Duration = Duration::from_millis(2800);
/// 切歌防抖窗口：把「连续点下一首」产生的多次切换合并成一次请求，60ms 不会让人察觉延迟。
/// Coalesces rapid skip-next clicks without noticeable delay.
const SKIP_DEBOUNCE: Duration = Duration::from_millis(60);
/// 内存 LRU 缓存容量上限（以「歌」为单位），刻意取小值以压低常驻内存。
/// Bounded in-memory LRU cache capacity (keeps RAM footprint minimal).
const CACHE_CAPACITY: usize = 16;

/// 前奏/间奏人声进入前，KTV 三点倒计时的时长（3 拍约 3.2 秒）。
/// KTV 3-dot countdown duration before intro/interlude vocal entry (3 beats ~ 3.2s).
pub const COUNTDOWN_WINDOW_SECS: f64 = 3.2;
/// 倒计时的最小前奏时长：前奏太短（< 3.5s）就不倒计时，否则闪一下就跳行，反而像卡顿。
const INTRO_MIN_LEAD_SECS: f64 = 3.5;
/// 判定为「间奏」的最小行间空隙（秒）。超过即认为中间是纯伴奏段，可插入倒计时。
const INTERLUDE_MIN_GAP_SECS: f64 = 10.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LyricDisplayCue<'a> {
    None,
    Line(&'a str),
    /// KTV 风格三点倒计时（用于前奏或间奏后的人声进入前）。
    /// 借用 `self.lines` 中的字符串切片，避免每帧克隆歌词文本。
    /// KTV-style 3-dot countdown before intro or interlude vocal entry.
    Countdown { remaining_secs: f32 },
}

/// 同时跟踪的 SMTC 会话数量上限（多播放器切换时用于时间轴保活），超出即淘汰最旧会话。
/// Maximum number of concurrent SMTC sessions tracked for multi-session timeline keep-alive.
const MAX_TRACKED_SESSIONS: usize = 8;
/// 会话消失后的宽限窗口：等这么久仍未见该会话才真正移除，用来吸收 WinRT 偶发抖动。
/// Grace window before evicting a vanished SMTC session (absorbs transient WinRT hiccups).
const SESSION_EVICT_GRACE: Duration = Duration::from_secs(3);

/// 生成「单会话内一首歌」的规范身份键，用于防止跨曲目/跨会话的歌词残留。
///
/// 参数：`app_id` 播放器标识（Windows 上通常是小写 exe 名）、`title`/`artist` 会先 trim。
/// 返回：`app_id\0title\0artist`，用 `\0` 作分隔符，避免标题里的空格等字符造成歧义；
/// `app_id` 统一转小写，因为不同接口大小写不一致，但比较时应视为同一播放器。
///
/// Canonical per-session track identity key used to prevent cross-track / cross-session residue.
pub fn make_track_key(app_id: &str, title: &str, artist: &str) -> String {
    format!("{}\0{}\0{}", app_id.to_ascii_lowercase(), title.trim(), artist.trim())
}

/// 判断既有 `key` 是否仍对应当前 SMTC 快照（即「还是同一首歌」）。
///
/// 采用「按长度切分 + 逐段 strip_prefix」的方式解析，避免为一个高频调用分配 `Vec`；
/// 任一环节不匹配即返回 `false`。注意：这里按字节长度切分，`\0` 前必须是合法 UTF-8
/// 边界，实际由 `split_at_checked` 兜底，异常时安全返回 `false`。
pub(crate) fn track_key_matches(key: &str, media: &MediaSnapshot) -> bool {

    let Some((app_id, rest)) = key.split_at_checked(media.app_id.len()) else {
        return false;
    };
    app_id.eq_ignore_ascii_case(&media.app_id)
        && rest.strip_prefix('\0')
            .and_then(|rest| rest.strip_prefix(media.title.trim()))
            .and_then(|rest| rest.strip_prefix('\0')) == Some(media.artist.trim())
}

/// 一首已成功匹配的歌词，作为「不可变快照」在控制器/worker/UI 之间以 `Arc` 共享。
///
/// 不可变是关键：多线程下替换 `Arc` 即等于原子切换，无需加锁读取内容。
#[derive(Debug, Clone)]
pub struct LyricTrack {
    /// 媒体会话的曲目版本号，用于区分「同一 key 但已是新一次播放」（如重复播放同一首）。
    pub track_revision: u64,
    /// 规范身份键（见 [`make_track_key`]），用于校验这份歌词是否仍属于当前曲目。
    pub track_key: String,
    /// 歌词来源，UI 可据此显示来源角标。
    pub source: LyricSource,
    /// 匹配得分，便于排查「为什么选了这一份」。
    pub score: i32,
    /// 按时间升序排列的歌词行（含间奏标记），是 `line_index_at` 二分查找的前提。
    pub lines: Vec<LyricLine>,
    /// 歌曲总时长；部分源可能缺失，故为 `Option`。
    pub duration_secs: Option<f64>,
}

impl LyricTrack {
    /// 二分查找 `effective_secs` 时刻应显示的行下标（可能是上一行仍在唱）。
    ///
    /// 返回 `None` 表示尚未到第一行（如前奏早期，UI 应显示空或封面）。
    ///
    /// 实现要点：`partition_point` 返回第一个「时间 > 当前时刻」的位置，
    /// 因此命中的行是它减一；用 `checked_sub` 而非 `- 1` 是为了在下标为 0 时
    /// 安全返回 `None` 而不是下溢 panic。
    /// Binary-searches for the active lyric line index at `effective_secs`.
    pub fn line_index_at(&self, effective_secs: f64) -> Option<usize> {
        if self.lines.is_empty() || effective_secs < self.lines[0].time_secs {
            return None;
        }
        // partition_point 要求序列按谓词单调（这里 lines 必然按 time_secs 升序），
        // 复杂度 O(log n)，每帧调用也不会成为瓶颈。
        let idx = self
            .lines
            .partition_point(|l| l.time_secs <= effective_secs);
        idx.checked_sub(1)
    }

    /// 计算紧凑岛（compact island）在 `effective_secs` 时刻应展示的内容。
    ///
    /// 规则：
    /// - 唱完一行后继续保持该行，直到下一行开始才切换，绝不提前清空或跳行；
    /// - 前奏或长间奏结束前最后 3.2 秒，显示 KTV 三点倒计时；
    /// - 播放接近曲尾时清空最后一行，避免「已播完但歌词还挂着」的残留。
    /// Resolves what the compact island should show at `effective_secs`:
    /// - Holds the current sung line until the next line arrives (never clears/switches early).
    /// - Shows a 3-dot KTV countdown during the final `3.2s` before intro or interlude vocals.
    pub fn display_cue_at(&self, effective_secs: f64) -> LyricDisplayCue<'_> {
        if self.lines.is_empty() {
            return LyricDisplayCue::None;
        }

        let first_vocal_idx = self
            .lines
            .iter()
            .position(|l| !is_credit_line(&l.text))
            .unwrap_or(0);
        let cur_idx = self.line_index_at(effective_secs);

        // 第一句人声前是「前奏倒计时」：
        // 只有当人声起点足够靠后（>= 3.5s），且距离它 <= 3.2s 时才显示倒计时，
        // 否则维持上一行/空状态，避免短前奏刚亮起就跳到下一句、观感像卡顿。
        // Intro countdown before the first vocal line
        if cur_idx.is_none_or(|i| i < first_vocal_idx) {
            let vocal_time = self.lines[first_vocal_idx].time_secs;
            let rem = vocal_time - effective_secs;
            if vocal_time >= INTRO_MIN_LEAD_SECS && rem > 0.0 && rem <= COUNTDOWN_WINDOW_SECS {
                return LyricDisplayCue::Countdown {
                    remaining_secs: rem as f32,
                };
            }
            return cur_idx
                .map(|i| LyricDisplayCue::Line(self.lines[i].text.as_str()))
                .unwrap_or(LyricDisplayCue::None);
        }

        let i = cur_idx.unwrap();
        // 间奏倒计时：行与行之间的空隙可能是纯伴奏段。
        // 判定条件为「LRC 显式标记了间奏」或「间隔超过 10.5 秒」，
        // 满足时在下一句进入前 3.2 秒显示三点倒计时，提示用户准备开唱。
        // Interlude countdown before the next vocal line after a long instrumental break
        if let Some(next) = self.lines.get(i + 1) {
            let cur = &self.lines[i];
            let gap = next.time_secs - cur.time_secs;
            let rem = next.time_secs - effective_secs;
            let is_interlude = cur.explicit_interlude_after || gap >= INTERLUDE_MIN_GAP_SECS;
            if is_interlude && rem > 0.0 && rem <= COUNTDOWN_WINDOW_SECS {
                return LyricDisplayCue::Countdown {
                    remaining_secs: rem as f32,
                };
            }
        }

        // 曲尾残留保护：当最后一行已经唱完、且播放位置已到曲终（留 0.35s 余量），
        // 就清空歌词而不是把最后一句钉在屏幕上；额外要求距最后一行至少 4 秒，
        // 防止某些源把曲尾信息写成最后一行时被过早清掉。
        // End-of-song residue guard: once playback reaches the end of the track past the final
        // lyric line, clear the finished song's last line instead of leaving it stuck on screen.
        if i + 1 == self.lines.len() {
            if let Some(dur) = self.duration_secs {
                if dur > 10.0
                    && effective_secs >= (dur - 0.35).max(0.0)
                    && effective_secs >= self.lines[i].time_secs + 4.0
                {
                    return LyricDisplayCue::None;
                }
            }
        }

        // Hold current line cleanly until the next line starts
        LyricDisplayCue::Line(self.lines[i].text.as_str())
    }
}

/// 歌词 LRU 缓存的键：由「请求方式 + 清洗后的曲名/歌手 + 时长档」组成。
///
/// 注意点：键里刻意不含 `track_revision`/`app_id`——因为不同会话播放同一首歌
/// 应当复用同一份歌词；命中后再用当前快照的 revision/key 重新打标即可。
#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheKey {
    mode: LyricSourceMode,
    manual_source: LyricSource,
    title: String,
    artist: String,
    /// 时长按 2 秒取整成一个「桶」，容忍各源给出的时长有几秒偏差。
    duration_bucket: u32,
}

impl CacheKey {
    /// 由一次请求参数构造缓存键。
    ///
    /// 自动模式下 `manual_source` 归一化为 `QqMusic`，使「同样的曲目」在自动/手动
    /// 之间不会因残留字段不同而错过缓存；曲名/歌手统一小写以忽略大小写差异。
    fn from_request(mode: LyricSourceMode, manual_source: LyricSource, query: &TrackQuery) -> Self {
        Self {
            mode,
            manual_source: if mode == LyricSourceMode::Auto {
                LyricSource::QqMusic
            } else {
                manual_source
            },
            title: query.clean_title.to_lowercase(),
            artist: query.clean_artist.to_lowercase(),
            duration_bucket: (query.duration_secs / 2.0).round().max(0.0) as u32,
        }
    }
}

/// 一次待执行的抓取任务（从控制器投递给 worker）。
///
/// 除查询参数外，还携带两样「防串台」信息：
/// - `generation`：派发时的代际号，worker 写回前必须复核，过期则丢弃；
/// - `cancel`：本任务的取消旗标，切歌/清空时会被置位，网络层轮询它提前中止。
struct FetchJob {
    generation: u64,
    track_revision: u64,
    track_key: String,
    query: TrackQuery,
    mode: LyricSourceMode,
    manual_source: LyricSource,
    cancel: Arc<AtomicBool>,
}

/// worker 命令通道的消息类型——控制器与抓取线程之间唯一的通信方式。
///
/// 为什么用「消息通道」而不是共享变量轮询：
/// - 线程只需阻塞在 `recv()` 上，空闲时不占 CPU；
/// - `Fetch` 携带完整任务描述，worker 无需回读控制器状态，天然避免锁竞争；
/// - 通道本身有序（FIFO），配合防抖即可让旧任务在被新任务取代时自动作废。
enum WorkerMsg {
    /// 抓取一份新歌词；worker 可能把它与前后的请求合并/淘汰。
    Fetch(FetchJob),
    /// 清空当前歌词（会话结束、歌词功能关闭等）。
    Clear,
    /// 收到即退出 worker 线程（由 `Drop` 发出，保证线程不泄漏）。
    Stop,
}

/// 请求签名：用于「同一请求不重复派发」的去重。
///
/// 与缓存键不同，它包含 `track_revision`，因此同一首歌重新播放（revision 变化）
/// 仍会重新走一次流程，避免复用过期的曲目状态。
#[derive(Debug, Clone, PartialEq, Eq)]
struct RequestSignature {
    track_revision: u64,
    track_key: String,
    mode: LyricSourceMode,
    manual_source: LyricSource,
}

/// 共享 LRU 缓存：`VecDeque` 头部为最近使用项，尾部为最久未用项。
///
/// 容量只有 `CACHE_CAPACITY`（16），所以用线性 `position`/`retain` 完全够用，
/// 不必引入哈希表 + 双向链表的复杂结构。
type SharedLyricCache = Arc<Mutex<VecDeque<(CacheKey, Arc<LyricTrack>)>>>;

/// 歌词控制器：对外只暴露「同步一首歌的歌词」与「清空」，内部把网络工作丢给 worker。
///
/// 所有字段都是 `Arc` 或 `Mutex`，因为控制器自身可能被 UI 线程持有，
/// 而 worker 线程需要共享同一份状态；`cmd_tx` 是唯一的跨线程命令入口。
pub struct LyricController {
    /// 当前应展示的歌词；`None` 表示暂无（空锁 = 读取时被 poison，按无歌词处理）。
    current: Arc<Mutex<Option<Arc<LyricTrack>>>>,
    /// 与 worker 共享的 LRU 缓存，控制器侧做「0ms 同步命中」，worker 侧负责回填。
    cache: SharedLyricCache,
    /// 代际计数器：每次切歌/清空自增，worker 只有代际相等才允许写回。
    generation: Arc<AtomicU64>,
    /// 当前在飞请求的取消旗标；被替换时旧旗标先置 true，令网络层尽快退出。
    active_cancel: Mutex<Arc<AtomicBool>>,
    /// 上一次已派发的请求签名，用于过滤重复的 `sync_media` 调用。
    last_sig: Mutex<Option<RequestSignature>>,
    /// 发往 worker 的命令通道（发送端）。
    cmd_tx: Sender<WorkerMsg>,
    /// 主窗口句柄（以 `isize` 存储以便 `Send`），worker 用它 `PostMessage` 通知 UI。
    notify_hwnd: Arc<Mutex<isize>>,
}

impl LyricController {
    /// 创建控制器并拉起后台 worker 线程。
    ///
    /// 线程名固定为 `wacisland-lyrics`，栈只给 256KB —— 因为该线程只做 HTTP 调度
    /// 与解析，不递归、不开大局部数组。`spawn` 失败时静默忽略：此时控制器仍可用，
    /// 只是永远等不到歌词（不 panic，避免拖垮整个应用启动）。
    pub fn start() -> Self {
        let current = Arc::new(Mutex::new(None));
        let cache: SharedLyricCache = Arc::new(Mutex::new(VecDeque::with_capacity(CACHE_CAPACITY)));
        let generation = Arc::new(AtomicU64::new(0));
        let notify_hwnd = Arc::new(Mutex::new(0isize));
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerMsg>();

        let cur_clone = Arc::clone(&current);
        let cache_clone = Arc::clone(&cache);
        let gen_clone = Arc::clone(&generation);
        let hwnd_clone = Arc::clone(&notify_hwnd);

        let _ = thread::Builder::new()
            .name("wacisland-lyrics".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                lyrics_worker_loop(cmd_rx, cur_clone, cache_clone, gen_clone, hwnd_clone);
            });

        Self {
            current,
            cache,
            generation,
            active_cancel: Mutex::new(Arc::new(AtomicBool::new(false))),
            last_sig: Mutex::new(None),
            cmd_tx,
            notify_hwnd,
        }
    }

    /// 记录主窗口句柄，worker 后续用它 `PostMessage(WM_APP_LYRICS_UPDATED)` 通知刷新。
    ///
    /// 传 `HWND` 本身不是 `Send`，这里降到 `isize` 存入 `Mutex`，只在真正调用
    /// Win32 API 时再还原，避免给整个结构体加 `unsafe impl Send`。
    pub fn set_notify_hwnd(&self, hwnd: HWND) {
        if let Ok(mut g) = self.notify_hwnd.lock() {
            *g = hwnd.0 as isize;
        }
    }

    /// 取当前歌词快照（`Arc` 克隆，开销极小）；无歌词或锁被 poison 时返回 `None`。
    pub fn current_track(&self) -> Option<Arc<LyricTrack>> {
        self.current.lock().ok().and_then(|g| g.clone())
    }

    /// 取消在飞抓取并清空当前歌词（会话结束、歌词开关关闭时调用）。
    ///
    /// 注意 `generation` 在两种分支里都会自增：即便 `current` 锁被 poison，
    /// 也必须让代际推进，否则 worker 仍可能把旧请求的结果写回来。
    /// 之后把 `active_cancel` 换成一枚全新的「未取消」旗标，供下一次请求使用。
    /// Cancels in-flight fetches and clears current lyrics (e.g., session ended or lyrics disabled).
    pub fn clear(&self) {
        if let Ok(mut cur) = self.current.lock() {
            self.generation.fetch_add(1, Ordering::SeqCst);
            *cur = None;
        } else {
            self.generation.fetch_add(1, Ordering::SeqCst);
        }
        if let Ok(mut c) = self.active_cancel.lock() {
            c.store(true, Ordering::Relaxed);
            *c = Arc::new(AtomicBool::new(false));
        }
        if let Ok(mut sig) = self.last_sig.lock() {
            *sig = None;
        }
        let _ = self.cmd_tx.send(WorkerMsg::Clear);
    }

    /// 把歌词抓取与最新的 SMTC 快照、用户配置对齐——整个控制器的核心入口。
    ///
    /// 流程：
    /// 1. 歌词被关闭或没有会话 → 若有残留则清空并直接返回；
    /// 2. 构造请求签名，与上次相同则去重返回（避免每帧重复派发）；
    /// 3. 推进 `generation` 并取消旧请求（在 `current` 锁内完成，杜绝竞态）；
    /// 4. 不可唱/无曲名 → 直接返回；
    /// 5. 同步查 LRU 缓存，命中即 0ms 呈现（多会话切回时不会闪白）；
    /// 6. 未命中才投递 `WorkerMsg::Fetch` 交给后台线程。
    ///
    /// Synchronizes lyric fetching with the latest SMTC snapshot and user config.
    /// Serves cached tracks synchronously in 0ms (zero flash on multi-session switch-back),
    /// and atomically clears stale lyrics on cache miss or ineligible tracks.
    pub fn sync_media(&self, media: &MediaSnapshot, cfg: &AppConfig) {
        // 关闭歌词或没有会话时不必再往下走；这里只在「确实有东西要清」时调用 clear，
        // 否则每帧都会产生一次无意义的 generation 自增与通道消息。
        if !cfg.lyrics_enabled || !media.has_session {
            let had_any = self.last_sig.lock().is_ok_and(|g| g.is_some())
                || self.current.lock().is_ok_and(|g| g.is_some());
            if had_any {
                self.clear();
            }
            return;
        }

        let track_key = make_track_key(&media.app_id, &media.title, &media.artist);
        let sig = RequestSignature {
            track_revision: media.track_revision,
            track_key: track_key.clone(),
            mode: cfg.lyrics_source_mode,
            manual_source: cfg.lyrics_manual_source,
        };
        // 签名去重：`sync_media` 由 UI 每帧调用，签名不变说明是同一次请求，
        // 直接 return，避免重复派发与重复推进 generation。
        {
            let Ok(mut last) = self.last_sig.lock() else {
                return;
            };
            if last.as_ref() == Some(&sig) {
                return;
            }
            *last = Some(sig);
        }

        // 取消上一次在飞请求。关键点：generation 的自增必须发生在 `current` 锁内，
        // 这样「worker 校验代际」与「这里推进代际 + 清空」互斥，
        // worker 不可能在我们推进之后、清空之前抢先把旧歌词写进去。
        // Cancel any previous in-flight fetch; bump generation under `current` lock so a
        // finishing background worker can NEVER race past us and write stale lyrics!
        let next_gen = if let Ok(mut cur) = self.current.lock() {
            let g = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
            *cur = None;
            g
        } else {
            self.generation.fetch_add(1, Ordering::SeqCst) + 1
        };
        let cancel = Arc::new(AtomicBool::new(false));
        // 替换取消旗标：先把旧旗标置 true（让旧请求的网络轮询尽快收手），
        // 再把新旗标装进去供本次请求使用。
        if let Ok(mut active) = self.active_cancel.lock() {
            active.store(true, Ordering::Relaxed);
            *active = Arc::clone(&cancel);
        }

        // 不可唱的内容（视频广告、无曲名的网页播放等）不必抓歌词。
        if !is_eligible_for_lyrics(&media.app_id, &media.title, &media.artist) {
            return;
        }

        // 清洗曲名/歌手（去掉「feat.」「官方版」等噪声），并构造时长等辅助信息。
        let query = build_track_query(
            &media.title,
            &media.artist,
            &media.album,
            media.duration_secs,
        );
        if query.clean_title.is_empty() {
            return;
        }

        // 0ms 同步 LRU 命中：切回此前抓过的会话时立即恢复歌词，
        // 省掉一次 60ms 级别的空白闪烁与不必要的 worker 往返。
        // 0ms synchronous LRU cache lookup: instant keep-alive when switching back to a
        // previously fetched session (eliminates 60ms blank flash & unnecessary worker hops).
        let cache_key = CacheKey::from_request(cfg.lyrics_source_mode, cfg.lyrics_manual_source, &query);
        if let Ok(mut cache) = self.cache.lock() {
            if let Some(pos) = cache.iter().position(|(k, _)| k == &cache_key) {
                if let Some((_, cached)) = cache.remove(pos) {
                    // 缓存中的 `LyricTrack` 携带的是上次会话的 key/revision，
                    // 这里用当前快照重新打标，避免 UI 侧身份校验失败；
                    // 歌词行本身保持不变，只克隆一次 `Vec` 的元数据。
                    let retagged = Arc::new(LyricTrack {
                        track_revision: media.track_revision,
                        track_key: track_key.clone(),
                        source: cached.source,
                        score: cached.score,
                        lines: cached.lines.clone(),
                        duration_secs: cached.duration_secs,
                    });
                    // 命中即移到队首，维持 LRU 顺序。
                    cache.push_front((cache_key, cached));
                    if let Ok(mut cur) = self.current.lock() {
                        // 二次校验代际：加锁期间可能已被其他路径推进，此时不应写入。
                        if self.generation.load(Ordering::SeqCst) == next_gen {
                            *cur = Some(retagged);
                        }
                    }
                    return;
                }
            }
        }

        // 缓存未命中，交给 worker 异步抓取；`generation` 一并带上供写回前复核。
        let _ = self.cmd_tx.send(WorkerMsg::Fetch(FetchJob {
            generation: next_gen,
            track_revision: media.track_revision,
            track_key,
            query,
            mode: cfg.lyrics_source_mode,
            manual_source: cfg.lyrics_manual_source,
            cancel,
        }));
    }
}

impl Drop for LyricController {
    /// 析构时推进代际并发出 `Stop`，让 worker 线程干净退出；
    /// 同时置位取消旗标，使正在进行的网络请求不会白等到超时才结束。
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(c) = self.active_cancel.lock() {
            c.store(true, Ordering::Relaxed);
        }
        let _ = self.cmd_tx.send(WorkerMsg::Stop);
    }
}

/// 向主窗口投递「歌词已更新」消息，触发 UI 侧重绘。
///
/// `0` 表示尚未绑定窗口（启动早期），此时静默跳过；`PostMessageW` 的返回值
/// 只表示消息是否入队，失败也无补救手段，因此直接忽略。
fn post_lyrics_updated(notify_hwnd: &Arc<Mutex<isize>>) {
    if let Ok(raw) = notify_hwnd.lock() {
        let ptr = *raw;
        if ptr != 0 {
            unsafe {
                let _ = PostMessageW(
                    HWND(ptr as *mut _),
                    WM_APP_LYRICS_UPDATED,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// worker 主循环：串行消费 `WorkerMsg`，执行抓取并把结果写回 `current`。
///
/// 参数：
/// - `rx`：命令接收端，阻塞等待控制器派发；
/// - `current` / `shared_cache` / `generation`：与控制器共享的状态；
/// - `notify_hwnd`：写回成功后用它通知 UI。
///
/// 循环内的三次代际校验（防抖后、抓取后、写回时）是整套取消机制的核心：
/// 只要期间有更新的请求推进了代际，当前任务就默默作废，绝不覆盖新歌词。
fn lyrics_worker_loop(
    rx: Receiver<WorkerMsg>,
    current: Arc<Mutex<Option<Arc<LyricTrack>>>>,
    shared_cache: SharedLyricCache,
    generation: Arc<AtomicU64>,
    notify_hwnd: Arc<Mutex<isize>>,
) {
    // 把本线程内存优先级降到 BELOW_NORMAL：歌词抓取属于后台工作，
    // 不应与前台 UI 抢内存页，可有效减少切歌时对前台动画的干扰。
    unsafe {
        let priority = MEMORY_PRIORITY_INFORMATION {
            MemoryPriority: MEMORY_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadInformation(
            GetCurrentThread(),
            ThreadMemoryPriority,
            (&priority as *const MEMORY_PRIORITY_INFORMATION).cast(),
            std::mem::size_of_val(&priority) as u32,
        );
    }

    loop {
        let first = match rx.recv() {
            Ok(msg) => msg,
            Err(_) => break,
        };

        let mut pending_job = match first {
            WorkerMsg::Stop => break,
            WorkerMsg::Clear => continue,
            WorkerMsg::Fetch(job) => job,
        };

        // 防抖：在这里等 60ms，把「连点下一首」产生的若干 Fetch 收敛成一个任务；
        // 期间若来了更新的 Fetch，就地把当前任务作废并替换成最新的那个。
        // 注意这里用 `recv_timeout` 而不是 `recv`，超时即代表防抖窗口结束。
        // Brief debounce to coalesce rapid skip-next clicks
        let coalesce_until = Instant::now() + SKIP_DEBOUNCE;
        loop {
            let wait = coalesce_until.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            match rx.recv_timeout(wait) {
                Ok(WorkerMsg::Stop) => return,
                Ok(WorkerMsg::Clear) => {
                    pending_job.cancel.store(true, Ordering::Relaxed);
                    continue;
                }
                Ok(WorkerMsg::Fetch(newer)) => {
                    pending_job.cancel.store(true, Ordering::Relaxed);
                    pending_job = newer;
                }
                Err(RecvTimeoutError::Timeout) => break,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }

        // 防抖结束后再复核一次：若任务已被取消，或代际已被更新的请求推进，
        // 说明这次抓取的结果注定过期，直接丢弃，连网络请求都不必发。
        if pending_job.cancel.load(Ordering::Relaxed)
            || generation.load(Ordering::SeqCst) != pending_job.generation
        {
            continue;
        }

        let cache_key = CacheKey::from_request(
            pending_job.mode,
            pending_job.manual_source,
            &pending_job.query,
        );

        // worker 侧也查一次缓存（控制器侧可能因时序错过）：命中则零网络延迟返回。
        // Cache hit (zero network latency!)
        let cached_hit = if let Ok(mut cache) = shared_cache.lock() {
            if let Some(pos) = cache.iter().position(|(k, _)| k == &cache_key) {
                cache.remove(pos).map(|(_, cached)| {
                    let retagged = Arc::new(LyricTrack {
                        track_revision: pending_job.track_revision,
                        track_key: pending_job.track_key.clone(),
                        source: cached.source,
                        score: cached.score,
                        lines: cached.lines.clone(),
                        duration_secs: cached.duration_secs,
                    });
                    cache.push_front((cache_key.clone(), cached));
                    retagged
                })
            } else {
                None
            }
        } else {
            None
        };
        if let Some(retagged) = cached_hit {
            let committed = if let Ok(mut cur) = current.lock() {
                if generation.load(Ordering::SeqCst) == pending_job.generation {
                    *cur = Some(retagged);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            if committed {
                post_lyrics_updated(&notify_hwnd);
            }
            continue;
        }

        // 真正发起抓取：自动模式并发查三个源，手动模式只查用户指定的那个。
        // 两者都受同一个 `cancel` 约束，`HARD_TIMEOUT` 由这里统一给出绝对截止时刻。
        let t0 = Instant::now();
        let fetched = match pending_job.mode {
            LyricSourceMode::Auto => fetch_auto_concurrent(&pending_job.query, &pending_job.cancel),
            LyricSourceMode::Manual => fetch_from_source(
                pending_job.manual_source,
                &pending_job.query,
                &pending_job.cancel,
                t0 + HARD_TIMEOUT,
            ),
        };
        let elapsed_ms = t0.elapsed().as_millis();

        // 抓取返回后再次校验代际：耗时可能长达数秒，期间用户很可能已切歌。
        if pending_job.cancel.load(Ordering::Relaxed)
            || generation.load(Ordering::SeqCst) != pending_job.generation
        {
            continue;
        }

        let result_arc = fetched.map(|m| {
            logger::info(
                "LYRICS",
                &format!(
                    "Matched '{}' - '{}' => '{}' - '{}' via {} (score={}, lines={}, {}ms)",
                    pending_job.query.clean_title,
                    pending_job.query.clean_artist,
                    m.matched_title,
                    m.matched_artist,
                    m.source.label_zh(),
                    m.score,
                    m.lines.len(),
                    elapsed_ms
                ),
            );
            Arc::new(LyricTrack {
                track_revision: pending_job.track_revision,
                track_key: pending_job.track_key.clone(),
                source: m.source,
                score: m.score,
                lines: m.lines,
                duration_secs: m.duration_secs,
            })
        });

        if result_arc.is_none() {
            logger::info(
                "LYRICS",
                &format!(
                    "No synced lyrics for '{}' - '{}' (mode={:?}, {}ms)",
                    pending_job.query.clean_title,
                    pending_job.query.clean_artist,
                    pending_job.mode,
                    elapsed_ms
                ),
            );
        }

        // 只缓存成功匹配。纯超时/未命中不写缓存，否则一次网络抖动会把「没歌词」
        // 记住 16 首歌之久，后续即使网络恢复也永远命中空结果。
        // Cache successful matches (skip caching pure timeouts/misses so transient failures can recover)
        if let Some(ref arc) = result_arc {
            if let Ok(mut cache) = shared_cache.lock() {
                cache.retain(|(k, _)| k != &cache_key);
                if cache.len() >= CACHE_CAPACITY {
                    cache.pop_back();
                }
                cache.push_front((cache_key, Arc::clone(arc)));
            }
        }

        // 代际校验必须放在 `current` 锁内部：若在锁外先查后代际相等再进锁，
        // 中间这段空隙足以让更新的请求完成写入，造成旧歌词覆盖新歌词。
        // Check generation INSIDE `current.lock()` so a stale worker can NEVER overwrite a newer track!
        let committed = if let Ok(mut cur) = current.lock() {
            if generation.load(Ordering::SeqCst) == pending_job.generation {
                *cur = result_arc;
                true
            } else {
                false
            }
        } else {
            false
        };
        if committed {
            post_lyrics_updated(&notify_hwnd);
        }
    }
}

/// 自动模式：并发请求 QQ 音乐、网易云与 LRCLIB，汇总所有返回的匹配再择优。
///
/// 参数：`query` 清洗后的曲目查询，`parent_cancel` 上游（worker）的取消旗标。
/// 返回：得分最高的匹配；全部失败或超时则返回 `None`。
///
/// 时间预算：
/// - 只要有任意一个源返回，决策窗口缩短为 900ms（快速收敛，别让用户等第三个源）；
/// - 一个都没返回时放宽到 2800ms 硬超时，尽最大努力给一次机会；
/// - 结论产生后立即置位 `batch_cancel`，让慢源的 WinHTTP 句柄尽快释放、线程尽快退出。
///
/// Concurrently queries QQ Music, NetEase, and LRCLIB, scores all returning matches,
/// prioritizes QQ Music on ties/near-ties, decides within <=900ms if >=1 source returned,
/// and enforces a strict <=2.8s hard timeout.
pub fn fetch_auto_concurrent(query: &TrackQuery, parent_cancel: &Arc<AtomicBool>) -> Option<SourceMatch> {
    let start = Instant::now();
    let fast_deadline = start + AUTO_FAST_WINDOW;
    let hard_deadline = start + HARD_TIMEOUT;

    let batch_cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Option<SourceMatch>>();

    // 每个源一个线程，各自把结果（成功匹配或 None）投回同一个通道；
    // 协调者只负责收集与计时，不做任何网络 IO，因此这里的循环足够轻。
    for source in [LyricSource::QqMusic, LyricSource::Netease, LyricSource::LrcLib] {
        let q = query.clone();
        let tx_c = tx.clone();
        let p_cancel = Arc::clone(parent_cancel);
        let b_cancel = Arc::clone(&batch_cancel);
        let _ = thread::Builder::new()
            .name("wacisland-lrc-src".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                // Mirror parent cancellation into batch cancellation when checking
                let combined_cancel = CombinedCancel {
                    parent: &p_cancel,
                    batch: &b_cancel,
                };
                let res = if combined_cancel.is_cancelled() {
                    None
                } else {
                    // Use a local AtomicBool bridged via short polling in http_request:
                    // we pass b_cancel directly and the coordinator propagates p_cancel into b_cancel.
                    fetch_from_source(source, &q, &b_cancel, hard_deadline)
                };
                let _ = tx_c.send(res);
            });
    }
    drop(tx);

    // 收集阶段：最多等 3 个源全部回话，但真正的截止时刻由「是否已有结果」动态决定。
    let mut completed = 0usize;
    let mut results: Vec<SourceMatch> = Vec::with_capacity(3);

    while completed < 3 {
        // 用户切歌的取消要能穿透到这里：一旦上游取消，立刻连带中止所有子请求。
        if parent_cancel.load(Ordering::Relaxed) {
            batch_cancel.store(true, Ordering::Relaxed);
            return None;
        }
        let now = Instant::now();
        // 已有结果 → 只等 900ms 快速窗口；尚无结果 → 用 2800ms 硬超时再搏一次。
        let active_deadline = if results.is_empty() {
            hard_deadline
        } else {
            fast_deadline
        };
        if now >= active_deadline {
            break;
        }
        // 每次最多阻塞 40ms：把等待切成小片，以便及时响应取消旗标变化。
        let wait = active_deadline.saturating_duration_since(now).min(Duration::from_millis(40));
        match rx.recv_timeout(wait) {
            Ok(Some(m)) => {
                completed += 1;
                results.push(m);
            }
            Ok(None) => {
                completed += 1;
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }

    // 决出结果后立刻中止还在跑的慢源：否则它们的赢式请求会一直占着句柄，
    // 线程也要拖到自身超时才退出，白白浪费系统资源。
    // Immediately abort any slower remaining sources so WinHTTP closes handles & threads exit fast
    batch_cancel.store(true, Ordering::Relaxed);

    pick_best_auto_match(results)
}

/// 把「父级取消」与「批次取消」两个旗标合成一个可读视图。
///
/// 为什么要合成：`fetch_from_source` 只接受单个 `&AtomicBool`，而这里既要响应
/// 用户切歌（parent），又要响应「已有结果就放弃」（batch），故用这个轻量适配器统一判断。
struct CombinedCancel<'a> {
    parent: &'a AtomicBool,
    batch: &'a AtomicBool,
}

impl CombinedCancel<'_> {
    /// 任一来源被置位即视为已取消。
    fn is_cancelled(&self) -> bool {
        self.parent.load(Ordering::Relaxed) || self.batch.load(Ordering::Relaxed)
    }
}

/// 从多个源的结果中选出最优匹配。
///
/// 排序规则：先比「匹配得分 + 来源优先级加成」，再在打平时按来源固定次序
/// （QQ 音乐优先）决出，保证结果对用户可预期、同一首歌不会来回横跳。
pub fn pick_best_auto_match(results: Vec<SourceMatch>) -> Option<SourceMatch> {
    results.into_iter().max_by(|a, b| {
        let sa = a.score + auto_source_priority_bonus(a.source);
        let sb = b.score + auto_source_priority_bonus(b.source);
        sa.cmp(&sb)
            .then_with(|| source_tiebreak_rank(a.source).cmp(&source_tiebreak_rank(b.source)))
    })
}

// ---------------------------------------------------------------------------
// 多会话统一时间轴引擎：真实 SMTC 时间轴 + 虚拟计时保活
// 目标：多个播放器来回切换时，每个会话的进度各自保持连续，切回即可续播歌词。
// ---------------------------------------------------------------------------
// Multi-Session Unified Timeline Engine: Real SMTC Timeline + Virtual Keep-Alive
// ---------------------------------------------------------------------------

/// 单个 SMTC 会话的时间轴状态（每个播放器进程一份，最多保留 8 份）。
///
/// 两种计时模式：
/// - **真实模式**：播放器通过 SMTC 提供毫秒级 position，这里只做单调平滑（防抖动）；
/// - **虚拟模式**：播放器不提供 position（网易云、酷狗等），只能靠「是调用方 tick
///   的本地秒表」累计，暂停即冻结。
#[derive(Debug, Clone)]
struct SessionTimelineState {
    app_id: String,
    track_key: String,
    using_real_timeline: bool,
    /// 真实 SMTC 时间轴上的单调平滑位置（只允许小幅回退抑制抖动）。
    /// Monotonic smoothed position for real SMTC timelines (prevents backwards jitter).
    mono_pos_secs: f64,
    mono_valid: bool,
    /// 无 SMTC 时间轴的播放器（网易云、酷狗等）所用的虚拟秒表状态。
    /// Virtual stopwatch state for players without SMTC timeline (NetEase, KuGou, etc.).
    virtual_pos_secs: f64,
    virtual_duration_secs: f64,
    was_playing: bool,
    /// 拖拽进度条后的「沉降窗口」：窗口期内忽略 SMTC 的旧位置，避免画面被拉回拖动前。
    /// Post-seek settle window so stale SMTC polls right after user drag don't snap back.
    seek_settle_until: Option<Instant>,
    last_seen_at: Instant,
}

impl SessionTimelineState {
    /// 为新出现的会话创建初始时间轴状态（位置归零，播放标志取当前快照）。
    ///
    /// `using_real_timeline` 决定后续走真实平滑还是虚拟秒表；之后遇到曲目/能力变化
    /// 也可以原地切换，`mono_valid=false` 会让下一次真实位置直接生效。
    fn new(app_id: String, track_key: String, using_real_timeline: bool, is_playing: bool, now: Instant) -> Self {
        Self {
            app_id,
            track_key,
            using_real_timeline,
            mono_pos_secs: 0.0,
            mono_valid: false,
            virtual_pos_secs: 0.0,
            virtual_duration_secs: 0.0,
            was_playing: is_playing,
            seek_settle_until: None,
            last_seen_at: now,
        }
    }

    /// 把虚拟秒表的位置夹到合法区间，并处理「单曲循环」的回绕。
    ///
    /// 只有 `virtual_duration_secs > 10.0` 才启用上限判断：时长未知或明显异常时，
    /// 宁可不设上限，也不要因错误时长把进度错误地截断。
    fn apply_virtual_bounds(&mut self, is_playing: bool) {
        if self.virtual_duration_secs > 10.0 {
            if self.virtual_pos_secs >= self.virtual_duration_secs + 1.0 && is_playing {
                // 超出时长 1 秒以上且仍在播放，视为单曲循环回绕到开头。
                // Single-track repeat wraparound
                self.virtual_pos_secs = 0.0;
            } else if self.virtual_pos_secs > self.virtual_duration_secs {
                self.virtual_pos_secs = self.virtual_duration_secs;
            }
        }
        if self.virtual_pos_secs < 0.0 {
            self.virtual_pos_secs = 0.0;
        }
    }
}

/// 多会话统一时间轴：为每个播放器会话维护独立进度，只对外输出「当前会话的秒数」。
///
/// 设计动机：SMTC 的 position 只对当前会话可靠，切走的那一刻就停止更新；
/// 若只记一份全局进度，切回旧会话会看到「进度归零 / 时间倒流」。
/// 因此这里按 `app_id` 分槽保存，后台会话继续走自己的虚拟秒表或保留最后真实位置。
pub struct LyricTimeline {
    active_app_id: String,
    last_tick_at: Instant,
    /// 跨多会话切换保活的分会话时间轴（上限 8，超出淘汰最久未见者）。
    /// Per-session timeline states kept alive across multi-session switches (bounded to 8).
    sessions: Vec<SessionTimelineState>,
}

impl Default for LyricTimeline {
    fn default() -> Self {
        Self::new()
    }
}

impl LyricTimeline {
    /// 建立空时间轴；`last_tick_at` 取当前时刻，保证第一次 `advance` 的 dt 为 0。
    pub fn new() -> Self {
        Self {
            active_app_id: String::new(),
            last_tick_at: Instant::now(),
            sessions: Vec::with_capacity(MAX_TRACKED_SESSIONS),
        }
    }

    /// 用户在 Wacisland 内拖动展开态进度条时立即调用。
    ///
    /// 作用：把当前会话的两种计时都直接改到目标位置，并开启 1.2s 的「沉降窗口」，
    /// 让窗口期内到达的旧 SMTC 采样被忽略，否则歌词会被瞬间拉回拖动前的位置。
    /// Called immediately when the user drags the expanded progress bar in Wacisland.
    pub fn notify_user_seek(&mut self, target_secs: f64) {
        let now = Instant::now();
        let clamped = target_secs.max(0.0);
        if let Some(s) = self
            .sessions
            .iter_mut()
            .find(|s| s.app_id.eq_ignore_ascii_case(&self.active_app_id))
        {
            s.mono_pos_secs = clamped;
            s.mono_valid = true;
            s.virtual_pos_secs = clamped;
            s.seek_settle_until = Some(now + Duration::from_millis(1200));
        }
        self.last_tick_at = now;
    }

    /// 推进「当前会话 + 所有后台会话」的时间轴，返回当前会话的播放秒数。
    ///
    /// 参数 `track` 用于补充时长（部分播放器 SMTC 不带 duration，只能靠歌词时长兜底）。
    /// 这里是每帧调用的入口，只取一次 `Instant`，避免同一帧内前后取时不一致。
    /// Advances the active session AND all background sessions in `media.available_sessions`,
    /// returning the active session's current playback position in seconds.
    pub fn advance(&mut self, media: &MediaSnapshot, track: Option<&LyricTrack>) -> f64 {
        self.advance_at(media, track, Instant::now())
    }

    /// `advance` 的实现体：`now` 由调用方传入，便于单元测试注入时间以验证虚拟秒表。
    ///
    /// `dt` 被夹在 `[0, 3600]` 秒：系统休眠/时钟跳变可能带来离谱的间隔，
    /// 直接相加会让进度瞬间冲到曲末，因此必须设上限。
    fn advance_at(&mut self, media: &MediaSnapshot, track: Option<&LyricTrack>, now: Instant) -> f64 {
        let dt = now
            .saturating_duration_since(self.last_tick_at)
            .as_secs_f64()
            .clamp(0.0, 3600.0);
        self.last_tick_at = now;

        // 1) 多会话保活：后台会话若在播放就继续走虚拟秒表，暂停则冻结；
        //    真实时间轴的会话则作废单调钳制，切回时立刻采用最新的 SMTC 位置。
        //    这是「切走再切回歌词不倒退」的关键。
        // 1) Multi-session keep-alive: keep background virtual sessions ticking if playing,
        //    frozen if paused, and invalidate background real-timeline monotonic clamps so
        //    switching back syncs immediately to fresh SMTC position.
        for entry in &media.available_sessions {
            if media.has_session && entry.source_id.eq_ignore_ascii_case(&media.app_id) {
                continue;
            }
            if let Some(s) = self
                .sessions
                .iter_mut()
                .find(|s| s.app_id.eq_ignore_ascii_case(&entry.source_id))
            {
                s.last_seen_at = now;
                if !s.using_real_timeline {
                    if entry.is_playing && s.was_playing {
                        s.virtual_pos_secs += dt;
                    }
                    s.was_playing = entry.is_playing;
                    s.apply_virtual_bounds(entry.is_playing);
                } else {
                    s.mono_valid = false;
                    s.seek_settle_until = None;
                    s.was_playing = entry.is_playing;
                }
            }
        }

        // 2) 淘汰已关闭的会话，保证播放器关掉再打开时不会带上旧进度。
        //    保留条件是：仍是当前会话 / 还在可用列表里 / 消失未超过宽限期。
        // 2) Evict closed sessions (zero stale residue when a player is closed & reopened).
        if !media.has_session && media.available_sessions.is_empty() {
            self.sessions.clear();
            self.active_app_id.clear();
            return 0.0;
        }
        self.sessions.retain(|s| {
            let is_active = media.has_session && s.app_id.eq_ignore_ascii_case(&media.app_id);
            let in_available = media
                .available_sessions
                .iter()
                .any(|e| e.source_id.eq_ignore_ascii_case(&s.app_id));
            is_active
                || in_available
                || now.saturating_duration_since(s.last_seen_at) < SESSION_EVICT_GRACE
        });

        if !media.has_session {
            self.active_app_id.clear();
            return 0.0;
        }

        // 3) 定位当前会话槽位，并检测是否发生了「会话切换」。
        //    槽位不存在说明出现了一个新播放器，此时要新建状态；
        //    若已满额，先淘汰最久未见的一个，保证上限 8 不被突破。
        // 3) Active session lookup / switch detection
        let switched_session = !self.active_app_id.eq_ignore_ascii_case(&media.app_id);
        if switched_session {
            self.active_app_id.clone_from(&media.app_id);
        }
        let mut just_changed_track = false;
        let idx = if let Some(i) = self
            .sessions
            .iter()
            .position(|s| s.app_id.eq_ignore_ascii_case(&media.app_id))
        {
            i
        } else {
            just_changed_track = true;
            if self.sessions.len() >= MAX_TRACKED_SESSIONS {
                if let Some((oldest_idx, _)) = self
                    .sessions
                    .iter()
                    .enumerate()
                    .min_by_key(|(_, s)| s.last_seen_at)
                {
                    self.sessions.remove(oldest_idx);
                }
            }
            self.sessions.push(SessionTimelineState::new(
                media.app_id.clone(),
                make_track_key(&media.app_id, &media.title, &media.artist),
                media.has_timeline(),
                media.is_playing,
                now,
            ));
            self.sessions.len() - 1
        };

        let s = &mut self.sessions[idx];
        s.last_seen_at = now;

        // 身份键不匹配 = 换歌了：把该会话的时间轴整体重置为 0，
        // 这样新歌第一帧的歌词不会被上一首的残留进度带偏。
        if !track_key_matches(&s.track_key, media) {
            just_changed_track = true;
            s.track_key = make_track_key(&media.app_id, &media.title, &media.artist);
            s.using_real_timeline = media.has_timeline();
            s.mono_valid = false;
            s.seek_settle_until = None;
            s.virtual_pos_secs = 0.0;
            s.virtual_duration_secs = 0.0;
            s.was_playing = media.is_playing;
        } else if switched_session && media.has_timeline() {
            // 切回一个有真实时间轴的会话：作废旧的单调钳制，直接采纳新采样，
            // 否则会被上一轮记录的较高位置「顶住」而不动。
            // Re-entering a real-timeline session: accept fresh SMTC position immediately
            s.mono_valid = false;
            s.seek_settle_until = None;
        }

        // 歌词自带的总时长用来补 SMTC 缺失的 duration，虚拟秒表需要它判断曲尾与循环。
        if let Some(dur) = track.and_then(|t| t.duration_secs) {
            if dur > 10.0 {
                s.virtual_duration_secs = dur;
            }
        }

        // 情形一：SMTC 提供真实时间轴（毫秒级且支持 seek）。
        // Case 1: SMTC provides a real timeline (millisecond-accurate + seek-aware)
        if media.has_timeline() {
            s.using_real_timeline = true;
            // 沉降窗口内忽略 SMTC 采样，只按本地时钟缓慢推进（每帧最多 1s，防跳跃）。
            if let Some(until) = s.seek_settle_until {
                if now < until {
                    if media.is_playing {
                        s.mono_pos_secs =
                            (s.mono_pos_secs + dt.min(1.0)).clamp(0.0, media.duration_secs);
                    }
                    s.was_playing = media.is_playing;
                    return s.mono_pos_secs;
                }
                s.seek_settle_until = None;
            }

            // 单调平滑：只接受「前进」或「大幅后退」（真正的 seek，>1s），
            // 小幅后退视为 SMTC 抖动而丢弃，避免歌词反复横跳。
            let raw = media.live_position_secs();
            if !s.mono_valid || raw >= s.mono_pos_secs || (s.mono_pos_secs - raw) > 1.0 {
                s.mono_pos_secs = raw;
                s.mono_valid = true;
            }
            s.was_playing = media.is_playing;
            return s.mono_pos_secs;
        }

        // 情形二：SMTC 不提供时间轴（网易云、酷狗等），只能靠本地虚拟秒表。
        // 三个条件同时满足才累加：非刚切歌、当前在播放、上一 tick 也在播放——
        // 后者保证「暂停→播放」的那一帧不会把暂停期间的时间也算进去。
        // Case 2: SMTC does NOT provide a timeline (NetEase Cloud Music, KuGou, etc.)
        s.using_real_timeline = false;
        if !just_changed_track && media.is_playing && s.was_playing {
            s.virtual_pos_secs += dt;
        }
        s.was_playing = media.is_playing;
        s.apply_virtual_bounds(media.is_playing);
        s.virtual_pos_secs
    }
}

/// 单元测试：覆盖择优规则、二分查行、KTV 倒计时与多会话时间轴保活等核心行为。
///
/// 其中 `live_*` 用例会真实访问网络，默认标记 `#[ignore]`，需显式 `--ignored` 才执行。
#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个用于测试的假匹配结果（两行歌词、时长 200s）。
    fn sample_track(source: LyricSource, score: i32) -> SourceMatch {
        SourceMatch {
            source,
            score,
            lines: vec![
                LyricLine { time_secs: 1.0, text: "line 1".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 5.0, text: "line 2".into(), explicit_interlude_after: false },
            ],
            duration_secs: Some(200.0),
            matched_title: "Song".into(),
            matched_artist: "Artist".into(),
        }
    }

    #[test]
    fn auto_mode_prefers_qq_on_tie_and_higher_score_otherwise() {
        // Tie -> QQ wins
        let picked = pick_best_auto_match(vec![
            sample_track(LyricSource::LrcLib, 85),
            sample_track(LyricSource::Netease, 85),
            sample_track(LyricSource::QqMusic, 85),
        ])
        .unwrap();
        assert_eq!(picked.source, LyricSource::QqMusic);

        // Clearly better NetEase match (+10 over QQ) -> NetEase wins
        let picked2 = pick_best_auto_match(vec![
            sample_track(LyricSource::QqMusic, 70),
            sample_track(LyricSource::Netease, 82),
            sample_track(LyricSource::LrcLib, 75),
        ])
        .unwrap();
        assert_eq!(picked2.source, LyricSource::Netease);
    }

    #[test]
    fn monotonic_timeline_suppresses_small_jitter_and_allows_seek_back() {
        let mut tl = LyricTimeline::new();
        let mut snap = MediaSnapshot {
            has_session: true,
            is_playing: false,
            title: "Test".into(),
            artist: "Singer".into(),
            position_secs: 30.0,
            duration_secs: 200.0,
            track_revision: 1,
            captured_at: Instant::now(),
            ..MediaSnapshot::default()
        };
        assert!((tl.advance(&snap, None) - 30.0).abs() < 0.01);

        // Small 0.3s backwards jitter is suppressed
        snap.position_secs = 29.7;
        assert!((tl.advance(&snap, None) - 30.0).abs() < 0.01);

        // Genuine 5s seek-back is accepted immediately
        snap.position_secs = 25.0;
        assert!((tl.advance(&snap, None) - 25.0).abs() < 0.01);
    }

    #[test]
    fn virtual_timeline_advances_when_playing_and_freezes_when_paused() {
        let mut tl = LyricTimeline::new();
        let mut snap = MediaSnapshot {
            has_session: true,
            is_playing: true,
            title: "Netease Song".into(),
            artist: "Singer".into(),
            position_secs: 0.0,
            duration_secs: 0.0, // No SMTC timeline
            track_revision: 1,
            captured_at: Instant::now(),
            ..MediaSnapshot::default()
        };
        let p0 = tl.advance(&snap, None);
        assert_eq!(p0, 0.0);

        tl.last_tick_at -= Duration::from_millis(500);
        let p1 = tl.advance(&snap, None);
        assert!(p1 >= 0.49 && p1 <= 0.6);

        // Pause freezes position
        snap.is_playing = false;
        tl.last_tick_at -= Duration::from_millis(500);
        let p2 = tl.advance(&snap, None);
        assert!((p2 - p1).abs() < 0.001);
    }

    #[test]
    fn binary_search_respects_delay_offset() {
        let track = LyricTrack {
            track_revision: 1,
            track_key: make_track_key("qqmusic.exe", "Song", "Artist"),
            source: LyricSource::QqMusic,
            score: 90,
            lines: vec![
                LyricLine { time_secs: 10.0, text: "A".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 20.0, text: "B".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 30.0, text: "C".into(), explicit_interlude_after: false },
            ],
            duration_secs: Some(200.0),
        };
        assert_eq!(track.line_index_at(9.5), None);
        assert_eq!(track.line_index_at(10.0), Some(0));
        assert_eq!(track.line_index_at(19.9 + 0.2), Some(1));
        assert_eq!(track.line_index_at(35.0), Some(2));
    }

    #[test]
    fn holds_current_line_and_triggers_ktv_countdown_on_intro_and_interlude() {
        let track = LyricTrack {
            track_revision: 1,
            track_key: make_track_key("qqmusic.exe", "晴天", "周杰伦"),
            source: LyricSource::QqMusic,
            score: 100,
            lines: vec![
                LyricLine { time_secs: 0.0, text: "晴天 - 周杰伦".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 28.0, text: "故事的小黄花".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 33.0, text: "从出生那年就飘着".into(), explicit_interlude_after: false },
                LyricLine { time_secs: 50.0, text: "刮风这天我试过握着你手".into(), explicit_interlude_after: false },
            ],
            duration_secs: Some(269.0),
        };
        // Early intro shows credit line; final 3.2s triggers KTV countdown
        assert_eq!(track.display_cue_at(10.0), LyricDisplayCue::Line("晴天 - 周杰伦"));
        assert!(matches!(track.display_cue_at(25.5), LyricDisplayCue::Countdown { remaining_secs } if (remaining_secs - 2.5).abs() < 0.01));
        // Normal singing gap (5s < 10.5s): holds current line all the way until next line arrives
        assert_eq!(track.display_cue_at(28.0), LyricDisplayCue::Line("故事的小黄花"));
        assert_eq!(track.display_cue_at(32.9), LyricDisplayCue::Line("故事的小黄花"));
        // Interlude gap (17s >= 10.5s): holds last sung line until 3.2s before chorus, then countdown
        assert_eq!(track.display_cue_at(45.0), LyricDisplayCue::Line("从出生那年就飘着"));
        assert!(matches!(track.display_cue_at(48.0), LyricDisplayCue::Countdown { remaining_secs } if (remaining_secs - 2.0).abs() < 0.01));
        assert_eq!(track.display_cue_at(50.0), LyricDisplayCue::Line("刮风这天我试过握着你手"));
        // End-of-song outro residue guard: clears final lyric once track reaches end
        assert_eq!(track.display_cue_at(268.8), LyricDisplayCue::None);
    }

    #[test]
    fn multi_session_keeps_background_virtual_timeline_alive_and_evicts_closed() {
        use crate::smtc::SmtcSessionEntry;

        let t0 = Instant::now();
        let mut tl = LyricTimeline::new();
        tl.last_tick_at = t0;

        let netease_entry = |playing: bool| SmtcSessionEntry {
            source_id: "cloudmusic.exe".into(),
            display_name: "网易云音乐".into(),
            is_playing: playing,
        };
        let edge_entry = |playing: bool| SmtcSessionEntry {
            source_id: "msedge.exe".into(),
            display_name: "Edge".into(),
            is_playing: playing,
        };

        // 1) NetEase (no SMTC timeline) starts playing Song A
        let netease_snap = |playing: bool, rev: u64, title: &str, sessions: Vec<SmtcSessionEntry>| MediaSnapshot {
            has_session: true,
            is_playing: playing,
            app_id: "cloudmusic.exe".into(),
            title: title.into(),
            artist: "Singer".into(),
            duration_secs: 0.0,
            track_revision: rev,
            available_sessions: sessions,
            captured_at: t0,
            ..MediaSnapshot::default()
        };

        let s1 = netease_snap(true, 1, "Song A", vec![netease_entry(true), edge_entry(false)]);
        assert_eq!(tl.advance_at(&s1, None, t0), 0.0);

        // Advance 10s on NetEase -> 10.0s
        let t1 = t0 + Duration::from_secs(10);
        assert!((tl.advance_at(&s1, None, t1) - 10.0).abs() < 0.01);

        // 2) Switch to Edge for 15s while NetEase KEEPS PLAYING in background
        let edge_snap = |netease_playing: bool| MediaSnapshot {
            has_session: true,
            is_playing: true,
            app_id: "msedge.exe".into(),
            title: "Video".into(),
            artist: "".into(),
            position_secs: 5.0,
            duration_secs: 300.0,
            track_revision: 2,
            available_sessions: vec![edge_entry(true), netease_entry(netease_playing)],
            captured_at: t1,
            ..MediaSnapshot::default()
        };
        let t2 = t1 + Duration::from_secs(15);
        let _ = tl.advance_at(&edge_snap(true), None, t2);

        // 3) NetEase pauses in background for 60s (far beyond old 30s timeout!)
        let t3 = t2 + Duration::from_secs(60);
        let _ = tl.advance_at(&edge_snap(false), None, t3);

        // 4) Switch BACK to NetEase (same Song A): position MUST be preserved at ~25.0s (10 + 15), NOT 0!
        let s_back = netease_snap(false, 3, "Song A", vec![netease_entry(false), edge_entry(true)]);
        let pos_back = tl.advance_at(&s_back, None, t3);
        assert!((pos_back - 25.0).abs() < 0.05, "expected ~25.0s, got {pos_back}");

        // 5) Track changes on NetEase to Song B -> immediately resets to 0.0 (zero residue!)
        let s_next = netease_snap(true, 4, "Song B", vec![netease_entry(true)]);
        assert_eq!(tl.advance_at(&s_next, None, t3 + Duration::from_millis(50)), 0.0);

        // 6) All sessions close -> internal session table evicted completely
        let empty = MediaSnapshot::default();
        assert_eq!(tl.advance_at(&empty, None, t3 + Duration::from_secs(5)), 0.0);
        assert!(tl.sessions.is_empty());
    }

    #[test]
    #[ignore = "live network check against QQ Music, NetEase, and LRCLIB"]
    fn live_three_sources_and_auto_latency_under_1s() {
        let cancel = Arc::new(AtomicBool::new(false));

        // Track 1: present across all 3 platforms (QQ Music, NetEase, LRCLIB)
        let q_all = build_track_query("十年", "陈奕迅", "黑白灰", 205.0);
        for src in [LyricSource::QqMusic, LyricSource::Netease, LyricSource::LrcLib] {
            let t0 = Instant::now();
            let res = fetch_from_source(src, &q_all, &cancel, t0 + HARD_TIMEOUT);
            let ms = t0.elapsed().as_millis();
            let matched = res.unwrap_or_else(|| panic!("{src:?} returned no synced lyrics ({ms}ms)"));
            eprintln!(
                "[LIVE] {:8} -> score={} lines={} dur={:?} elapsed={}ms matched='{} - {}' first='{}'",
                matched.source.label_zh(),
                matched.score,
                matched.lines.len(),
                matched.duration_secs,
                ms,
                matched.matched_title,
                matched.matched_artist,
                matched.lines[0].text
            );
            assert!(matched.lines.len() >= 10, "{src:?} too few lines");
            assert!(ms < 3000, "{src:?} exceeded 3s timeout: {ms}ms");
        }

        // Auto concurrent mode on Track 1 (all 3 sources in parallel, fast decision <= 1000ms)
        let t0 = Instant::now();
        let auto = fetch_auto_concurrent(&q_all, &cancel).expect("auto concurrent match");
        let auto_ms = t0.elapsed().as_millis();
        eprintln!(
            "[LIVE] AUTO(十年) -> winner={} score={} lines={} elapsed={}ms",
            auto.source.label_zh(),
            auto.score,
            auto.lines.len(),
            auto_ms
        );
        assert_eq!(auto.source, LyricSource::QqMusic, "QQ should win by default on equal studio match");
        assert!(auto_ms <= 1050, "Auto concurrent fetch took too long: {auto_ms}ms");

        // Track 2: Jay Chou (NetEase has only covers -> must reject covers; QQ wins fast < 1s)
        let q_jay = build_track_query("晴天", "周杰伦", "叶惠美", 269.0);
        let t1 = Instant::now();
        let auto_jay = fetch_auto_concurrent(&q_jay, &cancel).expect("auto jay match");
        let jay_ms = t1.elapsed().as_millis();
        eprintln!(
            "[LIVE] AUTO(晴天) -> winner={} score={} lines={} elapsed={}ms",
            auto_jay.source.label_zh(),
            auto_jay.score,
            auto_jay.lines.len(),
            jay_ms
        );
        assert_eq!(auto_jay.source, LyricSource::QqMusic);
        assert!(jay_ms <= 1050, "Auto concurrent Jay Chou fetch took too long: {jay_ms}ms");
    }
}
