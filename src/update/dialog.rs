//! 更新提示窗口（自绘的分层窗口）。
//!
//! 该窗口以状态机方式驱动一次完整的更新流程：
//! 检查更新 → 提示新版本 → 下载/安装 → 结果提示。
//! 所有耗时的网络与磁盘操作都放在后台线程执行，窗口线程每 100ms 通过
//! `WM_TIMER` 轮询一次后台进度并刷新 UI，避免阻塞消息循环。
//!
//! 窗口采用 `WS_EX_LAYERED` + `UpdateLayeredWindow` 手动合成一张 32 位
//! 位图来实现圆角与半透明边缘，因此标题、正文、按钮都是自绘的。
use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMNCRP_DISABLED, DWMWA_NCRENDERING_POLICY,
};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemServices::SS_NOPREFIX;
use windows::Win32::UI::Controls::{
    DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_NOFOCUSRECT, ODS_SELECTED,
};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows::Win32::UI::WindowsAndMessaging::*;

use super::{download, ignore, ignored_version, latest, Error, Release, Result, Transfer, VERSION};
use crate::{config::ThemeMode, gfx, logger};

/// 窗口类名，注册与创建窗口时复用，保证同一进程内只有一份窗口类。
const CLASS: PCWSTR = w!("Wacisland_UpdateDialog");
/// 窗口在 96 DPI 下的逻辑宽度（DIP），实际像素由 `Dialog::px` 按 DPI 换算。
const WIDTH: i32 = 344;
/// 窗口在 96 DPI 下的默认逻辑高度（DIP）。
const HEIGHT: i32 = 132;
/// 定时器 ID；该定时器只用来驱动状态机轮询后台任务，不承担动画职责。
const TIMER: usize = 1;
/// 第一个按钮（忽略此版本）的控件 ID，后两个按钮 ID 在此基础上递增。
const FIRST: usize = 101;
/// 第二个按钮（跳过）的控件 ID。
const SECOND: usize = 102;
/// 第三个按钮（主操作：一键更新 / 取消更新 / 返回）的控件 ID。
const THIRD: usize = 103;
/// 窗口基础样式：弹出式窗口，并在绘制子控件时裁剪，避免自绘闪烁。
const STYLE: WINDOW_STYLE = WINDOW_STYLE(WS_POPUP.0 | WS_CLIPCHILDREN.0);
/// 扩展样式：独立任务栏按钮、参与 Tab 焦点遍历、使用分层窗口以实现透明圆角。
const EX_STYLE: WINDOW_EX_STYLE =
    WINDOW_EX_STYLE(WS_EX_APPWINDOW.0 | WS_EX_CONTROLPARENT.0 | WS_EX_LAYERED.0);

// 线程局部状态：本窗口的所有操作都发生在创建它的 UI 线程上，
// 因此用 thread_local 而不是全局锁，既避免跨线程竞争也省掉同步开销。
thread_local! {
    /// 当前存活的对话框实例；`None` 表示窗口已不存在。
    static DIALOG: RefCell<Option<Dialog>> = const { RefCell::new(None) };
    /// 供 `WM_CTLCOLORSTATIC` 同步取用的静态控件着色信息。
    /// 因为该消息可能在控件重绘时任意时刻到达，无法从 `DIALOG` 的 `RefCell` 借用，
    /// 故单独缓存一份只读副本。
    static STATIC_STYLE: Cell<Option<StaticStyle>> = const { Cell::new(None) };
}

/// 更新对话窗口的状态机。
///
/// 每个变体自带本次状态所需的全部资源：后台 worker 的接收端、取消标志、
/// 下载进度等。切换状态时旧变体被整体替换，其资源随之析构释放——
/// 例如从 `Downloading` 切到 `Notice` 时，worker 的 `Receiver` 与
/// `Transfer` 一起被丢弃，不需要额外的清理代码。
enum Phase {
    /// 正在检查是否有新版本。
    Checking {
        /// 检查线程的结果接收端，收到 `Ok(Some(..))` 表示发现新版本。
        worker: Receiver<Result<Option<Release>>>,
        /// 取消标志，关闭窗口时置位，让后台线程尽早放弃网络请求。
        cancelled: Arc<AtomicBool>,
        /// 是否为用户手动触发的检查；手动检查时即使出错/已最新也要给出提示。
        manual: bool,
    },
    /// 已发现新版本，等待用户选择忽略 / 跳过 / 更新。
    /// 该变体只携带版本元数据，不含后台资源。
    Offer(Release),
    /// 正在下载并校验安装包。
    Downloading {
        /// 下载线程的结果接收端，成功时返回已准备好安装的 `Prepared`。
        worker: Receiver<Result<super::install::Prepared>>,
        /// 与 worker 共享的下载进度与取消标志。
        transfer: Arc<Transfer>,
        /// 当前下载的版本信息，用于展示标签与计算百分比。
        release: Release,
        /// 测速采样点：上次采样时间与当时的已下载字节数。
        sample: (Instant, u32),
        /// 由两次采样计算出的瞬时速度（字节/秒），用于平滑显示。
        speed: f64,
    },
    /// 结果提示状态（出错、已是最新、安装失败等）。
    Notice {
        /// 提示标题，使用 `&'static str` 是因为标题都是编译期常量。
        title: &'static str,
        /// 详细说明文本，内容可能是运行时错误信息，故需要 `String`。
        detail: String,
        /// 若存在版本信息，则可以「返回」到 `Offer` 让用户重试。
        retry: Option<Release>,
    },
}

/// 窗口配色方案，深浅两套主题的字段一一对应。
#[derive(Clone, Copy)]
struct Colors {
    /// 窗口背景色。
    background: COLORREF,
    /// 主文本色（标题与主按钮填充）。
    text: COLORREF,
    /// 次要文本色（正文、次要按钮文字）。
    secondary: COLORREF,
    /// 进度条未完成部分的轨道色。
    track: COLORREF,
    /// 次要按钮按下时的背景色。
    pressed: COLORREF,
    /// 主按钮获得焦点/被按下时的填充色。
    primary_active: COLORREF,
}

/// `WM_CTLCOLORSTATIC` 的缓存：系统会在静态控件绘制前同步询问文本与背景色，
/// 而彼时 `DIALOG` 可能正被借用，故提前把必要字段存成 `Copy` 的轻量快照。
#[derive(Clone, Copy)]
struct StaticStyle {
    /// 拥有这两个静态控件的窗口，用于过滤掉其他窗口发来的同消息。
    parent: HWND,
    /// 标题控件句柄，用来区分标题与正文（两者配色不同）。
    title: HWND,
    /// 背景画刷，作为消息返回值交给系统填充控件背景。
    background: HBRUSH,
    /// 当前配色快照。
    colors: Colors,
}

/// 把 0xRRGGBB 形式的颜色常量转换为 Windows 的 `COLORREF`（0xBBGGRR）。
fn rgb(hex: u32) -> COLORREF {
    COLORREF(((hex & 0xff0000) >> 16) | (hex & 0xff00) | ((hex & 0xff) << 16))
}

impl Colors {
    /// 按明暗主题构造一整套配色。
    fn new(dark: bool) -> Self {
        if dark {
            Self {
                background: rgb(0x18181b),
                text: rgb(0xf4f4f5),
                secondary: rgb(0xb6b6bd),
                track: rgb(0x363639),
                pressed: rgb(0x2b2b2e),
                primary_active: rgb(0xd2d2d5),
            }
        } else {
            Self {
                background: rgb(0xf8f8f9),
                text: rgb(0x18181b),
                secondary: rgb(0x54545c),
                track: rgb(0xe1e1e4),
                pressed: rgb(0xeaeaed),
                primary_active: rgb(0x424248),
            }
        }
    }
}

/// 更新对话框的宿主结构。
///
/// 持有窗口与子控件句柄、GDI 资源以及当前状态机状态；所有 GDI 资源
/// （字体、背景画刷）都在 `Drop` 中统一释放。
struct Dialog {
    /// 顶层窗口句柄。
    hwnd: HWND,
    /// 标题静态控件（自绘文本，仅用于承载文字与布局）。
    title: HWND,
    /// 正文静态控件，同时用作下载进度文本。
    detail: HWND,
    /// 三个自绘按钮，索引顺序与 `FIRST`/`SECOND`/`THIRD` 对应。
    buttons: [HWND; 3],
    /// 当前窗口的 DPI，用于 DIP→像素换算。
    dpi: u32,
    /// 逻辑高度（DIP），不同状态（如失败提示）会使用不同高度。
    height_dip: i32,
    /// 三套字体：标题、正文、按钮文字。
    fonts: [HFONT; 3],
    /// 当前配色。
    colors: Colors,
    /// 背景画刷，同时用于填充位图与静态控件底色。
    background: HBRUSH,
    /// 主题设置，系统主题变化时据此重新取色。
    theme: ThemeMode,
    /// 当前状态机状态及其携带的后台资源。
    phase: Phase,
}

/// 在后台线程执行 `work`，并把结果通过 channel 送回 UI 线程。
///
/// 泛型参数 `T: Send + 'static` 是跨线程传输结果的前提；`work` 取
/// `impl FnOnce` 是因为后台任务只会被执行一次，`Send + 'static` 保证它
/// 能安全地 move 进新线程。返回值中的 `Receiver` 交由状态机持有，
/// UI 线程用 `poll` 非阻塞地取结果。
///
/// 线程 spawn 失败时通过 `?` 直接返回错误；任务本身的结果（包括错误）
/// 则被封进 channel，因此这里的 `Result` 只表示「线程是否成功启动」。
fn launch_worker<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<Receiver<Result<T>>> {
    // 每次任务固定只发一条结果，用无界 channel 即可，不会积压。
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        // move 将 send 与 work 的所有权移入新线程：work 只能在后台执行一次，
        // 而 send 必须活到任务结束才能把结果送出。发送失败被忽略，
        // 因为那意味着接收端（对话框）已经销毁，结果本就无人接收。
        .spawn(move || {
            let _ = send.send(work());
        })?;
    Ok(receive)
}

/// 更新检查入口，可能由启动流程或用户手动「检查更新」调用。
///
/// `manual` 表示是否由用户主动触发，用于决定检查失败/无新版本时是否弹提示；
/// `anchor` 是新窗口的定位参照窗口，`theme` 决定初始配色。
///
/// 若窗口已存在则复用（仅置位 `manual` 并按需显示），不重复创建；
/// 否则创建窗口并立即启动检查任务。
pub fn check(manual: bool, anchor: HWND, theme: ThemeMode) {
    // 窗口已存在时走复用路径：若本次是手动检查，把正在进行的静默检查
    // 升级为「手动」语义并确保窗口可见，否则用户点按钮后看不到任何反馈。
    let existing = DIALOG.with(|slot| {
        let mut slot = slot.borrow_mut();
        let dialog = slot.as_mut()?;
        if manual {
            if let Phase::Checking { manual, .. } = &mut dialog.phase {
                *manual = true;
            }
            dialog.show();
        }
        Some(())
    });
    if existing.is_some() {
        return;
    }
    match Dialog::create(anchor, theme, HEIGHT) {
        Ok(mut dialog) => match dialog.begin_check(manual) {
            Ok(()) => present(dialog, manual),
            // 窗口已就绪但检查任务起不来：转为 Notice 状态把错误展示给用户，
            // 而不是静默关闭窗口，否则手动检查会像「什么都没发生」。
            Err(error) => {
                logger::warn("UPDATE", &format!("Could not start update check: {error}"));
                if manual {
                    dialog.error("无法检查更新", error, None);
                    present(dialog, true);
                }
            }
        },
        Err(error) => {
            logger::warn("UPDATE", &format!("Could not open update window: {error}"));
            if manual {
                unsafe {
                    MessageBoxW(
                        anchor,
                        &HSTRING::from(error.to_string()),
                        w!("Wacisland 更新"),
                        MB_ICONERROR,
                    );
                }
            }
        }
    }
}

/// 把新创建的对话框放进线程局部槽位并完成首次绘制。
///
/// `show` 决定是否立刻显示窗口：静默的启动检查只需在后台跑，
/// 发现新版本后再由状态机主动显示，避免启动时弹窗打扰。
fn present(dialog: Dialog, show: bool) {
    DIALOG.with(|slot| {
        let mut slot = slot.borrow_mut();
        // Option::insert 会返回新值的 &mut 引用；若槽位里已有旧对话框，
        // 旧值在此被直接丢弃，其 Drop 会顺带取消仍在运行的后台任务。
        let dialog = slot.insert(dialog);
        dialog.refresh();
        if show {
            dialog.show();
        }
    });
}

/// 以模态方式展示一条失败提示（安装阶段失败时由上层调用）。
///
/// 与 `check` 不同，这里会自己跑一个局部消息循环，直到用户关闭窗口才返回，
/// 以保证调用方在提示消失后才知道更新流程结束。
pub(super) fn show_failure(text: &str, theme: ThemeMode) {
    // 窗口创建失败时退化为系统消息框，至少让用户看到错误内容。
    let Ok(mut dialog) = Dialog::create(HWND::default(), theme, HEIGHT + 52) else {
        unsafe {
            MessageBoxW(
                None,
                &HSTRING::from(text),
                w!("Wacisland 更新"),
                MB_ICONERROR | MB_SETFOREGROUND,
            );
        }
        return;
    };
    dialog.phase = Phase::Notice {
        // 直接以 Notice 状态呈现失败信息，不启动任何后台任务。
        title: "更新未完成",
        detail: text.to_owned(),
        retry: None,
    };
    present(dialog, true);
    unsafe {
        // 局部消息循环：只要槽位里还有对话框就继续取消息；
        // 用户点击「关闭」时 `close()` 会清空槽位，循环条件随之不成立。
        let mut message = MSG::default();
        while DIALOG.with(|slot| slot.borrow().is_some())
            && GetMessageW(&mut message, None, 0, 0).0 > 0
        {
            if !translate_dialog_message(&message) {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
    }
    // 兜底清理：正常路径下窗口已由 close() 释放，这里保证异常路径也不残留。
    close();
}

/// 尝试让对话框消化一条消息（Tab 切换、回车激活按钮、Esc 取消等）。
///
/// 返回 `true` 表示消息已被窗口的对话框逻辑消费，调用方不应再
/// `TranslateMessage`/`DispatchMessage`。只有消息确实发往本窗口
/// （或其子控件）且窗口可见时才接管，避免抢走其他窗口的按键。
pub fn translate_dialog_message(message: &MSG) -> bool {
    let hwnd = DIALOG.with(|slot| slot.borrow().as_ref().map(|dialog| dialog.hwnd));
    hwnd.is_some_and(|hwnd| unsafe {
        IsWindowVisible(hwnd).as_bool()
            && (message.hwnd == hwnd || IsChild(hwnd, message.hwnd).as_bool())
            && IsDialogMessageW(hwnd, message).as_bool()
    })
}

/// 关闭并销毁对话框（幂等：槽位为空时什么也不做）。
///
/// 取出 `Dialog` 后立即 `drop`，触发 `Drop` 中取消后台任务、销毁窗口
/// 与释放 GDI 资源的逻辑。
pub fn close() {
    let dialog = DIALOG.with(|slot| slot.borrow_mut().take());
    // 显式 drop 让释放时机清晰：必须在 borrow_mut 结束后进行，
    // 否则 Drop 中回调 UI 相关操作会与 RefCell 借用冲突。
    drop(dialog);
}

/// 对话框的创建、布局、绘制与状态机驱动。
impl Dialog {
    /// 创建窗口与全部子控件，并完成初始主题、尺寸与 DPI 适配。
    ///
    /// `anchor` 为 `HWND::default()` 时改为跟随前台窗口所属的显示器；
    /// `height_dip` 允许不同状态使用不同高度（如失败提示更高）。
    fn create(anchor: HWND, theme: ThemeMode, height_dip: i32) -> Result<Self> {
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class = WNDCLASSW {
                hInstance: instance.into(),
                lpszClassName: CLASS,
                lpfnWndProc: Some(wndproc),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                hIcon: LoadIconW(instance, PCWSTR(1 as _)).unwrap_or_default(),
                ..Default::default()
            };
            RegisterClassW(&class);
            // 未指定锚点窗口时退回当前前台窗口，再由它推导出所在显示器的工作区，
            // 保证弹窗出现在用户正在看的那块屏幕上。
            let anchor = if anchor.0.is_null() {
                GetForegroundWindow()
            } else {
                anchor
            };
            let monitor = MonitorFromWindow(anchor, MONITOR_DEFAULTTOPRIMARY);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let _ = GetMonitorInfoW(monitor, &mut info);
            let work = info.rcWork;
            let hwnd = CreateWindowExW(
                EX_STYLE,
                CLASS,
                w!("Wacisland 更新"),
                STYLE,
                work.left + 16,
                work.top + 16,
                WIDTH,
                height_dip,
                None,
                None,
                instance,
                None,
            )?;
            let dpi = GetDpiForWindow(hwnd).max(96);
            let colors = Colors::new(is_dark(theme));

            // Keep the HWND owned by Dialog before creating child controls.
            let mut dialog = Self {
                hwnd,
                title: HWND::default(),
                detail: HWND::default(),
                buttons: [HWND::default(); 3],
                dpi,
                height_dip,
                fonts: [HFONT::default(); 3],
                colors,
                background: CreateSolidBrush(colors.background),
                theme,
                phase: Phase::Notice {
                    title: "",
                    detail: String::new(),
                    retry: None,
                },
            };
            // 关闭非客户区渲染：窗口边框与标题栏全部不画，
            // 视觉外观完全由 render_surface 合成的位图决定。
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_NCRENDERING_POLICY,
                std::ptr::from_ref(&DWMNCRP_DISABLED).cast(),
                size_of_val(&DWMNCRP_DISABLED) as u32,
            );
            dialog.title =
                dialog.control(w!("STATIC"), WS_VISIBLE | WINDOW_STYLE(SS_NOPREFIX.0), 0)?;
            dialog.detail =
                dialog.control(w!("STATIC"), WS_VISIBLE | WINDOW_STYLE(SS_NOPREFIX.0), 0)?;
            for index in 0..dialog.buttons.len() {
                dialog.buttons[index] = dialog.control(
                    w!("BUTTON"),
                    WS_TABSTOP | WINDOW_STYLE(BS_OWNERDRAW as u32),
                    FIRST + index,
                )?;
            }
            dialog.apply_theme();
            let (width, height) = dialog.size();
            // 创建时定位在显示器工作区中心，之后仅在 DPI 变化时重新摆位。
            let _ = SetWindowPos(
                hwnd,
                None,
                work.left + (work.right - work.left - width) / 2,
                work.top + (work.bottom - work.top - height) / 2,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            dialog.update_fonts();
            Ok(dialog)
        }
    }

    /// 启动后台版本检查，并把状态切到 `Phase::Checking`。
    ///
    /// 校验流程依赖窗口定时器来轮询结果，因此同时启动 100ms 定时器；
    /// 任何一步失败都保持窗口中原有状态并把错误返回给调用方。
    fn begin_check(&mut self, manual: bool) -> Result<()> {
        // 取消标志由 UI 线程与后台线程共享：窗口关闭时置位，
        // 检查线程在耗时请求之间看到它就能提前返回，不必等网络超时。
        let cancelled = Arc::new(AtomicBool::new(false));
        // clone 一份 Arc 交给闭包，闭包被 move 进新线程后仍能读写同一个标志。
        let worker = launch_worker("update-check", {
            let cancelled = cancelled.clone();
            move || latest(&cancelled)
        })?;
        // 定时器是状态机的驱动源；若创建失败就无法轮询结果，
        // 只能先置位取消标志让后台任务收手，再把错误抛给调用方。
        if unsafe { SetTimer(self.hwnd, TIMER, 100, None) } == 0 {
            cancelled.store(true, Ordering::Relaxed);
            return Err(windows::core::Error::from_win32().into());
        }
        self.phase = Phase::Checking {
            worker,
            cancelled,
            manual,
        };
        Ok(())
    }

    /// 以本窗口为父创建子控件。
    ///
    /// `id` 被塞进 `HMENU` 参数，Windows 借此把按钮点击的 `WM_COMMAND`
    /// 与创建时的控件 ID 关联起来；位置尺寸稍后由 `layout` 统一设置。
    unsafe fn control(&self, class: PCWSTR, style: WINDOW_STYLE, id: usize) -> Result<HWND> {
        Ok(CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            None,
            WS_CHILD | style,
            0,
            0,
            0,
            0,
            self.hwnd,
            HMENU(id as _),
            GetModuleHandleW(None)?,
            None,
        )?)
    }

    /// 把 DIP 单位换算成当前 DPI 下的像素值（四舍五入）。
    fn px(&self, dip: i32) -> i32 {
        (dip * self.dpi as i32 + 48) / 96
    }

    /// 返回窗口的像素尺寸，由逻辑尺寸按当前 DPI 换算得到。
    fn size(&self) -> (i32, i32) {
        (self.px(WIDTH), self.px(self.height_dip))
    }

    /// 按当前 DPI 重建三套字体，并把前两套应用到标题与正文控件。
    ///
    /// 旧字体在替换后立即删除，避免 DPI 切换反复调整时泄漏 GDI 对象。
    fn update_fonts(&mut self) {
        let face = HSTRING::from("Microsoft YaHei UI");
        // 顺序固定为：标题（半粗）、正文（常规）、按钮（中等）。
        for (index, (height, weight)) in [(23, FW_SEMIBOLD), (13, FW_NORMAL), (13, FW_MEDIUM)]
            .into_iter()
            .enumerate()
        {
            unsafe {
                let font = CreateFontW(
                    -self.px(height),
                    0,
                    0,
                    0,
                    weight.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.0 as u32,
                    OUT_DEFAULT_PRECIS.0 as u32,
                    CLIP_DEFAULT_PRECIS.0 as u32,
                    CLEARTYPE_QUALITY.0 as u32,
                    0,
                    &face,
                );
                // 先换入新字体再取出旧值，最后统一删除，避免句柄泄漏或悬空。
                let old = std::mem::replace(&mut self.fonts[index], font);
                if index == 0 || index == 1 {
                    let field = if index == 0 { self.title } else { self.detail };
                    SendMessageW(field, WM_SETFONT, WPARAM(font.0 as _), LPARAM(1));
                }
                if !old.0.is_null() {
                    let _ = DeleteObject(old);
                }
            }
        }
    }

    /// 依据当前主题重新取色、重建背景画刷并刷新缓存，随后整体重绘。
    ///
    /// 系统主题或 `WM_SETTINGCHANGE` 触发时调用；旧画刷必须先删除，
    /// 但要在新画刷创建之后，避免中间出现空句柄。
    fn apply_theme(&mut self) {
        unsafe {
            self.colors = Colors::new(is_dark(self.theme));
            let _ = DeleteObject(self.background);
            self.background = CreateSolidBrush(self.colors.background);
            // 更新静态控件着色缓存：WM_CTLCOLORSTATIC 会在重绘时立刻用到它。
            STATIC_STYLE.set(Some(StaticStyle {
                parent: self.hwnd,
                title: self.title,
                background: self.background,
                colors: self.colors,
            }));
            let _ = InvalidateRect(self.hwnd, None, true);
            for control in [self.title, self.detail].into_iter().chain(self.buttons) {
                let _ = InvalidateRect(control, None, true);
            }
        }
    }

    /// 用 DIP 坐标摆放子控件，内部统一换算为像素。
    fn place(&self, control: HWND, x: i32, y: i32, width: i32, height: i32) {
        unsafe {
            let _ = MoveWindow(
                control,
                self.px(x),
                self.px(y),
                self.px(width),
                self.px(height),
                true,
            );
        }
    }

    /// 依据当前状态重新摆放标题、正文与三个按钮。
    ///
    /// 下载态需要给进度条留出空间，正文高度被压缩；其余状态则占满剩余高度。
    fn layout(&self) {
        self.place(self.title, 20, 14, WIDTH - 40, 33);
        let detail_height = if matches!(self.phase, Phase::Downloading { .. }) {
            22
        } else {
            self.height_dip - 91
        };
        self.place(self.detail, 20, 49, WIDTH - 40, detail_height);
        for (index, button) in self.buttons.into_iter().enumerate() {
            self.place(
                button,
                [12, 168, 232][index],
                self.height_dip - 42,
                [94, 56, 92][index],
                30,
            );
        }
    }

    /// 把当前状态映射为界面文案，并同步按钮的可见性与焦点。
    ///
    /// 三个按钮位置固定，不同状态只改变标签与是否显示，
    /// 因此用空字符串表示「该槽位在本状态下不可用」。
    fn refresh(&self) {
        // 每个状态折算成四元组：标题、正文、三个按钮标签、初始焦点索引。
        let (title, detail, labels, focus) = match &self.phase {
            Phase::Checking { .. } => (
                "正在检查更新".to_owned(),
                String::new(),
                ["", "", "取消"],
                2,
            ),
            Phase::Offer(release) => (
                format!(
                    "v{}.{}.{}",
                    release.version[0], release.version[1], release.version[2]
                ),
                release.published.clone(),
                ["忽略此版本", "跳过", "一键更新"],
                1,
            ),
            Phase::Downloading { release, .. } => (
                format!("正在下载 {}", release.tag),
                "0%    ·    0 KB/s".to_owned(),
                ["", "", "取消更新"],
                2,
            ),
            Phase::Notice {
                title,
                detail,
                retry,
            } => (
                (*title).to_owned(),
                detail.clone(),
                [
                    "",
                    if retry.is_some() { "关闭" } else { "" },
                    if retry.is_some() { "返回" } else { "关闭" },
                ],
                2,
            ),
        };
        self.layout();
        unsafe {
            let _ = SetWindowTextW(self.title, &HSTRING::from(title));
            let _ = SetWindowTextW(self.detail, &HSTRING::from(detail));
            // 空标签的按钮直接隐藏：保留控件但不可见，布局与 ID 保持不变。
            for (index, label) in labels.into_iter().enumerate() {
                let button = self.buttons[index];
                let _ = SetWindowTextW(button, &HSTRING::from(label));
                let _ = EnableWindow(button, true);
                let _ = ShowWindow(button, if label.is_empty() { SW_HIDE } else { SW_SHOWNA });
                let _ = InvalidateRect(button, None, true);
            }
            self.focus(focus);
            let _ = InvalidateRect(self.hwnd, None, true);
        }
    }

    /// 把键盘焦点交给指定按钮；窗口不可见时不做任何事，
    /// 因为对不可见窗口调用 `SetFocus` 会失败并可能抢走其他窗口焦点。
    fn focus(&self, index: usize) {
        unsafe {
            if IsWindowVisible(self.hwnd).as_bool() {
                let _ = SetFocus(self.buttons[index]);
            }
        }
    }

    /// 显示并置前窗口；无法抢到前台时退化为任务栏闪烁提醒。
    ///
    /// 焦点默认落在主操作按钮上，`Offer` 状态下则为「跳过」，
    /// 让用户按回车不会误触发下载。
    fn show(&self) {
        unsafe {
            let _ = ShowWindow(self.hwnd, SW_RESTORE);
            if SetForegroundWindow(self.hwnd).as_bool() {
                self.focus(if matches!(self.phase, Phase::Offer(_)) {
                    1
                } else {
                    2
                });
            } else {
                let _ = FlashWindow(self.hwnd, true);
            }
            self.render_surface();
        }
    }

    /// 判断当前状态是否允许用户直接关闭窗口。
    ///
    /// 「有可用新版本」与「正在下载」两个阶段不允许直接关闭：
    /// 前者需要用户明确选择，后者关闭会中断下载且没有确认步骤。
    fn can_close(&self) -> bool {
        !matches!(self.phase, Phase::Offer(_) | Phase::Downloading { .. })
    }

    /// 处理按钮点击（`WM_COMMAND` 或 `IDCANCEL`）。
    ///
    /// `id` 为控件 ID；返回 `true` 表示请求关闭窗口。
    /// 状态与方法行为强耦合，因此用 `(状态, 控件)` 的组合做模式匹配，
    /// 不匹配的组合默认什么也不做并返回 `false`。
    fn command(&mut self, id: usize) -> bool {
        match (&self.phase, id) {
            // 忽略此版本：写入忽略记录；失败则转入 Notice 并保留版本信息以便重试。
            (Phase::Offer(release), FIRST) => {
                if let Err(error) = ignore(release) {
                    self.error("无法忽略此版本", error, Some(release.clone()));
                } else {
                    return true;
                }
            }
            // 跳过：直接关闭窗口，不记录任何状态，下次启动仍会再次提示。
            (Phase::Offer(_), SECOND) => return true,
            // 一键更新：创建共享进度对象并启动下载线程；
            // 线程启动成功就切到 Downloading 并启动定时器，否则按错误处理。
            (Phase::Offer(release), THIRD) => {
                let release = release.clone();
                let transfer = Arc::new(Transfer::default());
                // transfer 由 UI 线程与下载线程共享：后台写入已下载字节数，
                // 前台只读它来绘制进度条与速度；clone 一份给闭包持有。
                let worker = launch_worker("update-download", {
                    let transfer = transfer.clone();
                    let release = release.clone();
                    move || download(&release, &transfer)
                });
                match worker {
                    Ok(worker) => {
                        // 订阅成功：把新状态装进 self.phase，旧状态（Offer）随即被丢弃。
                        self.phase = Phase::Downloading {
                            worker,
                            transfer,
                            release,
                            sample: (Instant::now(), 0),
                            speed: 0.0,
                        };
                        // 重新启动定时器（检查阶段结束时已 KillTimer），开始轮询下载进度。
                        unsafe {
                            SetTimer(self.hwnd, TIMER, 100, None);
                        }
                        self.refresh();
                    }
                    Err(error) => self.error("无法下载更新", error, Some(release)),
                }
            }
            (Phase::Downloading { transfer, .. }, THIRD) => {
                // 只置位取消标志并禁用按钮：真正的清理（删除临时文件等）
                // 要等下载线程返回后，由 tick 里的 Cancelled 分支统一处理。
                transfer.cancel.store(true, Ordering::Relaxed);
                unsafe {
                    let _ = SetWindowTextW(self.detail, w!("正在取消…"));
                    let _ = EnableWindow(self.buttons[2], false);
                }
            }
            (
                Phase::Notice {
                    retry: Some(release),
                    ..
                },
                THIRD,
            ) => {
                // 携带版本信息时，「返回」重新回到 Offer，让用户再选一次。
                self.phase = Phase::Offer(release.clone());
                self.refresh();
            }
            // 这些组合允许直接关闭：纯提示态两个按钮都是关闭，
            // 检查态只有「取消」可以退出（此时后台线程由 Drop 负责取消）。
            (Phase::Notice { .. }, SECOND | THIRD) | (Phase::Checking { .. }, THIRD) => {
                return true
            }
            // 其余组合（例如检查态点被隐藏的按钮）不做响应，窗口保持打开。
            _ => {}
        }
        false
    }

    /// 记录一条警告并把界面切到 `Phase::Notice` 错误提示。
    ///
    /// `retry` 为 `Some` 时保留版本信息，提示界面会多出「返回」按钮，
    /// 用户可回到 `Offer` 状态重新决定。
    fn error(&mut self, title: &'static str, error: Error, retry: Option<Release>) {
        logger::warn("UPDATE", &format!("{title}: {error:?}"));
        self.phase = Phase::Notice {
            title,
            detail: error.to_string(),
            retry,
        };
        self.refresh();
    }

    /// 定时器回调：每帧推进一次状态机，把后台进度映射成界面。
    ///
    /// 返回 `true` 表示希望关闭窗口。这里只做非阻塞轮询，
    /// 没有新结果就应立即返回，绝不能阻塞消息循环。
    fn tick(&mut self) -> bool {
        // 用 &mut 借用 phase，直接原地更新进度字段（如速度采样、阶段切换）。
        match &mut self.phase {
            Phase::Checking { worker, manual, .. } => {
                // 先复制出 manual：后面要整体改写 self.phase，不能再借用它的字段。
                let manual = *manual;
                // 非阻塞取结果；任务尚未完成时直接返回，等下一次定时器再来。
                let Some(result) = poll(worker) else {
                    return false;
                };
                // 结果已到达，停掉定时器，避免继续空转轮询。
                unsafe {
                    let _ = KillTimer(self.hwnd, TIMER);
                }
                match result {
                    // 发现新版本；静默检查时若该版本已被用户忽略则保持沉默。
                    Ok(Some(release)) if manual || ignored_version() != Some(release.version) => {
                        logger::info("UPDATE", &format!("New release {}", release.tag));
                        self.phase = Phase::Offer(release);
                        self.refresh();
                        self.show();
                    }
                    Ok(_) if manual => {
                        // 手动检查且没有更新：明确反馈「已是最新」，否则用户会以为按钮失灵。
                        self.phase = Phase::Notice {
                            title: "已是最新版本",
                            detail: format!("当前版本 v{VERSION}"),
                            retry: None,
                        };
                        self.refresh();
                    }
                    // 静默检查无更新：直接关窗，启动过程不该弹出任何提示。
                    Ok(_) => return true,
                    // 手动检查失败要告诉用户；静默失败仅记日志后静默退出。
                    Err(error) if manual => self.error("无法检查更新", error, None),
                    Err(error) => {
                        logger::warn("UPDATE", &format!("Startup check failed: {error:?}"));
                        return true;
                    }
                }
            }
            Phase::Downloading {
                worker,
                transfer,
                release,
                sample,
                speed,
            } => {
                // 先快照取消标志：用户可能在上一次 tick 之后点了「取消更新」。
                let cancelled = transfer.cancel.load(Ordering::Relaxed);
                // 下载线程恰好在这一帧结束：成功、失败或响应取消都会走到这里。
                if let Some(result) = poll(worker) {
                    unsafe {
                        let _ = KillTimer(self.hwnd, TIMER);
                    }
                    // 已被用户取消：结果没有意义，直接关窗。
                    if cancelled {
                        return true;
                    }
                    let release = release.clone();
                    // commit 负责替换文件并重启应用；成功则退出本进程的消息循环。
                    match result.and_then(|prepared| prepared.commit()) {
                        Ok(()) => {
                            // 提交成功：退出消息循环，进程结束后由安装流程接管。
                            logger::info("UPDATE", &format!("Installing {}", release.tag));
                            unsafe {
                                PostQuitMessage(0);
                            }
                            return true;
                        }
                        // 下载在提交前被取消，属于预期分支，按正常关闭处理。
                        Err(Error::Cancelled) => return true,
                        Err(error) => self.error("更新未完成", error, Some(release)),
                    }
                } else if !cancelled {
                    // 任务仍在进行：把后台写入的已下载字节数映射成进度文本。
                    // 速度用「采样间隔内新增字节数 / 间隔」估算，避免每帧抖动：
                    // 只有距上次采样超过 400ms 才更新一次速度与采样点。
                    let bytes = transfer.downloaded.load(Ordering::Relaxed);
                    let elapsed = sample.0.elapsed();
                    if elapsed >= Duration::from_millis(400) {
                        // 用字节差除以时间差得到瞬时速度，然后重置采样点，
                        // 这样速度显示会在 400ms 窗口内平滑变化而不剧烈跳动。
                        *speed = (bytes - sample.1) as f64 / elapsed.as_secs_f64();
                        *sample = (Instant::now(), bytes);
                    }
                    // 分母用发布信息中的文件大小，并 clamp 到 100：
                    // 服务器多报字节或压缩传输都不至于显示出超过 100%。
                    let percent = (100 * bytes as u64 / release.size as u64).min(100);
                    let speed = if *speed >= 1024.0 * 1024.0 {
                        format!("{:.1} MB/s", *speed / (1024.0 * 1024.0))
                    } else {
                        format!("{:.0} KB/s", *speed / 1024.0)
                    };
                    let label = if percent == 100 {
                        "100%    ·    正在验证并准备更新".to_owned()
                    } else {
                        format!("{percent}%    ·    {speed}")
                    };
                    unsafe {
                        let _ = SetWindowTextW(self.detail, &HSTRING::from(label));
                        let _ = InvalidateRect(self.hwnd, None, false);
                    }
                }
            }
            // Offer / Notice 没有后台任务，定时器一来直接忽略即可。
            _ => {}
        }
        false
    }

    /// 处理 `WM_PAINT`：先满足系统的绘制请求，再走一次完整合成。
    ///
    /// 由于窗口是分层窗口，真正的像素来自 `render_surface`，
    /// 这里的 `BeginPaint`/`EndPaint` 主要用于清除重绘区域标记。
    unsafe fn paint(&self) {
        let mut paint = PAINTSTRUCT::default();
        BeginPaint(self.hwnd, &mut paint);
        let _ = EndPaint(self.hwnd, &paint);
        self.render_surface();
    }

    /// 把整个界面绘制到一张 32 位 DIB 上，再上传给 `UpdateLayeredWindow`。
    ///
    /// 这样窗口不需要处理子控件与父窗口的绘制顺序，圆角与半透明边缘
    /// 也能通过 alpha 通道一次性完成，不会出现灰色直角背景。
    unsafe fn render_surface(&self) {
        let (width, height) = self.size();
        // 内存 DC + 32 位 DIB：所有绘制都写在一块位图里，最后整体上传。
        let dc = CreateCompatibleDC(None);
        if dc.0.is_null() {
            return;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                // 高度取负值表示自上而下的位图：内存中第一行对应屏幕最上一行，
                // 后续逐像素处理 alpha 时下标可直接按 y * width + x 推算。
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(bitmap) = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return;
        };
        let previous = SelectObject(dc, bitmap);
        let bounds = RECT {
            right: width,
            bottom: height,
            ..Default::default()
        };
        FillRect(dc, &bounds, self.background);
        // 下载态额外叠一条进度条：先铺整条轨道，再按已下载比例填充前景。
        if let Phase::Downloading {
            transfer, release, ..
        } = &self.phase
        {
            let x = self.px(20);
            let width = self.px(WIDTH - 40);
            let y = self.px(76);
            let height = self.px(4);
            let filled = (transfer.downloaded.load(Ordering::Relaxed) as i64 * width as i64
                / release.size as i64) as i32;
            // 圆角矩形由 fill_color 实现：先填实心再修补四角像素。填充宽度按比例计算，
            // 用 i64 中间量避免大文件字节数乘以像素宽度时溢出。
            fill_color(
                dc,
                RECT {
                    left: x,
                    right: x + width,
                    top: y,
                    bottom: y + height,
                },
                self.colors.track,
                self.colors.background,
                height as f32 / 2.0,
            );
            if filled > 0 {
                fill_color(
                    dc,
                    RECT {
                        left: x,
                        right: x + filled,
                        top: y,
                        bottom: y + height,
                    },
                    self.colors.text,
                    self.colors.track,
                    height as f32 / 2.0,
                );
            }
        }
        // 标题与正文直接画到同一张位图上（子控件本身不可见），
        // 因此不存在子窗口重绘与分层窗口合成的时序问题。
        for (index, control) in [self.title, self.detail].into_iter().enumerate() {
            let mut rect = self.control_rect(control);
            let mut text = [0u16; 512];
            let len = GetWindowTextW(control, &mut text).max(0) as usize;
            let old = SelectObject(dc, self.fonts[index]);
            SetTextColor(
                dc,
                if index == 0 {
                    self.colors.text
                } else {
                    self.colors.secondary
                },
            );
            SetBkMode(dc, TRANSPARENT);
            DrawTextW(dc, &mut text[..len], &mut rect, DT_NOPREFIX | DT_WORDBREAK);
            SelectObject(dc, old);
        }
        // 按钮是 owner-draw 控件：手动查状态并构造 DRAWITEMSTRUCT，
        // 复用与 WM_DRAWITEM 相同的 draw_button，保证两条路径外观一致。
        for (index, control) in self.buttons.into_iter().enumerate() {
            if IsWindowVisible(control).as_bool() {
                let state = SendMessageW(control, BM_GETSTATE, WPARAM(0), LPARAM(0)).0 as u32;
                let mut item = DRAWITEMSTRUCT {
                    CtlID: (FIRST + index) as u32,
                    hwndItem: control,
                    hDC: dc,
                    rcItem: self.control_rect(control),
                    ..Default::default()
                };
                if state & 4 != 0 {
                    item.itemState.0 |= ODS_SELECTED.0;
                }
                if state & 8 != 0 {
                    item.itemState.0 |= ODS_FOCUS.0;
                }
                if !windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(control).as_bool()
                {
                    item.itemState.0 |= ODS_DISABLED.0;
                }
                self.draw_button(&item);
            }
        }
        // 先把 GDI 指令真正刷入位图，再逐像素改写 alpha，
        // 否则读到的是尚未落盘的旧像素，圆角会算错。
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts_mut(bits.cast::<u32>(), (width * height) as usize);
        let radius = self.px(6) as f32;
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let x = index as i32 % width;
            let y = index as i32 / width;
            // coverage 返回该点到圆角外轮廓的覆盖度（0..=255），
            // 写成 alpha 后四角外部完全透明，边缘呈抗锯齿过渡。
            let alpha = coverage(bounds, x, y, radius);
            let color = *pixel & 0x00ffffff;
            *pixel = (alpha << 24) | mix_rgb(color, 0, alpha);
        }
        let size = SIZE {
            cx: width,
            cy: height,
        };
        let origin = POINT::default();
        // 分层窗口要求颜色通道按 alpha 预乘（AC_SRC_ALPHA），
        // 否则半透明边缘会发白、出现暗边。
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
            BlendFlags: 0,
        };
        let _ = UpdateLayeredWindow(
            self.hwnd,
            None,
            None,
            Some(&size),
            dc,
            Some(&origin),
            COLORREF(0),
            Some(&blend),
            ULW_ALPHA,
        );
        // 恢复 DC 原来的位图，再释放位图与 DC，避免句柄泄漏。
        SelectObject(dc, previous);
        let _ = DeleteObject(bitmap);
        let _ = DeleteDC(dc);
    }

    /// 取控件在父窗口客户区坐标系下的矩形。
    ///
    /// `GetWindowRect` 返回屏幕坐标，需要用 `MapWindowPoints` 换算；
    /// 把 `RECT` 当作两个 `POINT` 传入即可完成左上/右下角同时转换。
    unsafe fn control_rect(&self, control: HWND) -> RECT {
        let mut rect = RECT::default();
        let _ = GetWindowRect(control, &mut rect);
        MapWindowPoints(
            HWND::default(),
            self.hwnd,
            std::slice::from_raw_parts_mut((&mut rect as *mut RECT).cast::<POINT>(), 2),
        );
        rect
    }

    /// 按 owner-draw 的 `DRAWITEMSTRUCT` 绘制单个按钮。
    ///
    /// 第三个按钮（`THIRD`）是主操作，使用实心填充；其余为次要按钮，
    /// 平时无底色，只在按下时显示底色。三种状态（不可用 / 主 / 次要）
    /// 各自决定填充色与文字色。
    unsafe fn draw_button(&self, item: &DRAWITEMSTRUCT) {
        let dc = item.hDC;
        let mut rect = item.rcItem;
        // 主按钮以控件 ID 判定，避免再加一份状态字段。
        let primary = item.CtlID as usize == THIRD;
        let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
        // 只有「获得焦点且未要求隐藏焦点框」才算聚焦，
        // 这样按下按钮时不会因为焦点与按下同时成立而重复高亮。
        let focused = item.itemState.0 & (ODS_FOCUS.0 | ODS_NOFOCUSRECT.0) == ODS_FOCUS.0;
        let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
        // (填充色, 文字色)：主按钮用实心填充+反色文字，
        // 次要按钮默认透明，仅在按下时给一层浅底色。
        let (fill, ink) = if primary && disabled {
            (Some(self.colors.track), self.colors.secondary)
        } else if primary {
            let fill = if pressed || focused {
                self.colors.primary_active
            } else {
                self.colors.text
            };
            (Some(fill), self.colors.background)
        } else {
            let ink = if focused || pressed {
                self.colors.text
            } else {
                self.colors.secondary
            };
            (pressed.then_some(self.colors.pressed), ink)
        };
        FillRect(dc, &rect, self.background);
        if let Some(fill) = fill {
            fill_color(dc, rect, fill, self.colors.background, self.px(5) as f32);
        }
        let mut text = [0u16; 32];
        let chars = GetWindowTextW(item.hwndItem, &mut text).max(0) as usize;
        let old_font = SelectObject(dc, self.fonts[2]);
        SetTextColor(dc, ink);
        SetBkMode(dc, TRANSPARENT);
        DrawTextW(
            dc,
            &mut text[..chars],
            &mut rect,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
        );
        SelectObject(dc, old_font);
    }
}

/// 非阻塞地取一次后台任务结果。
///
/// 返回 `None` 表示任务仍在运行，调用方应稍后再试；
/// channel 断开说明后台线程已经结束却没有发送结果（通常是 panic），
/// 此时合成一个错误返回，让状态机走失败分支而不是永远停在等待界面。
fn poll<T>(worker: &Receiver<Result<T>>) -> Option<Result<T>> {
    match worker.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(Error::Message("更新任务已中断，请重试。"))),
    }
}

/// 析构时取消后台任务并释放窗口与 GDI 资源。
///
/// 这是保证「窗口关闭后线程不再继续跑」的关键：`Drop` 会把状态机里的
/// 取消标志置位，后台线程在下一个检查点自行结束；随后销毁窗口、
/// 清除静态控件缓存并删除字体与画刷。由于 `Phase` 在此之后才被丢弃，
/// 必须先读标志再清理窗口。
impl Drop for Dialog {
    fn drop(&mut self) {
        // 先置位取消标志：无论检查还是下载，后台线程都共享同一个 AtomicBool，
        // 置位后它会在下一个检查点退出，不必等网络请求自然结束。
        match &self.phase {
            Phase::Checking { cancelled, .. } => cancelled.store(true, Ordering::Relaxed),
            Phase::Downloading { transfer, .. } => transfer.cancel.store(true, Ordering::Relaxed),
            _ => {}
        }
        unsafe {
            // 销毁窗口会一并销毁子控件，但字体与画刷并非窗口所有，
            // 必须在这里手动删除，否则重复开关窗口会累积 GDI 句柄。
            let _ = DestroyWindow(self.hwnd);
            STATIC_STYLE.set(None);
            for font in self.fonts {
                if !font.0.is_null() {
                    let _ = DeleteObject(font);
                }
            }
            let _ = DeleteObject(self.background);
        }
    }
}

/// 解析主题配置：`Auto` 时询问系统当前是否使用深色模式。
fn is_dark(theme: ThemeMode) -> bool {
    match theme {
        ThemeMode::Auto => gfx::system_uses_dark_theme(),
        ThemeMode::Dark => true,
        ThemeMode::Light => false,
    }
}

/// 计算像素被圆角矩形覆盖的比例，返回 0..=255。
///
/// 只在四角附近返回值小于 255，其余区域返回 255（完全不透明），
/// 返回值用作 alpha 通道即可得到抗锯齿的圆角。
fn coverage(rect: RECT, x: i32, y: i32, radius: f32) -> u32 {
    let x = ((x - rect.left).min(rect.right - x - 1) as f32 + 0.5 - radius).min(0.0);
    let y = ((y - rect.top).min(rect.bottom - y - 1) as f32 + 0.5 - radius).min(0.0);
    if x == 0.0 || y == 0.0 {
        return 255;
    }
    ((radius + 0.5 - (x * x + y * y).sqrt()).clamp(0.0, 1.0) * 255.0).round() as u32
}

/// 按 alpha（0..=255）混合前景色与背景色，做四舍五入后返回 RGB。
///
/// `color`/`background` 都是 0x00RRGGBB 形式，逐通道处理，
/// 因为 DIB 是 32 位 ARGB 且 GDI 已按 BGR 排布，这里只关心低 24 位。
fn mix_rgb(color: u32, background: u32, alpha: u32) -> u32 {
    let mix = |shift: u32| {
        let front = (color >> shift) & 255u32;
        let back = (background >> shift) & 255u32;
        ((front * alpha + back * (255 - alpha) + 127u32) / 255u32) << shift
    };
    mix(0) | mix(8) | mix(16)
}

/// 绘制一个圆角矩形。
///
/// 先用 `FillRect` 整块填实（成本低），再只对左右两条角落竖带逐像素
/// 用 `SetPixelV` 写入混合后的颜色，兼顾速度与抗锯齿效果。
unsafe fn fill_color(dc: HDC, rect: RECT, color: COLORREF, background: COLORREF, radius: f32) {
    let brush = CreateSolidBrush(color);
    FillRect(dc, &rect, brush);
    let _ = DeleteObject(brush);
    // 半径不能超过半宽，否则圆角会重叠成奇怪的形状（细进度条时尤甚）。
    let radius = radius.min((rect.right - rect.left) as f32 / 2.0);
    let corner = radius.ceil() as i32;
    for y in rect.top..rect.bottom {
        // 只需处理左右各一条宽为 corner 的竖带，中间区域已经是不透明的实心。
        for x in (rect.left..rect.left + corner).chain(rect.right - corner..rect.right) {
            let alpha = coverage(rect, x, y, radius);
            if alpha != 255 {
                let _ = SetPixelV(dc, x, y, COLORREF(mix_rgb(color.0, background.0, alpha)));
            }
        }
    }
}

// 纯函数级测试：不创建窗口，直接验证圆角覆盖度与颜色混合的计算结果。
#[cfg(test)]
mod tests {
    use super::*;

    /// 不同缩放比下，圆角区域应同时出现全透明、全不透明与半覆盖像素，
    /// 且左上与右下对称点的覆盖度一致。
    #[test]
    fn rounded_corners_have_transparent_opaque_and_partially_covered_pixels() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let radius = 6.0 * scale;
            let bounds = RECT {
                right: 344,
                bottom: 132,
                ..Default::default()
            };
            assert_eq!(coverage(bounds, 0, 0, radius), 0);
            assert_eq!(coverage(bounds, 172, 0, radius), 255);
            assert!((0..radius.ceil() as i32)
                .any(|x| (1..255).contains(&coverage(bounds, x, 0, radius))));
            assert_eq!(
                coverage(bounds, 2, 1, radius),
                coverage(bounds, 341, 130, radius)
            );
        }
        assert_eq!(mix_rgb(0x00ffffff, 0, 128), 0x00808080);
    }
}

/// 窗口过程：把消息分发给当前对话框，并处理无法归入状态机的窗口级消息。
///
/// 该函数先从 `DIALOG` 中取出与 `hwnd` 匹配的对话框（`try_borrow_mut`
/// 允许在消息重入时安全放弃），返回 `LRESULT`；未处理的消息交给系统默认过程。
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Native statics also ask for colors synchronously while their text or size is changing.
    if msg == WM_CTLCOLORSTATIC {
        if let Some(style) = STATIC_STYLE.get().filter(|style| style.parent == hwnd) {
            let dc = HDC(wparam.0 as _);
            let color = if HWND(lparam.0 as _) == style.title {
                style.colors.text
            } else {
                style.colors.secondary
            };
            SetTextColor(dc, color);
            SetBkColor(dc, style.colors.background);
            SetBkMode(dc, OPAQUE);
            return LRESULT(style.background.0 as _);
        }
    }
    let mut dismiss = false;
    // 用独立变量记录「是否需要关闭窗口」：必须等 `DIALOG.with` 的借用结束后
    // 才能真正 drop 对话框，否则会在借用期间重入 RefCell。
    let handled = DIALOG.with(|slot| {
        let mut slot = slot.try_borrow_mut().ok()?;
        let dialog = slot.as_mut().filter(|dialog| dialog.hwnd == hwnd)?;
        Some(match msg {
            // 定时器是状态机的唯一驱动源，tick 的返回值即是否关闭窗口。
            WM_TIMER if wparam.0 == TIMER => {
                dismiss = dialog.tick();
                LRESULT(0)
            }
            // 按钮点击与 Esc：Esc 在下载态等价于「取消更新」，其余态按能否关闭处理。
            WM_COMMAND => {
                let id = wparam.0 & 0xffff;
                dismiss = if id == IDCANCEL.0 as usize {
                    if matches!(dialog.phase, Phase::Downloading { .. }) {
                        dialog.command(THIRD)
                    } else {
                        dialog.can_close()
                    }
                } else {
                    dialog.command(id)
                };
                LRESULT(0)
            }
            WM_CLOSE => {
                dismiss = dialog.can_close();
                LRESULT(0)
            }
            WM_SYSCOMMAND if wparam.0 & 0xfff0 == SC_CLOSE as usize => {
                dismiss = dialog.can_close();
                LRESULT(0)
            }
            WM_NCHITTEST => {
                // 把窗口顶部 72 DIP 区域模拟为标题栏，用户即可拖动这个无边框窗口。
                let mut point = POINT {
                    x: lparam.0 as i16 as i32,
                    y: (lparam.0 >> 16) as i16 as i32,
                };
                if ScreenToClient(hwnd, &mut point).as_bool()
                    && (0..dialog.px(72)).contains(&point.y)
                {
                    LRESULT(HTCAPTION as isize)
                } else {
                    return None;
                }
            }
            WM_DPICHANGED => {
                // DPI 变化（窗口被拖到另一块屏幕）：更新换算基准，
                // 采用系统建议的矩形位置，并按新比例重建字体与布局。
                dialog.dpi = (wparam.0 & 0xffff) as u32;
                let rect = &*(lparam.0 as *const RECT);
                let (width, height) = dialog.size();
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    width,
                    height,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                dialog.update_fonts();
                dialog.layout();
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(0)
            }
            WM_SETTINGCHANGE | WM_THEMECHANGED => {
                dialog.apply_theme();
                LRESULT(0)
            }
            WM_PAINT => {
                dialog.paint();
                LRESULT(0)
            }
            WM_DRAWITEM => {
                // 按钮由 render_surface 统一绘制，这里返回 1（已处理）即可，
                // 顺带触发一次重绘防止外部状态变化后画面滞后。
                let _ = InvalidateRect(hwnd, None, false);
                LRESULT(1)
            }
            _ => return None,
        })
    });
    // 借用已结束，此处关闭窗口是安全的：close() 会取出并析构 Dialog。
    if dismiss {
        close();
    }
    handled.unwrap_or_else(|| DefWindowProcW(hwnd, msg, wparam, lparam))
}
