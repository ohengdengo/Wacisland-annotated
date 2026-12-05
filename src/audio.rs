//! 系统音频频谱采集模块（WASAPI 回环 + FFT）。
//!
//! 职责：从 Windows 默认播放设备的共享模式回环（loopback）中抓取当前正在播放的
//! 系统声音，做 2048 点 FFT，输出 5 段归一化频段能量，供 UI 频谱可视化使用。
//!
//! 架构位置：底层采集层。`AudioSpectrum` 由上层按帧轮询 `levels()`；
//! 内部有专用工作线程 `wacisland-wasapi`，负责 COM 初始化、设备枚举、抓包与 FFT，
//! 与主线程之间仅通过 `Arc<[AtomicU32; 5]>` 交换数据，不加锁。
//!
//! 关键设计与坑：
//! - 热点循环（抓包 + FFT）零堆分配：所有缓冲区在 worker 启动时一次性分配。
//! - 频段用 `AtomicU32` 存 f32 的位模式（`to_bits`/`from_bits`），实现无锁读写。
//! - 空闲/暂停时 worker 主动 `park()`，做到 0% 空闲 CPU 占用。
//! - WASAPI 必须在已初始化 COM 的线程上调用；默认输出设备切换或设备失效时
//!   接口会报错，需要丢弃 `CaptureSession` 后重新打开。

use std::f32::consts::PI;
use std::sync::{
    atomic::{AtomicBool, AtomicU32, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

use windows::core::{implement, Result, PCWSTR};
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, DEVICE_STATE,
    WAVEFORMATEX,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
    COINIT_MULTITHREADED,
};

use crate::logger;

/// 频谱段数：最左为最低低频，最右为最高高频，共 5 段。
pub const SPECTRUM_BANDS: usize = 5;
/// FFT 点数，必须为 2 的幂；48kHz 下每个 bin 约 23.4Hz，低频分辨率足够。
const FFT_SIZE: usize = 2048;
/// WAVE_FORMAT_PCM：整数 PCM 格式标签。
const WAVE_FORMAT_PCM: u16 = 1;
/// WAVE_FORMAT_IEEE_FLOAT：32 位浮点 PCM 格式标签。
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
/// WAVE_FORMAT_EXTENSIBLE：带扩展子格式 GUID 的格式标签。
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
// KSDATAFORMAT_SUBTYPE_IEEE_FLOAT = {00000003-0000-0010-8000-00AA00389B71}
/// 扩展格式子类型 GUID 的 Data1 字段值，用于识别 IEEE float 子类型。
const SUBTYPE_IEEE_FLOAT_DATA1: u32 = 0x0000_0003;

/// 系统音频频谱分析器（WASAPI 回环）。
///
/// 构造后在后台线程持续采集默认播放设备的声音并计算 5 段频谱；
/// 上层只需调用 `levels()` 无锁读取，无需关心 COM 与线程细节。
/// 丢弃本对象时会通知 worker 退出并回收线程。
/// Real-time WASAPI system audio loopback spectrum analyzer.
/// - Zero heap allocations in the audio/FFT hot loop
/// - Lock-free atomic 5-band output (lowest bass on left -> highest treble on right)
/// - Auto-suspends audio capture when paused/idle or visualizer disabled (0% idle CPU)
pub struct AudioSpectrum {
    /// 5 段频段的当前能量，按 f32 位模式存放，供无锁读取。
    bands: Arc<[AtomicU32; SPECTRUM_BANDS]>,
    /// worker 是否处于激活采集状态；为 false 时 worker 会 park 休眠。
    active: Arc<AtomicBool>,
    /// 退出标志，`Drop` 中置位并唤醒 worker。
    stop: Arc<AtomicBool>,
    /// worker 线程句柄，用于 `unpark` 唤醒（不负责 join）。
    worker: Option<thread::Thread>,
}

/// `AudioSpectrum` 的构造与无锁读取接口。
impl AudioSpectrum {
    /// 创建分析器并启动后台采集线程。
    ///
    /// 返回后线程可能尚未真正打开 WASAPI 会话（失败会重试），
    /// 但对象本身一定可用；读取到的频段初值为 0。
    pub fn start() -> Self {
        // 5 个频段全部初始化为 0.0f32 的位模式
        let bands = Arc::new([
            AtomicU32::new(0.0f32.to_bits()),
            AtomicU32::new(0.0f32.to_bits()),
            AtomicU32::new(0.0f32.to_bits()),
            AtomicU32::new(0.0f32.to_bits()),
            AtomicU32::new(0.0f32.to_bits()),
        ]);
        let active = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let b_clone = Arc::clone(&bands);
        let a_clone = Arc::clone(&active);
        let s_clone = Arc::clone(&stop);

        // 独立线程并显式限制栈大小，控制常驻内存
        let worker = thread::Builder::new()
            .name("wacisland-wasapi".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                wasapi_worker(b_clone, a_clone, s_clone);
            })
            .ok()
            .map(|handle| handle.thread().clone());

        Self {
            bands,
            active,
            stop,
            worker,
        }
    }

    /// 开启/关闭采集；状态切换时 `unpark` 唤醒 worker，关闭时立即清零频段。
    ///
    /// 用 `swap` 拿到旧值判断是否真的发生变化，避免每帧重复唤醒。
    pub fn set_active(&self, enabled: bool) {
        let prev = self.active.swap(enabled, Ordering::Release);
        if prev != enabled {
            if let Some(worker) = &self.worker {
                worker.unpark();
            }
            if !enabled {
                for b in self.bands.iter() {
                    b.store(0.0f32.to_bits(), Ordering::Relaxed);
                }
            }
        }
    }

    /// 无锁读取 5 段归一化实时能量（0.0..=1.0，低频 -> 高频）。
    ///
    /// 读到的值可能来自不同时刻（每段独立 Relaxed 读），对可视化用途足够。
    /// Lock-free read of the 5 normalized real-time frequency bands (0.0..=1.0, low -> high).
    #[inline]
    pub fn levels(&self) -> [f32; SPECTRUM_BANDS] {
        [
            f32::from_bits(self.bands[0].load(Ordering::Relaxed)),
            f32::from_bits(self.bands[1].load(Ordering::Relaxed)),
            f32::from_bits(self.bands[2].load(Ordering::Relaxed)),
            f32::from_bits(self.bands[3].load(Ordering::Relaxed)),
            f32::from_bits(self.bands[4].load(Ordering::Relaxed)),
        ]
    }
}

/// 析构时置位退出标志并唤醒 worker；线程自行退出，不做 join 以免阻塞 UI 线程。
impl Drop for AudioSpectrum {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = &self.worker {
            worker.unpark();
        }
    }
}

/// 默认播放设备变更通知回调（实现 IMMNotificationClient）。
///
/// 只在“渲染流 + eConsole 角色”的默认设备变化时置位并唤醒 worker，
/// 其余事件忽略，减少无意义的重开会话。
#[implement(IMMNotificationClient)]
struct DefaultOutputNotification {
    /// 发生变更时置 true，worker 会消费并重开回环。
    changed: Arc<AtomicBool>,
    /// 需要唤醒的 worker 线程句柄。
    worker: thread::Thread,
}

/// COM 回调实现：这里的回调运行在系统线程上，必须只做轻量操作。
impl IMMNotificationClient_Impl for DefaultOutputNotification_Impl {
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, role: ERole, _: &PCWSTR) -> Result<()> {
        // 仅关心播放设备的默认输出（eConsole）变化
        if flow == eRender && role == eConsole {
            self.changed.store(true, Ordering::Release);
            self.worker.unpark();
        }
        Ok(())
    }

    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> Result<()> {
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> Result<()> {
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> Result<()> {
        Ok(())
    }
}

/// 设备通知订阅的生命周期封装：持有 enumerator 与回调，
/// `Drop` 时负责反注册，避免回调指向已释放的数据。
struct EndpointNotifications {
    /// 设备枚举器，反注册时要用。
    enumerator: IMMDeviceEnumerator,
    /// 注册的通知回调对象。
    callback: IMMNotificationClient,
}

/// 设备通知的注册/反注册。
impl EndpointNotifications {
    /// 创建枚举器并注册默认输出变更回调。
    ///
    /// 失败（如某些系统上服务不可用）时返回错误，调用方应退避重试。
    fn register(changed: Arc<AtomicBool>) -> Result<Self> {
        // 回调里保存当前线程句柄，变更时唤醒它
        let callback = DefaultOutputNotification {
            changed,
            worker: thread::current(),
        }
        .into();
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            enumerator.RegisterEndpointNotificationCallback(&callback)?;
            Ok(Self { enumerator, callback })
        }
    }
}

/// 反注册回调；失败也无法补救，故忽略返回值。
impl Drop for EndpointNotifications {
    fn drop(&mut self) {
        unsafe {
            let _ = self.enumerator.UnregisterEndpointNotificationCallback(&self.callback);
        }
    }
}

/// 采样格式枚举：仅区分我们关心的两种混音格式。
#[derive(Clone, Copy)]
enum SampleFmt {
    /// 32 位浮点（WASAPI 共享模式最常见）。
    F32,
    /// 16 位整数 PCM。
    I16,
}

/// 一次已打开的 WASAPI 回环捕获会话。
///
/// 持有 COM 接口，`Drop` 时停止流；设备失效后由 worker 丢弃并重建。
struct CaptureSession {
    /// 音频客户端，负责初始化与 Start/Stop。
    client: IAudioClient,
    /// 抓包接口，负责取 buffer。
    capture: IAudioCaptureClient,
    /// 声道数（至少 1）。
    channels: usize,
    /// 混音采样率（至少 8000）。
    sample_rate: u32,
    /// 采样格式。
    fmt: SampleFmt,
}

/// 打开默认输出设备的共享模式回环会话。
impl CaptureSession {
    /// 枚举默认播放设备并以 loopback 方式打开捕获。
    ///
    /// 返回 `None` 表示当前环境无法打开（设备缺失、被独占等），
    /// 调用方应稍后重试而不是当成致命错误。
    fn open() -> Option<Self> {
        unsafe {
            let enumerator: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
            let device = enumerator
                .GetDefaultAudioEndpoint(eRender, eConsole)
                .ok()?;
            let client: IAudioClient = device.Activate(CLSCTX_ALL, None).ok()?;
            // GetMixFormat 返回由 COM 分配的内存，用完必须 CoTaskMemFree
            let fmt_ptr = client.GetMixFormat().ok()?;
            if fmt_ptr.is_null() {
                return None;
            }
            let wf: WAVEFORMATEX = *fmt_ptr;
            let channels = (wf.nChannels as usize).max(1);
            let sample_rate = wf.nSamplesPerSec.max(8000);
            let fmt = detect_sample_fmt(fmt_ptr, &wf);

            // 25ms shared loopback buffer (250,000 * 100ns)
            // 共享模式 + LOOPBACK 才能采到“系统正在播放”的声音
            let init_res = client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                250_000,
                0,
                fmt_ptr,
                None,
            );
            // 无论 Initialize 成功与否都要释放格式内存
            CoTaskMemFree(Some(fmt_ptr as *const _));
            init_res.ok()?;

            let capture: IAudioCaptureClient = client.GetService().ok()?;
            client.Start().ok()?;

            logger::info(
                "AUDIO",
                &format!(
                    "WASAPI loopback started: {} Hz, {} ch, fmt={}",
                    sample_rate,
                    channels,
                    match fmt {
                        SampleFmt::F32 => "f32",
                        SampleFmt::I16 => "i16",
                    }
                ),
            );

            Some(Self {
                client,
                capture,
                channels,
                sample_rate,
                fmt,
            })
        }
    }
}

/// 丢弃会话时停止音频流；即使失败也无能为力，忽略错误。
impl Drop for CaptureSession {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// 根据 WAVEFORMATEX（含 EXTENSIBLE 扩展）判断实际采样格式。
///
/// # Safety
/// `ptr` 必须指向有效的 `WAVEFORMATEXTENSIBLE`/`WAVEFORMATEX` 内存，
/// 且在 EXTENSIBLE 分支里 `cbSize >= 22` 才能安全读取偏移 24 字节处的子格式 GUID。
unsafe fn detect_sample_fmt(ptr: *const WAVEFORMATEX, wf: &WAVEFORMATEX) -> SampleFmt {
    if wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT {
        return SampleFmt::F32;
    }
    if wf.wFormatTag == WAVE_FORMAT_PCM && wf.wBitsPerSample == 16 {
        return SampleFmt::I16;
    }
    if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE && wf.cbSize >= 22 {
        // SubFormat GUID starts at offset 24 bytes into WAVEFORMATEXTENSIBLE (18 + 6)
        // 只比较 GUID 的 Data1 即可区分 float/int（Data2/3/Data4 对 PCM 系是固定的）
        let sub_data1 = *((ptr as *const u8).add(24) as *const u32);
        if sub_data1 == SUBTYPE_IEEE_FLOAT_DATA1 {
            return SampleFmt::F32;
        }
        if wf.wBitsPerSample == 16 {
            return SampleFmt::I16;
        }
    }
    // 兜底：按位深猜测，32 位通常就是 float
    if wf.wBitsPerSample == 32 {
        SampleFmt::F32
    } else {
        SampleFmt::I16
    }
}

/// 采集线程主循环：初始化 COM -> 打开/维持回环会话 -> 抓包填环形缓冲 -> FFT -> 发布频段。
///
/// `bands_out` 为无锁输出，`active` 控制采集开关，`stop` 控制线程退出。
/// 整个循环遵循“有活干活、没活 park”的模式，空闲时几乎不消耗 CPU。
fn wasapi_worker(
    bands_out: Arc<[AtomicU32; SPECTRUM_BANDS]>,
    active: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
) {
    // WASAPI/COM 必须在本线程初始化；MTA 模式与 UI 线程互不干扰
    if unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }.is_err() {
        return;
    }

    // Precomputed Hann window + zero-allocation 2048-pt FFT ring/work buffers
    // (~23.4 Hz/bin at 48 kHz -> accurate sub-bass & bass resolution!)
    // 汉宁窗预先算好，避免每帧重复三角函数计算
    let mut hann = vec![0.0f32; FFT_SIZE];
    for (i, w) in hann.iter_mut().enumerate() {
        *w = 0.5 * (1.0 - (2.0 * PI * (i as f32) / (FFT_SIZE as f32 - 1.0)).cos());
    }
    // 旋转因子（twiddle）预计算：FFT 内层只需查表
    let twiddles: Vec<_> = (0..FFT_SIZE / 2)
        .map(|i| (-2.0 * PI * i as f32 / FFT_SIZE as f32).sin_cos())
        .collect();
    // 环形缓冲：持续写入最新单声道样本，环形索引用位与代替取模
    let mut ring = vec![0.0f32; FFT_SIZE];
    let mut ring_pos = 0usize;
    let mut re = vec![0.0f32; FFT_SIZE];
    let mut im = vec![0.0f32; FFT_SIZE];
    // 每段的一阶平滑值，用于快起慢落的视觉手感
    let mut smooth = [0.0f32; SPECTRUM_BANDS];
    // AGC 峰值跟踪初始值
    let mut peak_agc = 0.18f32;

    let mut session: Option<CaptureSession> = None;
    let output_changed = Arc::new(AtomicBool::new(false));
    let mut notifications = None;
    let mut next_registration = Instant::now();

    while !stop.load(Ordering::Acquire) {
        // 非激活状态：释放会话、清零频段并 park 休眠，直到被 unpark
        if !active.load(Ordering::Acquire) {
            if session.take().is_some() {
                for band in bands_out.iter() {
                    band.store(0.0f32.to_bits(), Ordering::Relaxed);
                }
                logger::info("AUDIO", "WASAPI loopback suspended (idle/paused)");
            }
            // 二次检查，避免刚被置位 active 就睡下去
            if !active.load(Ordering::Acquire) && !stop.load(Ordering::Acquire) {
                thread::park();
            }
            continue;
        }

        // 通知注册可能失败（系统服务未就绪），失败后退避 5 秒重试
        if notifications.is_none() && Instant::now() >= next_registration {
            match EndpointNotifications::register(Arc::clone(&output_changed)) {
                Ok(subscription) => {
                    notifications = Some(subscription);
                    // The default may have changed while registration was unavailable.
                    // 注册成功也强制刷新一次，覆盖注册空窗期发生的设备切换
                    output_changed.store(true, Ordering::Release);
                }
                Err(err) => {
                    logger::warn("AUDIO", &format!("WASAPI device notifications unavailable: {err}"));
                    next_registration = Instant::now() + Duration::from_secs(5);
                }
            }
        }

        // Consume the notification before opening so changes during open stay pending.
        // 先消费标志再打开会话：打开过程中若再变化，新的 true 会保留到下一轮
        if output_changed.swap(false, Ordering::AcqRel) && session.take().is_some() {
            logger::info("AUDIO", "Default audio output changed; reopening WASAPI loopback");
        }

        // 没有会话时尝试打开；失败则间隔 400ms 重试
        if session.is_none() {
            for band in bands_out.iter() {
                band.store(0.0f32.to_bits(), Ordering::Relaxed);
            }
            session = CaptureSession::open();
            if session.is_none() {
                thread::park_timeout(Duration::from_millis(400));
                continue;
            }
            // 新会话开启后清空历史缓冲与平滑状态，避免旧数据串味
            ring.fill(0.0);
            ring_pos = 0;
            smooth = [0.0; SPECTRUM_BANDS];
            peak_agc = 0.18;
        }

        let mut device_lost = false;
        let mut got_audio = false;

        if let Some(ref cap) = session {
            // 一次排空所有可用 packet，避免积压导致延迟累积
            loop {
                let packet_frames = match unsafe { cap.capture.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(_) => {
                        device_lost = true;
                        break;
                    }
                };
                if packet_frames == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                if unsafe {
                    cap.capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                }
                .is_err()
                {
                    device_lost = true;
                    break;
                }

                let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                let frames = num_frames as usize;

                // 静音 packet 直接填 0，不做格式解析（此时 data_ptr 可能无效）
                if is_silent || data_ptr.is_null() {
                    for _ in 0..frames.min(FFT_SIZE) {
                        ring[ring_pos] = 0.0;
                        ring_pos = (ring_pos + 1) & (FFT_SIZE - 1);
                    }
                } else {
                    got_audio = true;
                    let ch = cap.channels;
                    match cap.fmt {
                        // f32 直接加权平均成单声道；环形索引用 & (N-1) 取模加速
                        SampleFmt::F32 => {
                            let samples = unsafe {
                                std::slice::from_raw_parts(data_ptr as *const f32, frames * ch)
                            };
                            for f in 0..frames {
                                let base = f * ch;
                                let mono = if ch >= 2 {
                                    0.5 * (samples[base] + samples[base + 1])
                                } else {
                                    samples[base]
                                };
                                ring[ring_pos] = mono;
                                ring_pos = (ring_pos + 1) & (FFT_SIZE - 1);
                            }
                        }
                        // i16 需除以 32768 归一化到 -1..1，再混合成单声道
                        SampleFmt::I16 => {
                            let samples = unsafe {
                                std::slice::from_raw_parts(data_ptr as *const i16, frames * ch)
                            };
                            for f in 0..frames {
                                let base = f * ch;
                                let mono = if ch >= 2 {
                                    0.5 * (samples[base] as f32 + samples[base + 1] as f32)
                                        / 32768.0
                                } else {
                                    samples[base] as f32 / 32768.0
                                };
                                ring[ring_pos] = mono;
                                ring_pos = (ring_pos + 1) & (FFT_SIZE - 1);
                            }
                        }
                    }
                }

                // 每个 packet 必须 ReleaseBuffer，否则 WASAPI 缓冲区会耗尽
                if unsafe { cap.capture.ReleaseBuffer(num_frames) }.is_err() {
                    device_lost = true;
                    break;
                }
            }

            if !device_lost {
                if got_audio {
                    // Remove DC offset before Hann windowing so low-frequency bin 1 stays clean
                    // 去直流：先求均值再减掉，避免 0Hz 能量泄漏污染最低频段
                    let mut dc_sum = 0.0f32;
                    for &s in ring.iter() {
                        dc_sum += s;
                    }
                    let dc_mean = dc_sum / (FFT_SIZE as f32);

                    // Copy circular ring into windowed FFT input (oldest -> newest)
                    // 按时间顺序从环形缓冲取出并加窗，虚部清零（实数输入）
                    for i in 0..FFT_SIZE {
                        let idx = (ring_pos + i) & (FFT_SIZE - 1);
                        re[i] = (ring[idx] - dc_mean) * hann[i];
                        im[i] = 0.0;
                    }
                    fft_radix2(&mut re, &mut im, &twiddles);

                    let bin_hz = (cap.sample_rate as f32) / (FFT_SIZE as f32);
                    // 5 true logarithmic bands: leftmost = deepest sub-bass, rightmost = highest treble.
                    // Pink-noise perceptual gains compensate natural -3dB/octave music roll-off so
                    // mid-range energy does not peg the bass bar and treble remains lively.
                    // 每项为 (起始Hz, 结束Hz, 粉噪补偿增益)
                    let ranges: [(f32, f32, f32); SPECTRUM_BANDS] = [
                        (20.0, 90.0, 0.52),     // 0: Sub-bass & Kick (leftmost)
                        (90.0, 260.0, 0.88),    // 1: Bass & Low-mid
                        (260.0, 850.0, 1.38),   // 2: Mid & Vocals
                        (850.0, 2800.0, 2.05),  // 3: High-mid & Presence
                        (2800.0, 11000.0, 3.10), // 4: Treble & Air (rightmost)
                    ];

                    let mut raw_bands = [0.0f32; SPECTRUM_BANDS];
                    let mut frame_max = 0.0f32;
                    // 幅度归一化系数：FFT 实数输入单边谱的等效缩放
                    let inv_norm = 1.0 / (FFT_SIZE as f32 * 0.25);
                    for (bi, &(f0, f1, gain)) in ranges.iter().enumerate() {
                        // 频段边界换算成 bin 索引，并夹在可用范围内
                        let b0 = ((f0 / bin_hz).floor() as usize).clamp(1, FFT_SIZE / 2 - 1);
                        let b1 = ((f1 / bin_hz).ceil() as usize).clamp(b0 + 1, FFT_SIZE / 2);
                        let count = (b1 - b0) as f32;
                        let mut sum_sq = 0.0f32;
                        let mut peak = 0.0f32;
                        for k in b0..b1 {
                            // 幅度谱 = sqrt(re^2 + im^2)，这里直接算能量避免多余开方
                            let mag = (re[k] * re[k] + im[k] * im[k]).sqrt() * inv_norm;
                            sum_sq += mag * mag;
                            if mag > peak {
                                peak = mag;
                            }
                        }
                        // RMS 与峰值加权：RMS 稳定、峰值保留瞬态冲击感
                        let rms = (sum_sq / count).sqrt();
                        let energy = rms * 0.65 + peak * 0.35;
                        // 0.62 次幂压缩动态范围，让弱信号也能看见
                        let val = (energy * gain).powf(0.62);
                        raw_bands[bi] = val;
                        if val > frame_max {
                            frame_max = val;
                        }
                    }

                    // Adaptive AGC peak tracker (fast rise, gentle fall)
                    // 上升快（跟得上鼓点）、回落慢（避免闪烁），并设下限防除零
                    if frame_max > peak_agc {
                        peak_agc = peak_agc * 0.62 + frame_max * 0.38;
                    } else {
                        peak_agc = (peak_agc * 0.992).max(0.06);
                    }

                    for i in 0..SPECTRUM_BANDS {
                        // 相对 AGC 峰值归一化并夹到 0..1
                        let norm = (raw_bands[i] / peak_agc).clamp(0.0, 1.0);
                        // Fast attack, silky decay
                        // 上升用大权重、下降用小权重，形成顺滑的打击感
                        if norm > smooth[i] {
                            smooth[i] = smooth[i] * 0.36 + norm * 0.64;
                        } else {
                            smooth[i] = smooth[i] * 0.78 + norm * 0.22;
                        }
                        bands_out[i].store(smooth[i].to_bits(), Ordering::Relaxed);
                    }
                } else {
                    // Silence decay
                    // 没有新音频（但会话仍在）时指数衰减，低于阈值直接归零
                    for i in 0..SPECTRUM_BANDS {
                        smooth[i] *= 0.80;
                        if smooth[i] < 0.01 {
                            smooth[i] = 0.0;
                        }
                        bands_out[i].store(smooth[i].to_bits(), Ordering::Relaxed);
                    }
                }
            }
        }

        if device_lost {
            // 设备失效（拔出/禁用/默认输出切换）：丢弃会话，短暂退避后重开
            logger::warn("AUDIO", "WASAPI audio endpoint invalidated; reopening...");
            session = None;
            for band in bands_out.iter() {
                band.store(0.0f32.to_bits(), Ordering::Relaxed);
            }
            thread::park_timeout(Duration::from_millis(250));
        } else {
            // A new spectrum sample for each ambient frame is sufficient.
            // 约 60fps 的节奏即可满足可视化，同时给 UI 线程让出 CPU
            thread::park_timeout(Duration::from_millis(16));
        }
    }

    // 退出前按序释放 COM 对象，再反初始化 COM
    drop(session);
    drop(notifications);
    unsafe {
        CoUninitialize();
    }
}

/// 原地基-2 Cooley-Tukey FFT，零分配（`re.len()` 必须为 2 的幂）。
///
/// `re`/`im` 分别为实部与虚部输入输出，`twiddles` 为预计算的旋转因子表
/// （长度至少 `n/2`，索引按 stride 取用）。
/// Zero-allocation in-place Radix-2 Cooley-Tukey FFT (`re.len()` must be power of 2).
fn fft_radix2(re: &mut [f32], im: &mut [f32], twiddles: &[(f32, f32)]) {
    let n = re.len();
    // Bit-reversal permutation
    // 位反转重排：把输入按二进制位倒序排列，之后蝶形运算无需递归
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    // 逐级倍增的蝶形运算：len 为当前合并块长度
    let mut len = 2usize;
    while len <= n {
        let half = len >> 1;
        let stride = n / len;

        let mut i = 0usize;
        while i < n {
            for k in 0..half {
                // 旋转因子按 stride 抽样，复用同一张表
                let (wi, wr) = twiddles[k * stride];
                let u_r = re[i + k];
                let u_i = im[i + k];
                // 复数乘法 v = w * x，展开为实/虚两部分
                let v_r = re[i + k + half] * wr - im[i + k + half] * wi;
                let v_i = re[i + k + half] * wi + im[i + k + half] * wr;

                // 蝶形：上支 u+v，下支 u-v
                re[i + k] = u_r + v_r;
                im[i + k] = u_i + v_i;
                re[i + k + half] = u_r - v_r;
                im[i + k + half] = u_i - v_i;
            }
            i += len;
        }
        len <<= 1;
    }
}

/// 单元测试：验证设备通知过滤逻辑与 FFT 正确性。
#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Media::Audio::{eCapture, eCommunications};

    /// 只有“渲染 + eConsole”默认设备变化才算变化，其他流/角色不应触发重开。
    #[test]
    fn only_default_playback_changes_request_reopen() {
        let changed = Arc::new(AtomicBool::new(false));
        let callback: IMMNotificationClient = DefaultOutputNotification {
            changed: Arc::clone(&changed),
            worker: thread::current(),
        }
        .into();

        unsafe {
            callback
                .OnDefaultDeviceChanged(eCapture, eConsole, PCWSTR::null())
                .unwrap();
            callback
                .OnDefaultDeviceChanged(eRender, eCommunications, PCWSTR::null())
                .unwrap();
            assert!(!changed.load(Ordering::Acquire));

            // Windows supplies a null endpoint ID when there is no default device left.
            callback
                .OnDefaultDeviceChanged(eRender, eConsole, PCWSTR::null())
                .unwrap();
            assert!(changed.swap(false, Ordering::AcqRel));
        }
    }

    /// 8 点余弦输入的 FFT 应在 bin 1 与 bin 7 出现 4.0 的能量。
    #[test]
    fn precomputed_twiddles_keep_frequency_bins_in_place() {
        let mut real = std::array::from_fn::<_, 8, _>(|i| (2.0 * PI * i as f32 / 8.0).cos());
        let mut imaginary = [0.0; 8];
        let twiddles = std::array::from_fn::<_, 4, _>(|i| (-2.0 * PI * i as f32 / 8.0).sin_cos());
        fft_radix2(&mut real, &mut imaginary, &twiddles);

        for (i, &value) in real.iter().enumerate() {
            let expected = if i == 1 || i == 7 { 4.0 } else { 0.0 };
            assert!((value - expected).abs() < 0.0001, "bin {i}: {value}");
            assert!(imaginary[i].abs() < 0.0001, "bin {i}: {}", imaginary[i]);
        }
    }
}
