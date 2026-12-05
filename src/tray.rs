//! 系统托盘图标与自绘托盘右键菜单。
//!
//! 架构位置：本模块处于「Win32 外壳层」，向上被应用主循环（收到 `WM_APP_TRAY` 后
//! 弹出菜单）调用，向下复用 `gfx`（D2D/DXGI 设备与合成交换链）与 `gfx::svg`（图标）。
//!
//! 关键设计：
//! - 托盘图标用 `Shell_NotifyIconW` 注册，回调消息走自定义 `WM_APP_TRAY`；
//!   结构体在 `Drop` 时注销，避免托盘区残留「幽灵图标」。
//! - 右键菜单不用原生 `TrackPopupMenu`，而是自绘一个顶层弹窗：
//!   原生菜单无法做圆角/暗色/亚克力一致性，且自绘菜单关闭即销毁，常驻内存为 0。
//! - 菜单窗口尺寸先用 DIP 计算布局，再按窗口 DPI 缩放到像素；
//!   因此所有 `Rect` 都是 DIP 坐标，鼠标事件必须先除以 scale 再命中测试。
//!
//! 坑点：
//! - `Shell_NotifyIconW` 在 explorer.exe 重启后会失效，这里不做自动重建（简单优先）。
//! - `szTip` 是定长 UTF-16 数组，必须手动截断写入，不能直接赋值字符串。
//! - Win10 没有 `DWMWA_WINDOW_CORNER_PREFERENCE`，只能退回 SWCA 亚克力着色。
use windows::core::{w, Result, PCWSTR};
use windows::Win32::Foundation::{BOOL, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext5, D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
};
use windows::Win32::Graphics::DirectWrite::{
    IDWriteTextFormat, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING,
};
use windows::Win32::Graphics::Dwm::{
    DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE, DWMWA_WINDOW_CORNER_PREFERENCE,
    DWMWCP_ROUND, DWMWINDOWATTRIBUTE,
};
use windows::Win32::Graphics::Dxgi::{IDXGISwapChain1, DXGI_PRESENT};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MonitorFromPoint, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetCursorPos, LoadCursorW, LoadIconW, PostMessageW,
    RegisterClassExW, SetCursor, SetForegroundWindow, SetWindowPos, ShowWindow, HCURSOR,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, SWP_SHOWWINDOW, SW_SHOW, WM_COMMAND, WNDCLASSEXW,
    WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP,
};

use crate::config::{AppConfig, GlassMaterial};
use crate::gfx::backdrop::{
    set_win10_swca_acrylic, CompositionHost, WindowSwapChainComposition,
};
use crate::gfx::svg::{IconKind, SvgIconCache};
use crate::gfx::{rgba, windows_version, GpuContext};
use crate::island::renderer::Rect;
use crate::settings::components::{draw_text_s, fill_rr, stroke_rr, Theme};

/// 托盘图标的回调消息号：`Shell_NotifyIconW` 会把鼠标事件以该消息投递给宿主窗口。
/// 取值落在 `WM_APP` 区间（0x8000+），避开系统消息号冲突。
pub const WM_APP_TRAY: u32 = 0x8000 + 201;

/// 菜单命令 ID：打开设置面板。
pub const MENU_OPEN_SETTINGS: usize = 1001;
/// 菜单命令 ID：切换灵动岛展开/收起。
pub const MENU_TOGGLE_EXPAND: usize = 1002;
/// 菜单命令 ID：切换材质为实体纯色。
pub const MENU_MAT_SOLID: usize = 1010;
/// 菜单命令 ID：切换材质为亚克力磨砂。
pub const MENU_MAT_ACRYLIC: usize = 1011;
/// 菜单命令 ID：切换材质为液态玻璃。
pub const MENU_MAT_LIQUID_GLASS: usize = 1012;
/// 菜单命令 ID：切换性能模式（节能降帧）。
pub const MENU_TOGGLE_PERF: usize = 1015;
/// 菜单命令 ID：临时隐藏/显示灵动岛。
pub const MENU_TOGGLE_HIDE: usize = 1020;
/// 菜单命令 ID：打开运行日志。
pub const MENU_OPEN_LOG: usize = 1025;
/// 菜单命令 ID：退出应用。
pub const MENU_EXIT: usize = 1099;

/// 菜单整体宽度（DIP）。
const MENU_W_DIP: f32 = 212.0;
/// 菜单内容四周的内边距（DIP）。
const MENU_PAD_DIP: f32 = 6.0;
/// 单个可点击菜单项的行高（DIP）。
const ITEM_H_DIP: f32 = 31.0;
/// 分隔线占用的垂直高度（含上下留白，DIP）。
const SEP_H_DIP: f32 = 9.0;

/// 托盘图标的所有权守卫。
///
/// 创建时注册图标，`Drop` 时注销；这样即使后续初始化失败提前返回，
/// 也不会在托盘区留下无法移除的图标。
pub struct TrayIcon {
    /// 接收 `WM_APP_TRAY` 回调的宿主窗口。
    hwnd: HWND,
    /// 是否真的注册成功；未成功时 `Drop` 不应尝试注销。
    added: bool,
}

impl TrayIcon {
    /// 注册一个托盘图标，提示文本为「Wacisland v<版本号>」。
    ///
    /// 失败（例如 explorer 未就绪）不会报错，只是 `added` 保持 false。
    pub fn new(hwnd: HWND) -> Self {
        let mut added = false;
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            // IDI_APPLICATION（值为 1）作为占位图标，任务栏里通常会换成可执行文件自带图标。
            let hicon = LoadIconW(hinst, PCWSTR(1 as *const u16)).unwrap_or_default();

            let mut nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
                uCallbackMessage: WM_APP_TRAY,
                hIcon: hicon,
                ..Default::default()
            };
            let tip = concat!("Wacisland v", env!("CARGO_PKG_VERSION"));
            // szTip 是定长 UTF-16 缓冲，必须逐字符拷贝并留出结尾的 NUL；
            // 直接赋值字符串会因长度不匹配而编译失败。
            let max_len = nid.szTip.len() - 1;
            for (slot, ch) in nid.szTip[..max_len].iter_mut().zip(tip.encode_utf16()) {
                *slot = ch;
            }

            if Shell_NotifyIconW(NIM_ADD, &nid).as_bool() {
                added = true;
            }
        }
        Self { hwnd, added }
    }
}

impl Drop for TrayIcon {
    /// 注销托盘图标。注销只需要 `hWnd` + `uID` 能定位到条目，其余字段可为默认值。
    fn drop(&mut self) {
        if self.added {
            unsafe {
                let nid = NOTIFYICONDATAW {
                    cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                    hWnd: self.hwnd,
                    uID: 1,
                    ..Default::default()
                };
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
    }
}

/// 菜单条目：普通可点击项或分隔线。
enum MenuEntry {
    /// 一个可点击项。
    Item {
        /// 点击后通过 `WM_COMMAND` 回传给宿主窗口的命令 ID。
        cmd_id: usize,
        /// 左侧 SVG 图标。
        icon: IconKind,
        /// 显示文案（静态字符串，避免每帧分配）。
        label: &'static str,
        /// 是否在右侧显示勾选标记（用于材质、开关类选项）。
        checked: bool,
        /// 危险项（如「退出」）用红色高亮。
        danger: bool,
    },
    /// 分组之间的细分隔线。
    Separator,
}

/// Custom GPU-rendered, theme-synced (Dark / Light / Acrylic) popup menu replacing the native Win32 menu.
/// Non-blocking and destroyed immediately upon dismissal (0 resident RAM when closed).
///
/// 自绘托盘弹出菜单窗口。
///
/// 生命周期：点击托盘图标时创建 → 失焦/选择条目后立即 `Drop`（窗口销毁、交换链释放）。
/// 因此可以放心在菜单里持有较重的 D2D 资源，不必做池化。
pub struct TrayMenuWindow {
    /// 菜单窗口句柄。
    pub hwnd: HWND,
    /// 宿主（灵动岛/主窗口）句柄；点击菜单项后向它 `PostMessageW(WM_COMMAND)`。
    owner_hwnd: HWND,
    /// 窗口 DPI（最小按 96 处理）。所有 DIP→像素换算都依赖它。
    dpi: f32,
    /// 箭头光标，用于非悬停区域。
    cursor_arrow: HCURSOR,
    /// 手型光标，用于悬停菜单项。
    cursor_hand: HCURSOR,
    /// 合成交换链（DComp 托管，避免 DWM 额外拷贝）。
    swap_chain: IDXGISwapChain1,
    /// D2D 设备上下文（5.0，需要它才能画到交换链位图上）。
    dc: ID2D1DeviceContext5,
    /// 交换链的后备位图，作为 `dc` 的渲染目标。
    target_bitmap: ID2D1Bitmap1,
    /// 窗口与交换链的合成绑定关系；必须比窗口活得久，故用字段持有。
    _comp: WindowSwapChainComposition,
    /// SVG 图标缓存（按 `IconKind` 复用已解析的几何）。
    svg: SvgIconCache,
    /// 菜单项文字格式（雅黑 UI Medium 12.5，左对齐、垂直居中）。
    fmt_item: IDWriteTextFormat,
    /// 菜单项列表（顺序即绘制顺序）。
    items: Vec<MenuEntry>,
    /// 每个可点击项的命中矩形，元素为 `(items 下标, 矩形)`；坐标单位 DIP。
    item_rects: Vec<(usize, Rect)>,
    /// 当前悬停项在 `items` 中的下标（分隔线不参与悬停）。
    hovered_idx: Option<usize>,
    /// 菜单宽度（DIP）。
    width_dip: f32,
    /// 菜单高度（DIP），由布局累加得到。
    height_dip: f32,
    /// 是否使用暗色主题，创建时按配置快照一次。
    is_dark: bool,
}

impl TrayMenuWindow {
    /// 创建并显示托盘菜单。
    ///
    /// 参数：
    /// - `gpu`：共享 GPU 上下文，用来建交换链、设备上下文与文字格式。
    /// - `comp_host`：合成宿主，用于把交换链内容挂到窗口上。
    /// - `owner_hwnd`：命令回传的目标窗口。
    /// - `cfg`：当前配置，决定各菜单项的勾选态与主题。
    /// - `expanded`：灵动岛当前是否展开，影响「展开/收起」文案。
    /// - `anchor`：期望弹出的屏幕坐标（像素）；`None` 时取鼠标当前位置。
    /// - `wndproc`：窗口过程，由调用方传入以便复用同一套消息处理。
    ///
    /// 返回创建好的菜单窗口；失败时返回 `Result::Err`，调用方应静默忽略。
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        gpu: &GpuContext,
        comp_host: &CompositionHost,
        owner_hwnd: HWND,
        cfg: &AppConfig,
        expanded: bool,
        anchor: Option<(i32, i32)>,
        wndproc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
    ) -> Result<Self> {
        // 菜单内容在这里一次性写死：省去数据驱动表，改文案时只需改这里。
        let items = vec![
            MenuEntry::Item {
                cmd_id: MENU_OPEN_SETTINGS,
                icon: IconKind::Settings,
                label: "打开设置",
                checked: false,
                danger: false,
            },
            MenuEntry::Item {
                cmd_id: MENU_TOGGLE_EXPAND,
                icon: IconKind::Sparkles,
                label: if expanded {
                    "收起灵动岛"
                } else {
                    "展开灵动岛"
                },
                checked: false,
                danger: false,
            },
            MenuEntry::Separator,
            MenuEntry::Item {
                cmd_id: MENU_MAT_SOLID,
                icon: IconKind::Layers,
                label: "材质：实体纯色",
                checked: cfg.material == GlassMaterial::Solid,
                danger: false,
            },
            MenuEntry::Item {
                cmd_id: MENU_MAT_ACRYLIC,
                icon: IconKind::Layers,
                label: "材质：亚克力磨砂",
                checked: cfg.material == GlassMaterial::Acrylic,
                danger: false,
            },
            MenuEntry::Item {
                cmd_id: MENU_MAT_LIQUID_GLASS,
                icon: IconKind::Sparkles,
                label: "材质：液态玻璃",
                checked: cfg.material == GlassMaterial::LiquidGlass,
                danger: false,
            },
            MenuEntry::Separator,
            MenuEntry::Item {
                cmd_id: MENU_TOGGLE_PERF,
                icon: IconKind::Cpu,
                label: "性能模式（节能降帧）",
                checked: cfg.performance_mode,
                danger: false,
            },
            MenuEntry::Item {
                cmd_id: MENU_TOGGLE_HIDE,
                icon: IconKind::Eye,
                label: "暂时隐藏灵动岛",
                checked: cfg.hidden,
                danger: false,
            },
            MenuEntry::Item {
                cmd_id: MENU_OPEN_LOG,
                icon: IconKind::Info,
                label: "打开运行日志",
                checked: false,
                danger: false,
            },
            MenuEntry::Separator,
            MenuEntry::Item {
                cmd_id: MENU_EXIT,
                icon: IconKind::Close,
                label: "退出 Wacisland",
                checked: false,
                danger: true,
            },
        ];

        // 单遍布局：只有 Item 占行高并生成命中矩形，Separator 只累加高度但不可点击。
        let mut y_cursor = MENU_PAD_DIP;
        let mut item_rects = Vec::with_capacity(items.len());
        for (idx, entry) in items.iter().enumerate() {
            match entry {
                MenuEntry::Item { .. } => {
                    item_rects.push((
                        idx,
                        Rect {
                            x: MENU_PAD_DIP,
                            y: y_cursor,
                            w: MENU_W_DIP - MENU_PAD_DIP * 2.0,
                            h: ITEM_H_DIP,
                        },
                    ));
                    y_cursor += ITEM_H_DIP;
                }
                MenuEntry::Separator => {
                    y_cursor += SEP_H_DIP;
                }
            }
        }
        let width_dip = MENU_W_DIP;
        // 底部再补一个内边距，视觉上下留白与顶部对称。
        let height_dip = y_cursor + MENU_PAD_DIP;
        let is_dark = cfg.is_dark_effective();

        unsafe {
            let hinst = GetModuleHandleW(None)?;
            let class_name = w!("Wacisland_TrayMenu_Class");
            let cursor_arrow = LoadCursorW(None, IDC_ARROW)?;
            let cursor_hand = LoadCursorW(None, IDC_HAND)?;
            let wc = WNDCLASSEXW {
                cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(wndproc),
                hInstance: hinst.into(),
                hCursor: cursor_arrow,
                lpszClassName: class_name,
                ..Default::default()
            };
            RegisterClassExW(&wc);

            // 未指定锚点（例如通过快捷键唤起）时，退化为鼠标当前位置。
            let (px, py) = match anchor {
                Some((ax, ay)) => (ax, ay),
                None => {
                    let mut pt = POINT::default();
                    let _ = GetCursorPos(&mut pt);
                    (pt.x, pt.y)
                }
            };

            // WS_EX_NOREDIRECTIONBITMAP：不分配 DWM 重定向表面，配合 DComp 直出，省显存也避免闪烁。
            // WS_EX_TOOLWINDOW：不进 Alt+Tab；WS_EX_TOPMOST：盖在灵动岛之上。
            let hwnd = CreateWindowExW(
                WS_EX_NOREDIRECTIONBITMAP | WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class_name,
                w!("Wacisland Menu"),
                WS_POPUP,
                px,
                py,
                width_dip as i32,
                height_dip as i32,
                None,
                None,
                hinst,
                None,
            )?;

            // 先拿窗口 DPI 再换算像素尺寸：不同显示器缩放下菜单才不会糊或错位。
            let dpi = (GetDpiForWindow(hwnd) as f32).max(96.0);
            let scale = dpi / 96.0;
            let w_px = (width_dip * scale).round() as i32;
            let h_px = (height_dip * scale).round() as i32;

            // Clamp menu position cleanly inside the active monitor's work area
            let hmon = MonitorFromPoint(POINT { x: px, y: py }, MONITOR_DEFAULTTONEAREST);
            let mut mi = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (win_x, win_y) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                let work = mi.rcWork;
                // 用物理像素表示的边距，保证贴合屏幕边缘但不贴死。
                let margin = (6.0 * scale).round() as i32;
                // 右侧放不下就翻到锚点左边，再整体夹紧到工作区内
                //（.max(work.left) 兜底，防止窗口比工作区还宽时 clamp 上下界反转）。
                let mut x = px;
                if x + w_px > work.right - margin {
                    x = px - w_px;
                }
                x = x.clamp(work.left + margin, (work.right - w_px - margin).max(work.left));

                // Open upward when clicked near bottom taskbar, downward when clicked near top island
                let mut y = if py - h_px >= work.top + margin && py > (work.top + work.bottom) / 2 {
                    py - h_px - (4.0 * scale).round() as i32
                } else {
                    py + (4.0 * scale).round() as i32
                };
                y = y.clamp(work.top + margin, (work.bottom - h_px - margin).max(work.top));
                (x, y)
            } else {
                // 取不到显示器信息时保守处理：尽量向上展开，避免超出屏幕顶部。
                (px, (py - h_px).max(8))
            };

            let _ = SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                win_x,
                win_y,
                w_px,
                h_px,
                SWP_SHOWWINDOW,
            );

            let swap_chain = gpu.create_composition_swap_chain(w_px as u32, h_px as u32)?;
            let dc = gpu.create_device_context(dpi)?;
            let target_bitmap = gpu.bind_swap_chain_target(&dc, &swap_chain, dpi)?;
            let comp = WindowSwapChainComposition::new(
                comp_host,
                hwnd,
                &swap_chain,
                w_px as f32,
                h_px as f32,
                dpi,
            )?;

            // Apply rounded corners & dark/light DWM frame on Win11 / SWCA fallback on Win10
            let os = windows_version();
            let dark_val = BOOL(if is_dark { 1 } else { 0 });
            // 20 是 Win10 2004+ 就支持的暗色边框属性；老系统上会失败，失败后才退到 19
            //（19 是更早期未公开的同一属性）。
            if DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                &dark_val as *const _ as *const _,
                std::mem::size_of::<BOOL>() as u32,
            )
            .is_err()
            {
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWINDOWATTRIBUTE(19),
                    &dark_val as *const _ as *const _,
                    std::mem::size_of::<BOOL>() as u32,
                );
            }
            // 圆角只有 Win11 支持；Win10 上若合成宿主没给背景模糊，就自己刷一层 SWCA 亚克力。
            if os.is_win11() {
                let corner = DWMWCP_ROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    &corner as *const _ as *const _,
                    std::mem::size_of::<u32>() as u32,
                );
            } else if !comp.has_host_backdrop {
                // 0xAARRGGBB，A 为不透明度：暗色 0xD8、亮色 0xE6。
                let tint = if is_dark { 0xD814_1418 } else { 0xE6F6_F6F8 };
                set_win10_swca_acrylic(hwnd, true, tint);
            }

            let fmt_item = gpu.create_text_format(
                "Microsoft YaHei UI",
                12.5,
                DWRITE_FONT_WEIGHT_MEDIUM,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
                true,
            )?;

            let mut menu = Self {
                hwnd,
                owner_hwnd,
                dpi,
                cursor_arrow,
                cursor_hand,
                swap_chain,
                dc,
                target_bitmap,
                _comp: comp,
                svg: SvgIconCache::new(),
                fmt_item,
                items,
                item_rects,
                hovered_idx: None,
                width_dip,
                height_dip,
                is_dark,
            };

            // 先画一帧再显示，避免出现一帧空白窗口。
            menu.render();
            let _ = ShowWindow(hwnd, SW_SHOW);
            // 置前，否则点击菜单外部不会触发失焦关闭。
            let _ = SetForegroundWindow(hwnd);
            Ok(menu)
        }
    }

    /// 处理鼠标移动：更新悬停项并按需重绘。
    ///
    /// 入参是窗口客户区像素坐标；内部先除以 `scale` 转成 DIP 才能和 `item_rects` 比较。
    pub fn on_mouse_move(&mut self, x_px: i32, y_px: i32) {
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;
        let mut next_hover = None;
        for &(idx, rect) in &self.item_rects {
            if rect.contains(lx, ly) {
                next_hover = Some(idx);
                break;
            }
        }
        // 只在悬停项变化时重绘，避免每次 mousemove 都提交一帧。
        if next_hover != self.hovered_idx {
            self.hovered_idx = next_hover;
            self.render();
        }
    }

    /// 根据当前悬停状态设置鼠标指针形状（手型/箭头）。
    pub fn apply_cursor(&self) {
        unsafe {
            SetCursor(if self.hovered_idx.is_some() {
                self.cursor_hand
            } else {
                self.cursor_arrow
            });
        }
    }

    /// 处理左键抬起：命中某个菜单项时把命令异步投递给宿主窗口。
    ///
    /// 返回值表示是否命中可点击项（调用方据此决定是否关闭菜单）。
    /// 用 `PostMessageW` 而不是直接调用业务逻辑，是为了先让菜单销毁、再执行命令，
    /// 避免命令里弹出新窗口时与菜单争夺前台焦点。
    pub fn on_lbutton_up(&self, x_px: i32, y_px: i32) -> bool {
        let scale = self.dpi / 96.0;
        let lx = x_px as f32 / scale;
        let ly = y_px as f32 / scale;
        for &(idx, rect) in &self.item_rects {
            if rect.contains(lx, ly) {
                if let MenuEntry::Item { cmd_id, .. } = self.items[idx] {
                    unsafe {
                        let _ = PostMessageW(self.owner_hwnd, WM_COMMAND, WPARAM(cmd_id), LPARAM(0));
                    }
                    return true;
                }
            }
        }
        false
    }

    /// 重绘整张菜单：背景圆角块 + 边框 + 逐项图标与文字 + 勾选标记。
    ///
    /// 全部使用 DIP 坐标，由 D2D 的目标 DPI 负责缩放；每帧重建绘制列表，
    /// 因为菜单项很少，开销可以忽略。
    pub fn render(&mut self) {
        let theme = Theme::from_dark(self.is_dark);
        // 背景与边框按暗/亮分别给定，alpha 略小于 1 以便透出下层模糊。
        let bg = if self.is_dark {
            rgba(0.095, 0.095, 0.105, 0.90)
        } else {
            rgba(0.975, 0.975, 0.982, 0.93)
        };
        let border = if self.is_dark {
            rgba(1.0, 1.0, 1.0, 0.12)
        } else {
            rgba(0.0, 0.0, 0.0, 0.11)
        };

        unsafe {
            self.dc.SetTarget(&self.target_bitmap);
            self.dc.BeginDraw();
            self.dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
            // 灰度抗锯齿：菜单文字多为深色小字号，灰度比 ClearType 更稳定（无彩边）。
            self.dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            // 先清成全透明，圆角外的区域才能透出下层桌面/DWM 背景。
            self.dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));

            let full = Rect {
                x: 0.0,
                y: 0.0,
                w: self.width_dip,
                h: self.height_dip,
            };
            fill_rr(&self.dc, full, 8.0, bg);
            // 边框内缩 0.5 DIP 画，保证 1px 描边完全落在窗口内、不被裁掉半像素。
            stroke_rr(
                &self.dc,
                Rect {
                    x: 0.5,
                    y: 0.5,
                    w: self.width_dip - 1.0,
                    h: self.height_dip - 1.0,
                },
                8.0,
                1.0,
                border,
            );

            let mut y = MENU_PAD_DIP;
            for (idx, entry) in self.items.iter().enumerate() {
                match entry {
                    MenuEntry::Item {
                        icon,
                        label,
                        checked,
                        danger,
                        ..
                    } => {
                        let r = Rect {
                            x: MENU_PAD_DIP,
                            y,
                            w: self.width_dip - MENU_PAD_DIP * 2.0,
                            h: ITEM_H_DIP,
                        };
                        let hovered = self.hovered_idx == Some(idx);
                        if hovered {
                            // 危险项悬停用红色底，暗示不可逆；其余用主题色悬停底。
                            let hbg = if *danger {
                                if self.is_dark {
                                    rgba(0.92, 0.22, 0.22, 0.22)
                                } else {
                                    rgba(0.86, 0.16, 0.16, 0.12)
                                }
                            } else {
                                theme.hover_bg
                            };
                            fill_rr(&self.dc, r, 5.0, hbg);
                        }

                        // 文字与图标配色：危险项红，普通项跟随主题。
                        let (text_col, icon_hex) = if *danger {
                            if self.is_dark {
                                (rgba(0.98, 0.42, 0.42, 0.98), 0xFA6B6Bu32)
                            } else {
                                (rgba(0.80, 0.14, 0.14, 0.98), 0xCC2424u32)
                            }
                        } else {
                            (theme.text_primary, theme.icon_primary)
                        };

                        // 图标中心对齐行高中线；未悬停/未选中时降低不透明度，形成层次。
                        self.svg.draw(
                            &self.dc,
                            *icon,
                            r.x + 16.0,
                            r.y + r.h * 0.5,
                            14.0,
                            icon_hex,
                            if hovered || *checked { 0.96 } else { 0.78 },
                        );

                        // 文字区域：左侧让出 32 DIP 给图标，右侧让出 54 DIP 给勾选标记，
                        // 防止长文案与勾选图标重叠。
                        draw_text_s(
                            &self.dc,
                            label,
                            &self.fmt_item,
                            Rect {
                                x: r.x + 32.0,
                                y: r.y,
                                w: r.w - 54.0,
                                h: r.h,
                            },
                            text_col,
                        );

                        if *checked {
                            self.svg.draw(
                                &self.dc,
                                IconKind::Check,
                                r.x + r.w - 14.0,
                                r.y + r.h * 0.5,
                                13.0,
                                theme.accent_hex,
                                0.96,
                            );
                        }
                        y += ITEM_H_DIP;
                    }
                    MenuEntry::Separator => {
                        // 分隔线只画 1 DIP 高，垂直居中在 SEP_H_DIP 的槽位里，左右各留 8 DIP。
                        fill_rr(
                            &self.dc,
                            Rect {
                                x: MENU_PAD_DIP + 8.0,
                                y: y + (SEP_H_DIP - 1.0) * 0.5,
                                w: self.width_dip - (MENU_PAD_DIP + 8.0) * 2.0,
                                h: 1.0,
                            },
                            0.0,
                            theme.divider,
                        );
                        y += SEP_H_DIP;
                    }
                }
            }

            // EndDraw 失败通常是设备丢失（如显卡驱动重置），菜单这种短命窗口直接忽略即可。
            let _ = self.dc.EndDraw(None, None);
            let _ = self.swap_chain.Present(0, DXGI_PRESENT(0));
        }
    }
}

impl Drop for TrayMenuWindow {
    /// 释放顺序要紧：先清掉 SVG 缓存的 D2D 几何，再销毁窗口。
    /// `_comp`/`target_bitmap` 等 COM 对象的释放由字段自动完成。
    fn drop(&mut self) {
        self.svg.clear();
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
