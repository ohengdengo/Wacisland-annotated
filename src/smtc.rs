//! 系统媒体传输控制（SMTC / WinRT GlobalSystemMediaTransportControls）模块。
//!
//! 职责：通过 WinRT 读取 Windows 全局媒体会话（正在播放的歌曲名、歌手、专辑、
//! 时间轴、封面缩略图），把用户操作（播放/暂停、上一首/下一首、seek）回传给
//! 对应播放器进程，并维护可供“岛屿”翻页切换的会话列表。
//!
//! 架构位置：数据源层。`SmtcController` 由 UI 层长期持有；内部起后台线程
//! `wacisland-smtc` 轮询会话状态，快照通过 `Arc<Mutex<Arc<MediaSnapshot>>>` 共享，
//! 发生变化时用 `PostMessageW` 投递 `WM_APP_SMTC_UPDATED` 通知窗口重绘，
//! 避免跨线程直接操作 UI。
//!
//! 关键设计与坑：
//! - WinRT 对象不是 `Send`，必须在创建它的线程上使用，因此整个会话都留在 worker 内。
//! - 轮询间隔随播放状态自适应（播放 650ms / 暂停 1200ms / 无会话 3000ms），
//!   并调低线程内存优先级、启用 EcoQoS 以降低常驻功耗。
//! - 封面缩略图是异步流，部分播放器会先改标题再换图，所以新曲目先发布占位图，
//!   再异步取图，并用内容指纹 + 时间窗过滤“上一首迟到的缩略图”。
//! - 所有 COM/WinRT 调用统一用 `.ok()` 容错：播放器退出或接口失效不应导致崩溃。

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender},
    Arc, Mutex,
};
use std::thread;
use std::time::{Duration, Instant};

use windows::Media::Control::{
    GlobalSystemMediaTransportControlsSession, GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus,
};
use windows::Storage::Streams::{Buffer, InputStreamOptions};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadInformation, ThreadMemoryPriority, ThreadPowerThrottling,
    MEMORY_PRIORITY_BELOW_NORMAL, MEMORY_PRIORITY_INFORMATION,
    THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
    THREAD_POWER_THROTTLING_STATE,
};

use crate::logger;
use crate::gfx::album_art::AlbumArt;

/// 自定义窗口消息：SMTC 快照更新后投递给窗口，触发一次 UI 刷新。
pub const WM_APP_SMTC_UPDATED: u32 = 0x8000 + 101;

/// 会话列表中的一项：用于 UI 展示“哪个 App 在放歌”以及是否正在播放。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmtcSessionEntry {
    /// AUMID（App User Model Id），唯一标识一个播放器会话。
    pub source_id: String,
    /// 面向用户的友好名称（如“网易云音乐”）。
    pub display_name: String,
    /// 该会话当前是否处于播放状态。
    pub is_playing: bool,
}

/// 一次轮询得到的媒体状态快照，UI 只读不改。
///
/// 通过 `Arc` 共享给渲染层，每次更新整体替换而不是原地修改，
/// 因此读取方拿到的一定是一致的一份数据。
#[derive(Debug, Clone)]
pub struct MediaSnapshot {
    /// 当前是否存在可用会话。
    pub has_session: bool,
    /// 是否正在播放（用于让进度条继续走）。
    pub is_playing: bool,
    /// 歌曲标题（为空时展示占位文案）。
    pub title: String,
    /// 歌手。
    pub artist: String,
    /// 专辑名。
    pub album: String,
    /// 播放器的友好名称。
    pub source_app: String,
    /// 播放器的 AUMID。
    pub app_id: String,
    /// 上次采样时的播放位置（秒）。
    pub position_secs: f64,
    /// 总时长（秒），为 0 表示无时间轴。
    pub duration_secs: f64,
    /// 播放器是否支持 seek（决定进度条能否拖动）。
    pub can_seek: bool,
    /// 采样时刻，用于 `live_position_secs` 插值推算当前位置。
    pub captured_at: Instant,
    /// Monotonically increasing version when track identity changes (triggers blur transition!)
    /// 曲目切换时自增，UI 据此触发模糊过渡动画。
    pub track_revision: u64,
    /// Monotonically increasing version when the thumbnail is decoded.
    /// 封面解码完成时自增，UI 据此做淡入。
    pub art_revision: u64,
    /// 已解码的封面图（可能来自上一首，见 `CoverState::accepts_thumbnail`）。
    pub art: Option<Arc<AlbumArt>>,
    /// 当前系统上所有可见会话，供翻页选择。
    pub available_sessions: Vec<SmtcSessionEntry>,
}

/// 默认快照：无会话、无封面、全部字段为空，作为初始值与“无会话”占位。
impl Default for MediaSnapshot {
    /// 构造一个各字段均为空的快照，`captured_at` 取当前时刻。
    fn default() -> Self {
        Self {
            has_session: false,
            is_playing: false,
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            source_app: String::new(),
            app_id: String::new(),
            position_secs: 0.0,
            duration_secs: 0.0,
            can_seek: false,
            captured_at: Instant::now(),
            track_revision: 0,
            art_revision: 0,
            art: None,
            available_sessions: Vec::new(),
        }
    }
}

/// 快照的派生查询：展示用文本、时间轴判定与插值位置。
impl MediaSnapshot {
    /// 返回用于展示的副标题：优先歌手，为空时退回专辑。
    pub fn artist_or_album(&self) -> &str {
        let artist = self.artist.trim();
        if artist.is_empty() { self.album.trim() } else { artist }
    }

    /// 是否存在可用时间轴（有会话且总时长大于 0）。
    pub fn has_timeline(&self) -> bool {
        self.has_session && self.duration_secs > 0.0
    }

    /// 平滑插值出的当前播放位置（秒）。
    ///
    /// SMTC 只在播放器主动上报时才更新位置，两次轮询之间有间隔，
    /// 因此播放中用 `captured_at.elapsed()` 外推，并夹在 0..=duration 内。
    /// Smoothly interpolated playback position in seconds.
    pub fn live_position_secs(&self) -> f64 {
        if !self.has_timeline() {
            return 0.0;
        }
        let mut pos = self.position_secs;
        if self.is_playing {
            pos += self.captured_at.elapsed().as_secs_f64();
        }
        pos.clamp(0.0, self.duration_secs)
    }

    /// 播放进度比例 0.0..=1.0；无时间轴时返回 0。
    pub fn progress_ratio(&self) -> f32 {
        if !self.has_timeline() {
            return 0.0;
        }
        (self.live_position_secs() / self.duration_secs).clamp(0.0, 1.0) as f32
    }
}

/// 由 UI 发往 worker 的媒体控制指令。
#[derive(Debug, Clone, Copy)]
pub enum MediaCommand {
    /// 切换播放/暂停。
    TogglePlayPause,
    /// 下一首。
    Next,
    /// 上一首。
    Previous,
    /// 跳转到指定秒数。
    SeekSeconds(f64),
    /// 只要求重新采集一次快照（不操作播放器）。
    Refresh,
}

/// SMTC 控制器：UI 侧的句柄，持有共享状态、指令发送端与后台线程退出标志。
///
/// 所有方法都是 `&self`，可被 UI 层并发调用；实际 COM 操作全部由 worker 线程完成，
/// 这里只做投递与无锁读，因此不会阻塞渲染。
pub struct SmtcController {
    /// 当前快照（外层锁只保护指针替换，读取很快）。
    state: Arc<Mutex<Arc<MediaSnapshot>>>,
    /// 选择策略：(是否自动选择, 手动指定的 source_id, 翻页临时覆盖 source_id)。
    selection: Arc<Mutex<(bool, String, String)>>,
    /// 指令通道发送端。
    cmd_tx: Sender<MediaCommand>,
    /// 请求 worker 退出的标志。
    stop: Arc<AtomicBool>,
    /// 需要接收 `WM_APP_SMTC_UPDATED` 的窗口句柄（存 isize 便于跨线程）。
    notify_hwnd: Arc<Mutex<isize>>,
}

/// 控制器的构造、选择策略与指令投递。
impl SmtcController {
    /// 启动后台轮询线程。
    ///
    /// - `auto_select`：true 时按“智能优先级”自动挑选会话，false 时听 `manual_source_id`；
    /// - `manual_source_id`：手动锁定的播放器 AUMID，空串表示未指定。
    ///
    /// 线程创建失败不会 panic（返回的控制器仍可读默认快照），只是不会有数据更新。
    pub fn start(auto_select: bool, manual_source_id: String) -> Self {
        let state = Arc::new(Mutex::new(Arc::new(MediaSnapshot::default())));
        let selection = Arc::new(Mutex::new((auto_select, manual_source_id, String::new())));
        let (cmd_tx, cmd_rx) = mpsc::channel::<MediaCommand>();
        let stop = Arc::new(AtomicBool::new(false));
        let notify_hwnd = Arc::new(Mutex::new(0isize));

        let s_clone = Arc::clone(&state);
        let sel_clone = Arc::clone(&selection);
        let stop_clone = Arc::clone(&stop);
        let hwnd_clone = Arc::clone(&notify_hwnd);

        // 后台线程独占所有 WinRT 对象；显式限制栈大小以压低常驻内存
        let _ = thread::Builder::new()
            .name("wacisland-smtc".into())
            .stack_size(512 * 1024) // Slim 512KB stack for ultra-low memory
            .spawn(move || {
                smtc_worker_loop(s_clone, sel_clone, cmd_rx, stop_clone, hwnd_clone);
            });

        Self {
            state,
            selection,
            cmd_tx,
            stop,
            notify_hwnd,
        }
    }

    /// 更新选择策略（自动/手动 + 目标 App）。
    ///
    /// 只要策略或目标发生变化（或存在未消费的翻页覆盖），就清空覆盖并发一次 `Refresh`。
    pub fn set_selection(&self, auto: bool, manual_source_id: String) {
        let changed = if let Ok(mut guard) = self.selection.lock() {
            if guard.0 != auto || guard.1 != manual_source_id || !guard.2.is_empty() {
                *guard = (auto, manual_source_id, String::new());
                true
            } else {
                false
            }
        } else {
            false
        };
        if changed {
            let _ = self.cmd_tx.send(MediaCommand::Refresh);
        }
    }

    /// 在多个会话之间无限循环翻页；`dir > 0` 下一个，`dir < 0` 上一个。
    ///
    /// 少于 2 个会话时返回 false（无可翻页对象）。翻页结果写入 selection 的
    /// 覆盖字段（第 3 项），由 worker 优先采用并在消费后清空。
    /// Infinitely cycles to the previous (`dir < 0`) or next (`dir > 0`) live SMTC session.
    pub fn cycle_session(&self, dir: i32) -> bool {
        let snap = self.snapshot();
        let len = snap.available_sessions.len();
        if len <= 1 {
            return false;
        }
        let cur_idx = snap
            .available_sessions
            .iter()
            .position(|e| e.source_id.eq_ignore_ascii_case(&snap.app_id))
            .unwrap_or(0);
        // 向前翻等价于向后走 len-1 步，配合取模即可实现环形循环
        let step = if dir >= 0 { 1 } else { len - 1 };
        let next_idx = (cur_idx + step) % len;
        let next_id = snap.available_sessions[next_idx].source_id.clone();
        let next_name = snap.available_sessions[next_idx].display_name.clone();
        if let Ok(mut guard) = self.selection.lock() {
            guard.2 = next_id.clone();
        }
        logger::info(
            "SMTC",
            &format!("Island paged session ({}) -> {} ({})", if dir >= 0 { "next" } else { "prev" }, next_name, next_id),
        );
        let _ = self.cmd_tx.send(MediaCommand::Refresh);
        true
    }

    /// 设置接收更新通知的窗口句柄；0 表示暂不投递。
    pub fn set_notify_hwnd(&self, hwnd: HWND) {
        if let Ok(mut guard) = self.notify_hwnd.lock() {
            *guard = hwnd.0 as isize;
        }
    }

    /// 取当前快照的克隆（`Arc` 引用计数 +1，几乎零成本）。
    ///
    /// 锁被 poison 时返回默认快照，保证 UI 不会因线程 panic 而崩溃。
    pub fn snapshot(&self) -> Arc<MediaSnapshot> {
        self.state
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// 向 worker 投递一条媒体指令；通道已关闭时静默失败（worker 已退出）。
    pub fn send(&self, cmd: MediaCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

/// 析构时置退出标志并发送一次 `Refresh`，把阻塞在通道上的 worker 唤醒退出。
impl Drop for SmtcController {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.cmd_tx.send(MediaCommand::Refresh);
    }
}

/// 向 UI 线程投递 `WM_APP_SMTC_UPDATED`，请求它读取最新快照并重绘。
///
/// 句柄为 0 时说明窗口尚未注册，静默跳过。`PostMessageW` 本身线程安全，
/// 这里只在持锁期间取一次值，避免锁与消息循环相互拖慢。
fn post_notify(notify_hwnd: &Arc<Mutex<isize>>) {
    if let Ok(raw) = notify_hwnd.lock() {
        let ptr = *raw;
        if ptr != 0 {
            unsafe {
                let _ = PostMessageW(HWND(ptr as *mut _), WM_APP_SMTC_UPDATED, WPARAM(0), LPARAM(0));
            }
        }
    }
}

/// 后台轮询主循环：初始化 COM/线程 QoS -> 等待指令或超时 -> 刷新快照。
///
/// 采用“指令 or 超时”的单循环模型：有用户操作时立即执行并强制刷新，
/// 否则按当前播放状态决定的下一次轮询时间到点后刷新，空闲时几乎不占 CPU。
fn smtc_worker_loop(
    state: Arc<Mutex<Arc<MediaSnapshot>>>,
    selection: Arc<Mutex<(bool, String, String)>>,
    cmd_rx: Receiver<MediaCommand>,
    stop: Arc<AtomicBool>,
    notify_hwnd: Arc<Mutex<isize>>,
) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        // 后台数据线程：内存优先级降到 BelowNormal，避免与前台争抢内存带宽
        let priority = MEMORY_PRIORITY_INFORMATION { MemoryPriority: MEMORY_PRIORITY_BELOW_NORMAL };
        let _ = SetThreadInformation(
            GetCurrentThread(), ThreadMemoryPriority, (&priority as *const MEMORY_PRIORITY_INFORMATION).cast(),
            std::mem::size_of_val(&priority) as u32,
        );
    }

    let mut manager: Option<GlobalSystemMediaTransportControlsSessionManager> = None;
    let mut last_track_key = String::new();
    let mut last_active_app_id = String::new();
    let mut cover = CoverState::new();
    let mut track_rev: u64 = 0;
    let mut last_poll = Instant::now() - Duration::from_secs(10);

    while !stop.load(Ordering::Relaxed) {
        // 管理器可能创建失败（系统服务繁忙），每轮都尝试补建直到成功
        if manager.is_none() {
            if let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync() {
                if let Ok(mgr) = op.get() {
                    manager = Some(mgr);
                }
            }
        }

        // Wait for either an explicit user command or next lightweight poll interval
        // 自适应轮询：等封面时 350ms（尽快出图），播放 650ms，暂停 1200ms，无会话 3000ms
        let poll_interval = {
            let playing = state.lock().map(|s| s.is_playing).unwrap_or(false);
            let has_sess = state.lock().map(|s| s.has_session).unwrap_or(false);
            if cover.is_waiting_for_new_art() {
                Duration::from_millis(350)
            } else if playing {
                Duration::from_millis(650)
            } else if has_sess {
                Duration::from_millis(1200)
            } else {
                Duration::from_millis(3000)
            }
        };

        let wait_time = poll_interval.saturating_sub(last_poll.elapsed());
        let force_refresh;

        let (auto_select, manual_source_id, override_source_id) = selection
            .lock()
            .map(|g| g.clone())
            .unwrap_or((true, String::new(), String::new()));

        // 阻塞等待用户指令或下一次轮询时间点；两者都会触发一次刷新
        match cmd_rx.recv_timeout(wait_time) {
            Ok(MediaCommand::Refresh) => force_refresh = true,
            Ok(cmd) => {
                // 控制指令：用当前选择策略重新定位目标会话，再把它下发给该播放器
                if let Some(ref mgr) = manager {
                    let (chosen, _, _) = pick_session_and_list(
                        mgr,
                        auto_select,
                        &manual_source_id,
                        &override_source_id,
                        &last_active_app_id,
                    );
                    if let Some(session) = chosen {
                        execute_command(&session, cmd);
                    }
                }
                // Give media player ~90ms to apply state before re-reading
                thread::sleep(Duration::from_millis(90));
                force_refresh = true;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // 超时即定时轮询，走同样的刷新路径
                force_refresh = true;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }

        if stop.load(Ordering::Relaxed) {
            break;
        }

        if force_refresh {
            last_poll = Instant::now();
            // 每次刷新前重读选择策略，保证 UI 刚改的设置立即生效
            let (auto_select, manual_source_id, override_source_id) = selection
                .lock()
                .map(|g| g.clone())
                .unwrap_or((true, String::new(), String::new()));
            if let Some(ref mgr) = manager {
                let clear_override = poll_smtc(
                    mgr,
                    &state,
                    &notify_hwnd,
                    &mut last_track_key,
                    &mut last_active_app_id,
                    &mut cover,
                    &mut track_rev,
                    auto_select,
                    &manual_source_id,
                    &override_source_id,
                );
                if clear_override {
                    // 翻页 override 指向的会话已经消失，清空以免一直停摆
                    if let Ok(mut guard) = selection.lock() {
                        guard.2.clear();
                    }
                }
            }
        }
    }

    drop(manager);
    unsafe {
        CoUninitialize();
    }
}

/// 判断 AUMID 是否属于“专职音乐播放器”（网易云、QQ 音乐、Spotify 等）。
///
/// 用于自动选源时加权：同一个“正在播放”状态下，优先级给专职播放器，而不是
/// 浏览器里的任意视频（浏览器常有残留会话且不一定是用户想显示的那个）。
fn is_dedicated_music_player(aumid: &str) -> bool {
    let lower = aumid.to_ascii_lowercase();
    [
        "cloudmusic",
        "qqmusic",
        "kugou",
        "kuwo",
        "spotify",
        "applemusic",
        "foobar",
        "musicbee",
        "potplayer",
        "lx-music",
        "yesplaymusic",
        "saltplayer",
        "aimp",
        "itunes",
        "tidal",
        "groove",
        "zune",
        "soda",
        "qishui",
        "汽水",
    ]
    .iter()
    .any(|k| lower.contains(k))
}

/// 遍历系统所有 SMTC 会话，按策略选出目标会话，返回 `(选中会话, 会话列表, override 是否失效)`。
///
/// - 非自动模式：只在 `manual_source_id` 对应会话中挑，播放中的优先；
/// - 自动模式：用打分挑（播放 +1000、专职播放器 +200、OS 当前 +120、上次活跃 +80 等）；
/// - 存在翻页 override 且能匹配时，无条件覆盖上述结果（用户翻页优先）。
fn pick_session_and_list(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
    auto_select: bool,
    manual_source_id: &str,
    override_source_id: &str,
    last_active_app_id: &str,
) -> (Option<GlobalSystemMediaTransportControlsSession>, Vec<SmtcSessionEntry>, bool) {
    let mut entries: Vec<SmtcSessionEntry> = Vec::new();
    let mut chosen: Option<GlobalSystemMediaTransportControlsSession> = None;
    let mut override_match: Option<GlobalSystemMediaTransportControlsSession> = None;
    let mut best_score: i32 = i32::MIN;

    // 系统认定的“当前会话”，作为自动选源时的一个加权项
    let current_id = mgr
        .GetCurrentSession()
        .ok()
        .and_then(|s| s.SourceAppUserModelId().ok())
        .map(|s| s.to_string())
        .unwrap_or_default();

    if let Ok(sessions) = mgr.GetSessions() {
        let count = sessions.Size().unwrap_or(0);
        for i in 0..count {
            let Ok(s) = sessions.GetAt(i) else { continue };
            let source_id = s
                .SourceAppUserModelId()
                .map(|id| id.to_string())
                .unwrap_or_default();
            if source_id.is_empty() {
                continue;
            }
            let status = s
                .GetPlaybackInfo()
                .ok()
                .and_then(|info| info.PlaybackStatus().ok());
            let is_playing =
                status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
            let is_paused =
                status == Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused);

            // 同一 App 可能暴露多个会话，列表中按 AUMID 去重合并，任一在播放即视为播放
            if !entries.iter().any(|e| e.source_id.eq_ignore_ascii_case(&source_id)) {
                entries.push(SmtcSessionEntry {
                    display_name: friendly_app_name(&source_id),
                    source_id: source_id.clone(),
                    is_playing,
                });
            } else if is_playing {
                if let Some(e) = entries
                    .iter_mut()
                    .find(|e| e.source_id.eq_ignore_ascii_case(&source_id))
                {
                    e.is_playing = true;
                }
            }

            if !override_source_id.is_empty()
                && source_id.eq_ignore_ascii_case(override_source_id)
                && override_match.is_none()
            {
                override_match = Some(s.clone());
            }

            if !auto_select {
                if !manual_source_id.is_empty()
                    && source_id.eq_ignore_ascii_case(manual_source_id)
                {
                    let score = if is_playing { 2 } else { 1 };
                    if score > best_score {
                        best_score = score;
                        chosen = Some(s);
                    }
                }
            } else {
                // Smart auto-selection priority (outperforms basic OS current-session switching):
                // Playing music player > Playing OS current > Any playing > Sticky last-active > OS current > Paused music player > Other
                // 各维度加分求和，取最高分；平手时先遍历到的（GetSessions 顺序）胜出
                let mut score: i32 = 0;
                if is_playing {
                    score += 1000;
                    if is_dedicated_music_player(&source_id) {
                        score += 200;
                    }
                } else if is_paused {
                    score += 200;
                    if is_dedicated_music_player(&source_id) {
                        score += 60;
                    }
                }
                if !current_id.is_empty() && source_id.eq_ignore_ascii_case(&current_id) {
                    score += 120;
                }
                if !last_active_app_id.is_empty()
                    && source_id.eq_ignore_ascii_case(last_active_app_id)
                {
                    score += 80;
                }
                if score > best_score {
                    best_score = score;
                    chosen = Some(s);
                }
            }
        }
    }

    // Sort session list: playing first, then alphabetical by display name
    // 列表排序：播放中的排前面，同状态按名称排序，保证翻页顺序稳定不跳
    entries.sort_by(|a, b| {
        b.is_playing
            .cmp(&a.is_playing)
            .then_with(|| a.display_name.cmp(&b.display_name))
    });

    // override 指向的会话已不在列表里（播放器退出），需要上层清空该覆盖
    let override_expired = !override_source_id.is_empty() && override_match.is_none();
    if let Some(ov) = override_match {
        chosen = Some(ov);
    } else if auto_select && chosen.is_none() {
        // 自动模式下所有会话都被过滤掉时，兜底用 OS 的当前会话
        chosen = mgr.GetCurrentSession().ok();
    }

    (chosen, entries, override_expired)
}

/// 把控制指令翻译成对应播放器的 WinRT 异步调用。
///
/// 这里用 `.get()` 同步等待完成：worker 线程没有消息循环，异步操作必须就地等待，
/// 失败（播放器不支持该指令或已退出）一律忽略，不影响后续轮询。
fn execute_command(session: &GlobalSystemMediaTransportControlsSession, cmd: MediaCommand) {
    match cmd {
        MediaCommand::TogglePlayPause => {
            if let Ok(op) = session.TryTogglePlayPauseAsync() {
                let _ = op.get();
            }
        }
        MediaCommand::Next => {
            if let Ok(op) = session.TrySkipNextAsync() {
                let _ = op.get();
            }
        }
        MediaCommand::Previous => {
            if let Ok(op) = session.TrySkipPreviousAsync() {
                let _ = op.get();
            }
        }
        MediaCommand::SeekSeconds(secs) => {
            // WinRT 时间轴单位是 100ns tick：1 秒 = 10_000_000 tick
            let ticks = (secs.max(0.0) * 10_000_000.0) as i64;
            if let Ok(op) = session.TryChangePlaybackPositionAsync(ticks) {
                let _ = op.get();
            }
        }
        MediaCommand::Refresh => {}
    }
}

/// 为当前线程开启/关闭 EcoQoS（省电模式）。
///
/// 解码封面图是短时突发计算，用 PowerThrottling 让它跑在低功耗核心上，
/// 降低拔电时的能耗与发热。返回是否设置成功（旧系统可能不支持）。
fn set_artwork_eco_qos(enabled: bool) -> bool {
    // 置位 EXECUTION_SPEED 表示“允许降速执行”，0 表示恢复默认策略
    let mask = if enabled { THREAD_POWER_THROTTLING_EXECUTION_SPEED } else { 0 };
    let qos = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: mask,
        StateMask: mask,
    };
    unsafe {
        SetThreadInformation(
            GetCurrentThread(), ThreadPowerThrottling, (&qos as *const THREAD_POWER_THROTTLING_STATE).cast(),
            std::mem::size_of_val(&qos) as u32,
        ).is_ok()
    }
}

/// 封面图状态机：负责取图、去重、以及抵挡“上一首的迟到缩略图”。
///
/// 播放器改名和换图不是原子的：旧图的异步流可能在新曲目开始后才返回，
/// 因此需要记录上一张图的内容指纹，并在时间窗内拒绝同名同 App 的重复图。
struct CoverState {
    /// 当前曲目的封面（None 表示还没取到，UI 显示占位）。
    art: Option<Arc<AlbumArt>>,
    /// 上一张已采纳封面的 `(内容指纹, app_id, album)`，用于过滤迟到图片。
    previous: Option<(u64, String, String)>,
    /// 封面版本号，每采纳一张新图自增，配合 `MediaSnapshot::art_revision` 触发淡入。
    revision: u64,
    /// 当前曲目开始时间，用于“新图等待窗口”判定。
    track_changed_at: Instant,
    /// 下次允许尝试取图的时间（失败/无图时指数退避，避免频繁拉流）。
    retry_at: Instant,
}

/// 封面状态的创建与流转。
impl CoverState {
    /// 创建空状态，时间基准取当前时刻。
    fn new() -> Self {
        let now = Instant::now();
        Self { art: None, previous: None, revision: 0, track_changed_at: now, retry_at: now }
    }

    /// 切换到新曲目：清空封面、重置等待窗口，并允许立刻重试取图。
    fn begin_track(&mut self) {
        self.art = None;
        self.track_changed_at = Instant::now();
        self.retry_at = self.track_changed_at;
    }

    /// 是否仍处于“新曲目还没出图”的窗口（3 秒），此时用更短的轮询/重试间隔。
    fn is_waiting_for_new_art(&self) -> bool {
        self.art.is_none() && self.track_changed_at.elapsed() < Duration::from_secs(3)
    }

    /// 判断一张缩略图是否可以采纳（即不是上一首的迟到图片）。
    ///
    /// 规则：指纹不同 或 App 不同 或 专辑相同但已过 1200ms 宽限期即可采纳；
    /// 反之在同一曲目刚开始的短时间内，同 App 同专辑的重复图会被拒绝，
    /// 避免“上一首封面盖住新曲目”的闪回。
    /// 注意：部分播放器不上报 AlbumTitle（如网易云整轨播放），
    /// 这种情况下只能靠 1200ms 宽限后放行。
    fn accepts_thumbnail(&self, fingerprint: u64, app_id: &str, album: &str) -> bool {
        let Some((prior, prior_app, prior_album)) = &self.previous else {
            return true;
        };
        *prior != fingerprint
            || app_id != prior_app
            || (album == prior_album
                && self.track_changed_at.elapsed() >= Duration::from_millis(1200))
    }

    /// 尝试读取并解码封面缩略图；成功后自增 `revision` 并记录指纹。
    ///
    /// 已有封面或处于退避期时直接返回（调用频率由轮询间隔控制）。
    fn fetch(&mut self, thumb_ref: Option<windows::Storage::Streams::IRandomAccessStreamReference>,
             app_id: &str, album: &str) {
        if self.art.is_some() || Instant::now() < self.retry_at {
            return;
        }
        // 新曲目等图期间用 300ms 快速重试，稳定后降到 2s，避免频繁打开流
        let interval = if self.is_waiting_for_new_art() { 300 } else { 2000 };
        self.retry_at = Instant::now() + Duration::from_millis(interval);
        let Some(bytes) = thumb_ref.as_ref().and_then(read_thumbnail_bytes) else { return };
        // 对原始字节做哈希作为内容指纹：不解码就能判断是否同一张图
        let mut hash = DefaultHasher::new();
        bytes.hash(&mut hash);
        let fingerprint = hash.finish();
        if self.accepts_thumbnail(fingerprint, app_id, album) {
            // 解码是短时 CPU 突发，前后切换 EcoQoS 让它在低功耗核上跑
            let eco_enabled = set_artwork_eco_qos(true);
            let decoded = AlbumArt::decode(&bytes);
            if eco_enabled {
                set_artwork_eco_qos(false);
            }
            if let Ok(art) = decoded {
                self.art = Some(Arc::new(art));
                self.revision = self.revision.wrapping_add(1);
                self.previous = Some((fingerprint, app_id.to_owned(), album.to_owned()));
            }
        }
    }
}

/// 采集一次完整快照并发布：选会话 -> 读状态/时间轴/元数据 -> 处理封面 -> 通知 UI。
///
/// 返回 `true` 表示调用方应清空 selection 中的翻页 override（目标会话已消失）。
/// 关键时序：曲目变化时先发布“有标题、无新图”的快照，取图完成后再发布一次，
/// 否则换图慢的播放器会让新曲目先显示上一首的封面。
fn poll_smtc(
    mgr: &GlobalSystemMediaTransportControlsSessionManager,
    state: &Arc<Mutex<Arc<MediaSnapshot>>>,
    notify_hwnd: &Arc<Mutex<isize>>,
    last_track_key: &mut String,
    last_active_app_id: &mut String,
    cover: &mut CoverState,
    track_rev: &mut u64,
    auto_select: bool,
    manual_source_id: &str,
    override_source_id: &str,
) -> bool {
    let (chosen, available_sessions, override_expired) = pick_session_and_list(
        mgr,
        auto_select,
        manual_source_id,
        override_source_id,
        last_active_app_id,
    );
    // 没有可用会话：发布空快照、清空曲目记忆与封面状态
    let Some(session) = chosen else {
        let empty = MediaSnapshot {
            available_sessions,
            ..MediaSnapshot::default()
        };
        publish_media(state, notify_hwnd, empty);
        last_track_key.clear();
        *cover = CoverState::new();
        return override_expired;
    };

    let app_id = session
        .SourceAppUserModelId()
        .map(|s| s.to_string())
        .unwrap_or_default();
    let source_app = friendly_app_name(&app_id);

    let is_playing = session
        .GetPlaybackInfo()
        .ok()
        .and_then(|info| info.PlaybackStatus().ok())
        .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
        .unwrap_or(false);

    let can_seek = session
        .GetPlaybackInfo()
        .ok()
        .and_then(|info| info.Controls().ok())
        .and_then(|c| c.IsPlaybackPositionEnabled().ok())
        .unwrap_or(false);

    let (title, artist, album, thumb_ref) = match session.TryGetMediaPropertiesAsync() {
        Ok(op) => match op.get() {
            Ok(props) => (
                props.Title().map(|s| s.to_string()).unwrap_or_default(),
                props.Artist().map(|s| s.to_string()).unwrap_or_default(),
                props.AlbumTitle().map(|s| s.to_string()).unwrap_or_default(),
                props.Thumbnail().ok(),
            ),
            Err(_) => return override_expired,
        },
        Err(_) => return override_expired,
    };

    if title.trim().is_empty() && !is_playing {
        // 有会话却既无标题又未播放（播放器刚启动或已停止），视为无内容
        let empty = MediaSnapshot {
            available_sessions,
            ..MediaSnapshot::default()
        };
        publish_media(state, notify_hwnd, empty);
        last_track_key.clear();
        *cover = CoverState::new();
        return override_expired;
    }

    if is_playing {
        // 记录最近真正在播放的 App，作为下一轮自动选源的“粘性”加分项
        *last_active_app_id = app_id.clone();
    }

    let (position_secs, duration_secs) = read_timeline(&session, is_playing);
    // 曲目标识 = App + 标题 + 歌手；专辑变化也算换曲（同一专辑切换到不同轨）
    let track_key = format!("{app_id}\0{title}\0{artist}");
    let track_changed = track_key != *last_track_key
        || (!album.is_empty() && state.lock().is_ok_and(|previous| {
            !previous.album.is_empty() && previous.album != album
        }));
    if track_changed {
        logger::info("SMTC", &format!("Track -> '{title}' - '{artist}' [{source_app}]"));
        *last_track_key = track_key;
        *track_rev = track_rev.wrapping_add(1);
        cover.begin_track();
    }

    let mut snapshot = MediaSnapshot {
        has_session: true,
        is_playing,
        title: if title.trim().is_empty() { "正在播放".into() } else { title },
        artist,
        album,
        source_app,
        app_id,
        position_secs,
        duration_secs,
        can_seek,
        captured_at: Instant::now(),
        track_revision: *track_rev,
        art_revision: cover.revision,
        art: cover.art.clone(),
        available_sessions,
    };
    if track_changed {
        // Some players change the title before replacing the thumbnail stream.
        // Publish the new title and its placeholder before reading that stream.
        // 所以先发一版“新标题 + 旧/无封面”的快照，等取图完成后再发第二版
        publish_media(state, notify_hwnd, snapshot.clone());
    }
    cover.fetch(thumb_ref, &snapshot.app_id, &snapshot.album);
    snapshot.art_revision = cover.revision;
    snapshot.art = cover.art.clone();
    publish_media(state, notify_hwnd, snapshot);
    override_expired
}

/// 写入新快照，并仅在“界面可见内容”发生变化时投递重绘通知。
///
/// 用 `Arc::make_mut` 做写时复制：UI 线程可能仍持有旧快照渲染中，
/// 这里若引用不唯一就克隆一份再改，保证渲染方读到的始终是完整一致的数据。
fn publish_media(
    state: &Mutex<Arc<MediaSnapshot>>,
    notify_hwnd: &Arc<Mutex<isize>>,
    next: MediaSnapshot,
) {
    let Ok(mut current) = state.lock() else { return };
    // 只比较会影响界面的字段；位置偏差超过 0.8s 也算变化（例如用户拖了进度条）
    let changed = current.has_session != next.has_session
        || current.is_playing != next.is_playing
        || current.can_seek != next.can_seek
        || current.album != next.album
        || current.track_revision != next.track_revision
        || current.art_revision != next.art_revision
        || current.duration_secs != next.duration_secs
        || current.available_sessions != next.available_sessions
        || (current.live_position_secs() - next.position_secs).abs() > 0.8;
    // 写时复制替换；随后立刻释放锁再投递消息，避免通知期间持锁
    *Arc::make_mut(&mut *current) = next;
    drop(current);
    if changed {
        post_notify(notify_hwnd);
    }
}

/// 封面去重逻辑的单元测试。
#[cfg(test)]
mod cover_tests {
    use super::*;

    /// 新曲目刚开始的宽限期内，同 App 同专辑的旧图不应被采纳；
    /// 超过 1200ms 或指纹/App 变化后应放行。
    #[test]
    fn stale_thumbnail_cannot_replace_the_new_track_placeholder() {
        let mut cover = CoverState::new();
        cover.previous = Some((7, "player".into(), "album A".into()));
        cover.begin_track();
        assert!(!cover.accepts_thumbnail(7, "player", "album B"));
        assert!(!cover.accepts_thumbnail(7, "player", "album A"));
        assert!(cover.accepts_thumbnail(8, "player", "album B"));

        cover.track_changed_at -= Duration::from_secs(2);
        assert!(cover.accepts_thumbnail(7, "player", "album A"));
        assert!(!cover.accepts_thumbnail(7, "player", ""));
        assert!(cover.accepts_thumbnail(7, "another player", "album A"));
        assert!(!cover.accepts_thumbnail(7, "player", "album B"));

        // Players that omit SMTC AlbumTitle (e.g. NetEase playing a full album) still accept
        // the shared album artwork once the brief stale-thumbnail grace window elapses.
        cover.previous = Some((9, "cloudmusic.exe".into(), String::new()));
        cover.begin_track();
        assert!(!cover.accepts_thumbnail(9, "cloudmusic.exe", ""));
        cover.track_changed_at -= Duration::from_millis(1300);
        assert!(cover.accepts_thumbnail(9, "cloudmusic.exe", ""));
    }
}

/// 读取播放器时间轴，返回 `(当前位置秒, 总时长秒)`；无有效时间轴时返回 `(0, 0)`。
///
/// 注意：`LastUpdatedTime` 是播放器最后一次上报的时刻，距离现在可能已过几百毫秒，
/// 因此播放中要把这段“未上报的流逝时间”补上，否则进度条会周期性回跳。
fn read_timeline(
    session: &GlobalSystemMediaTransportControlsSession,
    is_playing: bool,
) -> (f64, f64) {
    let Ok(tl) = session.GetTimelineProperties() else {
        return (0.0, 0.0);
    };
    let (Ok(start), Ok(end), Ok(pos)) = (tl.StartTime(), tl.EndTime(), tl.Position()) else {
        return (0.0, 0.0);
    };
    if end.Duration <= start.Duration {
        return (0.0, 0.0);
    }
    let duration_secs = end.Duration.saturating_sub(start.Duration) as f64 / 10_000_000.0;
    let mut pos_secs = pos.Duration.saturating_sub(start.Duration) as f64 / 10_000_000.0;

    // Account for time elapsed since player last pushed LastUpdatedTime
    // 若距上次上报超过 1 小时（3.6e12 ticks）说明是陈旧数据，直接忽略
    if is_playing {
        if let Ok(last_upd) = tl.LastUpdatedTime() {
            if last_upd.UniversalTime > 0 {
                let now_ft = current_filetime_100ns();
                let delta_ticks = now_ft - last_upd.UniversalTime;
                if delta_ticks > 0 && delta_ticks < 3_600_000_000_000 {
                    pos_secs += (delta_ticks as f64) / 10_000_000.0;
                }
            }
        }
    }
    (pos_secs.clamp(0.0, duration_secs), duration_secs)
}

/// 读取当前系统时间并转换为 FILETIME 风格的 100ns 计数。
///
/// 与 SMTC 的 `LastUpdatedTime` 同一时间基准，可直接相减得到流逝时长。
fn current_filetime_100ns() -> i64 {
    use windows::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
    unsafe {
        let ft = GetSystemTimeAsFileTime();
        ((ft.dwHighDateTime as i64) << 32) | (ft.dwLowDateTime as u32 as i64)
    }
}

/// 把封面缩略图的异步流一次性读成自有字节数组。
///
/// 用 `DataReader` 复制到 `Vec<u8>`：WinRT 的 Buffer 生命周期由 COM 管理，
/// 只有复制成自有内存才能安全地传给解码器并在之后继续使用。
/// 空图或大于 8MB 的异常图片直接返回 None，避免无谓的内存分配。
fn read_thumbnail_bytes(
    thumb: &windows::Storage::Streams::IRandomAccessStreamReference,
) -> Option<Vec<u8>> {
    let stream = thumb.OpenReadAsync().ok()?.get().ok()?;
    let size = stream.Size().ok()?;
    // 尺寸校验放在分配之前，防止恶意/异常的巨型流打爆内存
    if size == 0 || size > 8 * 1024 * 1024 {
        return None;
    }
    let size_u32 = size as u32;
    let buffer = Buffer::Create(size_u32).ok()?;
    let filled = stream
        .ReadAsync(&buffer, size_u32, InputStreamOptions::None)
        .ok()?
        .get()
        .ok()?;
    let len = filled.Length().ok()? as usize;
    if len == 0 {
        return None;
    }
    let reader = windows::Storage::Streams::DataReader::FromBuffer(&filled).ok()?;
    let mut bytes = vec![0u8; len];
    reader.ReadBytes(&mut bytes).ok()?;
    Some(bytes)
}

/// 根据 AUMID 猜测播放器的显示名称（中文优先），无法识别时退化为进程名。
///
/// 只做字符串包含匹配，成本极低；未知 App 会去掉路径前缀与 `.exe` 后缀，
/// 仍为空则显示“系统媒体”兜底，保证 UI 永远有内容可显示。
fn friendly_app_name(aumid: &str) -> String {
    let lower = aumid.to_lowercase();
    if lower.contains("cloudmusic") || lower.contains("netease") || lower.contains("163") {
        "网易云音乐".into()
    } else if lower.contains("qqmusic") {
        "QQ 音乐".into()
    } else if lower.contains("kugou") {
        "酷狗音乐".into()
    } else if lower.contains("kuwo") {
        "酷我音乐".into()
    } else if lower.contains("soda") || lower.contains("qishui") || lower.contains("汽水") {
        "汽水音乐".into()
    } else if lower.contains("spotify") {
        "Spotify".into()
    } else if lower.contains("applemusic") || lower.contains("itunes") {
        "Apple Music".into()
    } else if lower.contains("yesplay") {
        "YesPlayMusic".into()
    } else if lower.contains("lx-music") {
        "LX Music".into()
    } else if lower.contains("foobar") {
        "foobar2000".into()
    } else if lower.contains("potplayer") {
        "PotPlayer".into()
    } else if lower.contains("msedge") {
        "Edge".into()
    } else if lower.contains("chrome") {
        "Chrome".into()
    } else if lower.contains("firefox") {
        "Firefox".into()
    } else if lower.contains("bilibili") {
        "哔哩哔哩".into()
    } else {
        // Fallback: strip .exe / package hash
        // 兜底：AUMID 形如 "路径\app.exe!App" 或 "包名_hash!App"，取最后一段并去掉后缀
        let base = aumid
            .rsplit(['\\', '/', '!'])
            .next()
            .unwrap_or(aumid)
            .trim_end_matches(".exe")
            .trim_end_matches(".EXE");
        if base.is_empty() {
            "系统媒体".into()
        } else {
            base.to_string()
        }
    }
}
