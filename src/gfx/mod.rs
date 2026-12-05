//! GPU 渲染基础设施模块（`gfx` 子系统的入口）。
//!
//! 本模块负责构建并持有一整套 Windows 原生图形栈：
//! D3D11 设备 → DXGI 工厂/交换链 → Direct2D 1.3 设备上下文 → DirectWrite。
//! 上层的窗口合成、图标绘制、动画与专辑封面解码都从这里取设备上下文，
//! 避免各处重复创建设备（每创建一个 D3D 设备都有可观的显存与时间开销）。
//!
//! 关键设计与坑：
//! - 硬件设备创建失败时自动回退到 WARP（软件光栅化），保证在虚拟机、远程桌面
//!   或显卡驱动异常的环境下仍能启动，而不是直接崩溃。
//! - 所有 D2D 位图统一使用 BGRA + 预乘 alpha，因为交换链最终要交给
//!   DirectComposition / Windows.UI.Composition 合成，那两者只接受预乘 alpha。
//! - 设备上下文以 DIP（1/96 英寸）为单位，坐标与 dpi 换算错误会直接导致
//!   高 DPI 屏上模糊或整体偏移。
//! - 同时导出与图形无关的两个系统级工具：准确的 Windows 版本探测与
//!   暗色主题读取，上层 UI 依赖它们挑选字体与配色。
pub mod album_art;
pub mod backdrop;
pub mod liquid_glass;
pub mod svg;

use std::mem::size_of;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};
use windows::core::{s, Interface, Result, HSTRING};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1GaussianBlur, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device5, ID2D1DeviceContext5,
    ID2D1Effect, ID2D1Factory6, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET,
    D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_OPTIONS,
    D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_UNIT_MODE_DIPS,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::DirectWrite::{
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, DWRITE_FACTORY_TYPE_SHARED,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT,
    DWRITE_PARAGRAPH_ALIGNMENT, DWRITE_TEXT_ALIGNMENT, DWRITE_TRIMMING,
    DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIDevice3, IDXGIFactory2, IDXGISurface, IDXGISwapChain1, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
use windows::Win32::System::Threading::GetCurrentProcess;

/// Shared hardware-accelerated GPU engine (D3D11 + DXGI + Direct2D 1.3 + DirectWrite).
///
/// 进程内共享的 GPU 资源持有者，正常情况下整个程序只应创建一个实例。
/// 注意：D2D 工厂以 `SINGLE_THREADED` 模式创建，因此本结构体以及由它派生的
/// 所有设备上下文都不是线程安全的，全部绘制必须在同一个 UI 线程上完成。
pub struct GpuContext {
    /// D3D11 设备，DXGI 交换链与 Direct2D 共享的底层设备。
    pub d3d_device: ID3D11Device,
    /// DXGI 工厂，用于 `CreateSwapChainForComposition` 创建合成用交换链。
    pub dxgi_factory: IDXGIFactory2,
    /// D2D 工厂。字段名带前导下划线表示外部不直接读取，
    /// 但必须一直持有：工厂一旦释放，由它派生的 `d2d_device` 会随之失效。
    _d2d_factory: ID2D1Factory6,
    /// Direct2D 1.3 设备，所有 `ID2D1DeviceContext5` 都从它创建。
    pub d2d_device: ID2D1Device5,
    /// DirectWrite 工厂，用于创建文本格式（字体、对齐、省略号裁剪）。
    pub dwrite_factory: IDWriteFactory,
    /// 显卡型号描述，取自 `DXGI_ADAPTER_DESC::Description`，仅用于设置页展示。
    pub gpu_name: String,
    /// `true` 表示使用真实硬件驱动；`false` 表示已回退到 WARP 软件渲染。
    pub is_hardware: bool,
}

impl GpuContext {
    /// 初始化完整 GPU 栈：D3D11 设备 → DXGI 设备 → D2D 工厂/设备 → DirectWrite 工厂。
    ///
    /// 返回：初始化成功时返回已填充好的 `GpuContext`；D3D 与 D2D 组件缺失或
    /// 系统层面初始化失败时返回对应的 HRESULT 错误。
    ///
    /// 注意：先尝试硬件驱动，失败后静默回退到 WARP，两次都失败才向上抛错，
    /// 这样在虚拟机/远程桌面这类无真实 GPU 的环境里也能正常出画面。
    pub fn new() -> Result<Self> {
        // 整段都是 COM/DirectX 调用，几乎每个都涉及裸指针，故用一个大 unsafe 块包裹。
        unsafe {
            // 按从高到低排列期望的特性级别，D3D 会自动降级到第一个受支持的级别。
            let feature_levels = [
                D3D_FEATURE_LEVEL_11_1,
                D3D_FEATURE_LEVEL_11_0,
                D3D_FEATURE_LEVEL_10_1,
                D3D_FEATURE_LEVEL_10_0,
            ];
            let mut d3d_device: Option<ID3D11Device> = None;
            let mut actual_level = D3D_FEATURE_LEVEL(0);

            let mut is_hardware = true;
            // 第一次尝试：真实硬件驱动。传入 None 适配器表示让系统选默认显卡。
            let hr = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                None,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                Some(&mut actual_level),
                None,
            );
            if hr.is_err() {
                // 硬件创建失败（无 GPU、驱动损坏、被策略禁用等），退化为 WARP 软件渲染。
                is_hardware = false;
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    None,
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut d3d_device),
                    Some(&mut actual_level),
                    None,
                )?;
            }
            // 两次创建中至少有一次成功时 d3d_device 才被写入，此处可以安全解包。
            let d3d_device = d3d_device.unwrap();
            // D2D 需要的是 DXGI 设备视图，所以要先把 D3D 设备 QueryInterface 过去。
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            let adapter = dxgi_device.GetAdapter()?;
            let desc = adapter.GetDesc()?;
            let gpu_name = utf16_z_to_string(&desc.Description);
            // DXGI 工厂不是单独创建的，而是通过适配器向上取其父对象得到，保证同一适配器。
            let dxgi_factory: IDXGIFactory2 = adapter.GetParent()?;

            // 单线程 D2D 工厂：性能更好，但要求所有绘制都在同一线程，见结构体注释。
            let options = D2D1_FACTORY_OPTIONS::default();
            let d2d_factory: ID2D1Factory6 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&options))?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;

            // SHARED 模式的 DirectWrite 工厂：内部缓存共享，可降低字体资源重复占用。
            let dwrite_factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;

            Ok(Self {
                d3d_device,
                dxgi_factory,
                _d2d_factory: d2d_factory,
                d2d_device,
                dwrite_factory,
                gpu_name,
                is_hardware,
            })
        }
    }

    /// 主动释放 GPU 侧的缓存并让 DXGI 归还空闲显存，用于窗口最小化/长时间闲置时降内存。
    ///
    /// 参数 `0` 表示不限制释放缓存的数量。注意这只是建议性回收，
    /// 系统可能仍保留部分资源；需要重新分配时 D2D 会自动重建。
    pub fn trim_gpu_memory(&self) {
        unsafe {
            self.d2d_device.ClearResources(0);
            // IDXGIDevice3::Trim 才是真正通知驱动释放冗余分配，老系统上取不到则静默跳过。
            if let Ok(dxgi3) = self.d3d_device.cast::<IDXGIDevice3>() {
                dxgi3.Trim();
            }
        }
    }

    /// Creates a premultiplied alpha DXGI SwapChain for DirectComposition / Windows.UI.Composition.
    ///
    /// 创建一个预乘 alpha 的合成用交换链，尺寸单位为物理像素（不是 DIP）。
    ///
    /// 注意：`FLIP_SEQUENTIAL` + 预乘 alpha 是 Windows.UI.Composition 唯一稳定支持的组合；
    /// 不要改成 `DISCARD` 模式，否则合成器会报错或出现黑边。
    pub fn create_composition_swap_chain(
        &self,
        width: u32,
        height: u32,
    ) -> Result<IDXGISwapChain1> {
        // 宽高至少为 1：交换链不接受 0 尺寸，窗口最小化时可能短暂传入 0。
        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            // 合成交换链不支持多重采样，必须是 Count=1 / Quality=0。
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            // 双缓冲：一个在显示、一个在绘制，避免撕裂同时控制显存占用。
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
            AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
            Flags: 0,
        };
        unsafe {
            self.dxgi_factory
                .CreateSwapChainForComposition(&self.d3d_device, &desc, None)
        }
    }

    /// 创建一个绑定到指定 DPI 的 D2D 设备上下文。
    ///
    /// 参数 `dpi`：目标显示器 DPI（96 为 100% 缩放）。必须与窗口实际 DPI 一致，
    /// 否则 DIP 到像素的换算会出错，表现为界面整体缩小或模糊。
    pub fn create_device_context(&self, dpi: f32) -> Result<ID2D1DeviceContext5> {
        unsafe {
            let dc = self
                .d2d_device
                .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetDpi(dpi, dpi);
            // DIPS 单位模式下所有坐标都按逻辑单位处理，配合上面的 SetDpi 才能正确缩放。
            dc.SetUnitMode(D2D1_UNIT_MODE_DIPS);
            Ok(dc)
        }
    }

    /// 把交换链的第 0 号后备缓冲包装成 D2D 位图并设为目标，作为本帧的绘制画布。
    ///
    /// 返回创建的位图：调用方需要持有它直到本帧 `EndDraw` 完成，
    /// 因为位图与后备缓冲是一对一绑定的，提前释放会导致绘制失败。
    ///
    /// 注意：`CANNOT_DRAW` 是必须的——目标是后备缓冲，不允许再被当作源贴图使用。
    pub fn bind_swap_chain_target(
        &self,
        dc: &ID2D1DeviceContext5,
        swap_chain: &IDXGISwapChain1,
        dpi: f32,
    ) -> Result<ID2D1Bitmap1> {
        unsafe {
            let surface: IDXGISurface = swap_chain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let bitmap = dc.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            dc.SetTarget(&bitmap);
            Ok(bitmap)
        }
    }

    /// Creates an offscreen GPU render target bitmap for real-time D2D1GaussianBlur transitions.
    ///
    /// 创建一个离屏渲染目标，专供实时高斯模糊转场使用（先把画面渲到离屏，
    /// 再对它做模糊后合成到屏幕）。
    ///
    /// 参数 `width_px`/`height_px` 是物理像素，`dpi` 需与设备上下文一致。
    /// 注意：这里没有 `CANNOT_DRAW`，因为离屏位图必须能作为模糊效果的输入贴图。
    pub fn create_offscreen_bitmap(
        &self,
        dc: &ID2D1DeviceContext5,
        width_px: u32,
        height_px: u32,
        dpi: f32,
    ) -> Result<ID2D1Bitmap1> {
        unsafe {
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
                ..Default::default()
            };
            // 尺寸同样兜底为 1，D2D 不接受 0 宽高的位图。
            dc.CreateBitmap(
                windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
                    width: width_px.max(1),
                    height: height_px.max(1),
                },
                None,
                0,
                &props,
            )
        }
    }

    /// 基于内置的 Direct2D 高斯模糊效果 ID 创建一个效果对象。
    ///
    /// 返回的效果对象尚未设置半径等参数，需调用方通过属性接口自行配置。
    /// 注意：效果对象与创建它的设备上下文绑定，不能跨设备上下文复用。
    pub fn create_gaussian_blur_effect(&self, dc: &ID2D1DeviceContext5) -> Result<ID2D1Effect> {
        unsafe { dc.CreateEffect(&CLSID_D2D1GaussianBlur) }
    }

    /// Creates a DirectWrite text format using native Windows CJK-ready typography (zero RAM bloat).
    ///
    /// 创建一个 DirectWrite 文本格式。相比自带字体文件，直接使用系统字体可以
    /// 做到零内存膨胀，同时天然覆盖中日韩字形。
    ///
    /// 参数说明：
    /// - `family` 字体族名，如 "Segoe UI Variable Text"；
    /// - `size` 字号，单位 DIP；
    /// - `weight` 字重（常规/半粗/粗体等）；
    /// - `h_align`/`v_align` 水平与段落的对齐方式；
    /// - `ellipsis` 为 true 时启用字符级省略号裁剪，超长文本尾部显示 "…"。
    ///
    /// 注意：语言标签固定为 "zh-CN"，这样 DirectWrite 会优先选择简体中文字形，
    /// 避免中文标点被渲染成半角或回退到日文字形。
    pub fn create_text_format(
        &self,
        family: &str,
        size: f32,
        weight: DWRITE_FONT_WEIGHT,
        h_align: DWRITE_TEXT_ALIGNMENT,
        v_align: DWRITE_PARAGRAPH_ALIGNMENT,
        ellipsis: bool,
    ) -> Result<IDWriteTextFormat> {
        unsafe {
            let fmt = self.dwrite_factory.CreateTextFormat(
                &HSTRING::from(family),
                // 传 None 表示使用字体族自身的默认字体集合，由 DirectWrite 自行回退。
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                &HSTRING::from("zh-CN"),
            )?;
            fmt.SetTextAlignment(h_align)?;
            fmt.SetParagraphAlignment(v_align)?;
            fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
            if ellipsis {
                // 省略号裁剪需要同时提供裁剪粒度与省略号字形，两者缺一不生效。
                let sign = self.dwrite_factory.CreateEllipsisTrimmingSign(&fmt)?;
                let trimming = DWRITE_TRIMMING {
                    granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                    delimiter: 0,
                    delimiterCount: 0,
                };
                fmt.SetTrimming(&trimming, &sign)?;
            }
            Ok(fmt)
        }
    }

}

/// 用四个 0~1 的分量构造 D2D 颜色，比写完整结构体字面量更简短。
/// 注意分量是线性的浮点值而非 0~255 整数，且 `a` 为预乘前的直通 alpha。
#[inline]
pub fn rgba(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

/// Samples the album art pixels (BGRA premultiplied) and returns a vivid, luminous accent color.
///
/// 从专辑封面像素中提取一个"活泼、明亮"的主题强调色，供玻璃背景与高亮元素使用。
///
/// 参数：`bgra` 为预乘 alpha 的 BGRA 像素缓冲区，`w`/`h` 为对应宽高。
/// 返回：0~1 范围的 RGB 三元组；输入非法或全透明时返回固定的天蓝色兜底。
///
/// 策略：先按网格稀疏采样（最多约 24×24 个点）以控制耗时，再按
/// "饱和度越高权重越大、亮度越接近中高区间权重越大"加权平均，
/// 最后统一提亮并放大色差，避免颜色在深色玻璃上显得发闷。
fn extract_vibrant_accent(bgra: &[u8], w: u32, h: u32) -> [f32; 3] {
    // 参数校验：空图或缓冲不足一个像素时直接给默认色，防止后续索引越界。
    if w == 0 || h == 0 || bgra.len() < 4 {
        return [0.38, 0.72, 0.98];
    }
    // 采样步长：把图切成约 24×24 的网格，大图也不会遍历全部像素。
    let step_x = (w / 24).max(1);
    let step_y = (h / 24).max(1);
    let mut sum_r = 0.0f32;
    let mut sum_g = 0.0f32;
    let mut sum_b = 0.0f32;
    let mut sum_w = 0.0f32;

    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let idx = ((y * w + x) * 4) as usize;
            // 即便有步长控制，仍要再判一次边界：宽高与实际缓冲长度不一定严格对齐。
            if idx + 3 < bgra.len() {
                let b = bgra[idx] as f32 / 255.0;
                let g = bgra[idx + 1] as f32 / 255.0;
                let r = bgra[idx + 2] as f32 / 255.0;
                let a = bgra[idx + 3] as f32 / 255.0;
                // 丢弃几乎透明的像素，它们的颜色没有参考价值。
                if a > 0.2 {
                    let max_c = r.max(g).max(b);
                    let min_c = r.min(g).min(b);
                    // 饱和度 = (max-min)/max，灰度图得 0，纯色得 1。
                    let sat = if max_c > 0.01 {
                        (max_c - min_c) / max_c
                    } else {
                        0.0
                    };
                    let luma = 0.299 * r + 0.587 * g + 0.114 * b;
                    // Favor saturated, mid-to-bright colors
                    // 权重由两部分相乘：饱和度占主导，亮度越接近 0.55 越加分，
                    // 下限 0.15 保证极暗/极亮的像素仍有一点点贡献，不至于被完全忽略。
                    let weight = (0.15 + sat * 2.4) * (1.0 - (luma - 0.55).abs()).max(0.15);
                    sum_r += r * weight;
                    sum_g += g * weight;
                    sum_b += b * weight;
                    sum_w += weight;
                }
            }
            x += step_x;
        }
        y += step_y;
    }

    // 总权重过小说明几乎没有有效像素，走兜底色。
    if sum_w <= 1e-4 {
        return [0.38, 0.72, 0.98];
    }

    let mut r = sum_r / sum_w;
    let mut g = sum_g / sum_w;
    let mut b = sum_b / sum_w;

    // Boost brightness & saturation slightly so it pops beautifully on glass/dark surfaces
    // 第一步统一提亮：最大分量不足 0.78 时整体放大到 0.84，保持色相不变只抬亮度。
    let max_c = r.max(g).max(b).max(0.001);
    if max_c < 0.78 {
        let scale = 0.84 / max_c;
        r = (r * scale).min(1.0);
        g = (g * scale).min(1.0);
        b = (b * scale).min(1.0);
    }
    // 第二步拉大色差：以平均值为轴把各分量向外扩 1.25 倍，
    // 再夹到 0.22 下限，既提升饱和感又保证在深色背景上不会灰暗。
    let avg = (r + g + b) / 3.0;
    r = (avg + (r - avg) * 1.25).clamp(0.22, 1.0);
    g = (avg + (g - avg) * 1.25).clamp(0.22, 1.0);
    b = (avg + (b - avg) * 1.25).clamp(0.22, 1.0);
    [r, g, b]
}

/// 把以 NUL 结尾的 UTF-16 缓冲区转换成去掉首尾空白的 Rust `String`。
///
/// Win32 的固定长度字符数组不一定填满，也可能不带结尾 0，
/// 因此找不到 0 时退化为整段转换，并用 `from_utf16_lossy` 容忍非法代理对。
fn utf16_z_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end]).trim().to_string()
}

/// Accurate Windows OS version (via `ntdll!RtlGetVersion`, unaffected by manifest lies).
///
/// 精确的 Windows 版本信息。之所以不用 `GetVersionEx`，是因为它会被应用清单里的
/// 兼容性声明欺骗（例如在 Win11 上只报 6.2）；`RtlGetVersion` 返回的是内核真实版本。
#[derive(Debug, Clone, Copy)]
pub struct WindowsVersion {
    /// 主版本号，Win10/Win11 均为 10。
    pub major: u32,
    /// 次版本号。
    pub minor: u32,
    /// 构建号，是区分 Win10 与 Win11 的关键（Win11 从 22000 起）。
    pub build: u32,
}

impl WindowsVersion {
    /// 判断是否为 Windows 11（构建号 22000 及以上）。
    pub fn is_win11(self) -> bool {
        self.major > 10 || (self.major == 10 && self.build >= 22000)
    }

    /// 判断是否达到 Windows 11 22H2（构建号 22621）或更新版本。
    /// 部分新 API 与视觉特性只在该版本后才可用。
    pub fn is_win11_22h2_or_newer(self) -> bool {
        self.major > 10 || (self.major == 10 && self.build >= 22621)
    }

    /// 返回适合大标题/展示用途的系统字体族名。
    /// Win11 用 Segoe UI Variable Display，其可变字重在大字号下更精致。
    pub fn ui_display_font(self) -> &'static str {
        if self.is_win11() {
            "Segoe UI Variable Display"
        } else {
            "Segoe UI"
        }
    }

    /// 返回适合正文/控件文本的系统字体族名。
    /// Win11 用 Segoe UI Variable Text，小字号下可读性优于 Display 变体。
    pub fn ui_text_font(self) -> &'static str {
        if self.is_win11() {
            "Segoe UI Variable Text"
        } else {
            "Segoe UI"
        }
    }

    /// 生成用于设置页展示的人类可读系统名称，例如 "Windows 11 (Build 22631)"。
    pub fn os_label(self) -> String {
        if self.is_win11() {
            format!("Windows 11 (Build {})", self.build)
        } else if self.major == 10 {
            format!("Windows 10 (Build {})", self.build)
        } else {
            format!("Windows {}.{} (Build {})", self.major, self.minor, self.build)
        }
    }
}

/// 与 `RTL_OSVERSIONINFOW` 等价的本地结构体定义。
///
/// 这里不直接依赖 windows-rs 的版本结构，是为了在跨 SDK 版本时保持内存布局稳定。
/// `#[repr(C)]` 必须保留：该结构体会被系统 DLL 直接按 Win32 布局写入，
/// 字段顺序或对齐一旦改变就会读到垃圾数据。`sz_csd_version` 是固定 128 个 u16。
#[repr(C)]
struct RtlOsVersionInfoW {
    dw_os_version_info_size: u32,
    dw_major_version: u32,
    dw_minor_version: u32,
    dw_build_number: u32,
    dw_platform_id: u32,
    sz_csd_version: [u16; 128],
}

/// 获取当前系统真实版本号，结果用 `OnceLock` 缓存，重复调用几乎零开销。
///
/// 实现：运行时从 ntdll 动态取 `RtlGetVersion` 函数指针并 transmute 成函数类型。
/// 这样做的原因是该符号没有公开的导入库，只能动态解析；若解析失败
/// （理论上极罕见），回退到硬编码的 "Win10 19045" 以保证调用方逻辑可用。
pub fn windows_version() -> WindowsVersion {
    static VER: OnceLock<WindowsVersion> = OnceLock::new();
    *VER.get_or_init(|| {
        unsafe {
            if let Ok(ntdll) = windows::Win32::System::LibraryLoader::GetModuleHandleA(s!("ntdll.dll")) {
                if let Some(proc_fn) = windows::Win32::System::LibraryLoader::GetProcAddress(ntdll, s!("RtlGetVersion")) {
                    // 函数签名是 extern "system"（即 __stdcall），返回值 0 表示成功。
                    // transmute 的安全性依赖于签名与真实导出完全一致，此处不可随意改动参数类型。
                    let rtl_get_version: extern "system" fn(*mut RtlOsVersionInfoW) -> i32 =
                        std::mem::transmute(proc_fn);
                    // dw_os_version_info_size 必须先填成结构体大小，否则系统会拒绝写入。
                    let mut info = RtlOsVersionInfoW {
                        dw_os_version_info_size: size_of::<RtlOsVersionInfoW>() as u32,
                        dw_major_version: 0,
                        dw_minor_version: 0,
                        dw_build_number: 0,
                        dw_platform_id: 0,
                        sz_csd_version: [0; 128],
                    };
                    if rtl_get_version(&mut info) == 0 && info.dw_major_version > 0 {
                        return WindowsVersion {
                            major: info.dw_major_version,
                            minor: info.dw_minor_version,
                            build: info.dw_build_number,
                        };
                    }
                }
            }
        }
        // 兜底值：按 Windows 10 22H2 处理，功能上等价于"非 Win11"，不会误开启新特性。
        WindowsVersion {
            major: 10,
            minor: 0,
            build: 19045,
        }
    })
}

/// 系统主题缓存：0 = 未知（尚未读取），1 = 浅色，2 = 深色。
/// 用原子变量而非锁，是因为主题查询可能被高频调用（每次绘制都可能问一次）。
static SYSTEM_THEME: AtomicU8 = AtomicU8::new(0);

/// 查询系统当前是否使用深色主题，首次调用时自动读取注册表并缓存。
///
/// 注意：该函数不会感知用户在运行中切换主题，需要外部在收到
/// WM_SETTINGCHANGE 时调用 `refresh_system_theme` 主动刷新缓存。
pub fn system_uses_dark_theme() -> bool {
    match SYSTEM_THEME.load(Ordering::Relaxed) {
        0 => refresh_system_theme(),
        value => value == 2,
    }
}

/// 重新读取注册表以刷新系统主题缓存，返回当前是否为深色主题。
///
/// 读取 `HKCU\...\Themes\Personalize\AppsUseLightTheme`：
/// 值为 1 表示应用使用浅色主题，0 表示深色。
/// 读取失败时保守地按深色处理（`!err.is_ok()` 为真），
/// 因为读不到通常意味着权限受限的精简系统，深色更不容易出现白底刺眼。
pub fn refresh_system_theme() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let dark = unsafe {
        let mut val: u32 = 0;
        let mut cb: u32 = size_of::<u32>() as u32;
        // cb 既是输入（缓冲区大小）也是输出（实际读取字节数），必须初始化为缓冲区长度。
        let err = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("AppsUseLightTheme"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut _ as *mut _),
            Some(&mut cb),
        );
        !err.is_ok() || val == 0
    };
    SYSTEM_THEME.store(if dark { 2 } else { 1 }, Ordering::Relaxed);
    dark
}

/// Returns (working_set_mb, private_mb) for live performance telemetry in Settings.
///
/// 返回当前进程的内存占用（单位 MB）：第一项为工作集（物理内存实际占用），
/// 第二项为私有提交量（含已换出/保留的部分）。
///
/// 注意：这些数字包含 GPU 驱动映射的显存，因此在大量使用 D3D 时会明显偏高；
/// 取不到数据时返回 (0.0, 0.0)，调用方应把 0 视为"不可用"而非"零占用"。
pub fn get_process_memory_mb() -> (f32, f32) {
    unsafe {
        let mut pmc = PROCESS_MEMORY_COUNTERS_EX::default();
        // cb 字段必须预先填入结构体大小，否则 API 直接失败（这是 Win32 常见约定）。
        pmc.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if GetProcessMemoryInfo(
            GetCurrentProcess(),
            &mut pmc as *mut _ as *mut _,
            pmc.cb,
        )
        .is_ok()
        {
            let ws = pmc.WorkingSetSize as f32 / (1024.0 * 1024.0);
            let priv_b = pmc.PrivateUsage as f32 / (1024.0 * 1024.0);
            return (ws, priv_b);
        }
    }
    (0.0, 0.0)
}
