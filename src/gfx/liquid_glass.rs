//! 中文导读：D3D11「液态玻璃」全屏绘制 + DXGI 桌面复制(Desktop Duplication)背景采集。
//!
//! 渲染流程总览（本文件的核心链路）：
//! 1. `poll_desktop_backdrop` 通过 DXGI Desktop Duplication 抓取岛(pill)下方一小块桌面像素，
//!    拷进 `bg_tex`（B8G8R8A8_UNORM），作为像素着色器唯一采样的「背景」纹理。
//! 2. `render_to_swap_chain` / `render_to_rtv` 在交换链后备缓冲上清成全透明，然后只画一个
//!    **全屏三角形**：顶点着色器不使用任何顶点缓冲/输入布局，仅依据 `SV_VertexID` 生成覆盖
//!    整个画布的三个顶点（`Draw(3, 0)`），真正的形状完全由像素着色器按 SDF 决定。
//! 3. 像素着色器对每个像素求胶囊/圆角矩形的有符号距离(SDF)：形状外输出透明，形状内按
//!    倒角带(bevel)做 Snell 折射偏移去采样背景纹理，RGB 三通道给不同折射率形成色散，
//!    最后叠加上下不对称的高光(specular)描边，写回后备缓冲。
//! 4. 因为玻璃直接画在交换链后备缓冲上，所以必须早于 Direct2D 的 `BeginDraw()` 执行；
//!    画完要显式解绑 RTV/SRV，Direct2D 才能接管同一张目标纹理（见 `render_to_rtv` 末尾）。
//!
//! 资源生命周期：所有 GPU 对象都是惰性创建，`release_resources` 统一释放，切换材质或隐藏岛
//! 时调用，保证零常驻显存泄漏。
//!
//! Native Direct3D 11 Liquid Glass renderer + cropped DXGI Desktop Duplication backdrop capture.
//!
//! Optical SDF, squircle bevel refraction, chromatic dispersion, and dual-sided specular rim
//! lighting are ported from `liquid-rust` 0.2.6 (<https://github.com/al1h3n/liquid-rust>),
//! Copyright (c) 2026 al1h3n, dual-licensed under MIT OR Apache-2.0.
//!
//! Memory & performance architecture:
//! - Reuses `GpuContext::d3d_device` (zero secondary GPU device, zero wgpu/naga overhead).
//! - Precompiled SM 5.0 shader bytecode embedded via `build.rs` (zero runtime `d3dcompiler_47.dll`).
//! - Renders directly into the existing composition SwapChain back buffer before Direct2D paints
//!   foreground content (zero intermediate full-canvas output texture, zero extra blit).
//! - Cropped 64px-bucketed `B8G8R8A8_UNORM` backdrop texture (~0.6-1.4 MB) fed by non-blocking
//!   `IDXGIOutputDuplication::AcquireNextFrame(0)` with dirty-rect & move-rect intersection checks
//!   so desktop activity outside the island triggers zero GPU copies and zero redraws.
//! - Lazily allocated only when `GlassMaterial::LiquidGlass` is active and immediately released
//!   when switching materials or hiding the island.

use std::mem::size_of;
use std::time::{Duration, Instant};

use windows::core::{Interface, Result};
use windows::Win32::Foundation::{E_ACCESSDENIED, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RasterizerState, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BLEND_DESC, D3D11_BOX, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL,
    D3D11_COMPARISON_NEVER, D3D11_CPU_ACCESS_WRITE, D3D11_CULL_NONE, D3D11_FILL_SOLID,
    D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_WRITE_DISCARD,
    D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SAMPLER_DESC,
    D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC,
    D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    IDXGIDevice, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource, IDXGISwapChain1,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT,
};
use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;

use crate::config::{
    AppConfig, LIQUID_GLASS_BG_OPACITY_MAX, LIQUID_GLASS_BG_OPACITY_MIN,
    LIQUID_GLASS_REFRACTION_MAX, LIQUID_GLASS_REFRACTION_MIN, LIQUID_GLASS_SPECULAR_MAX,
    LIQUID_GLASS_SPECULAR_MIN,
};
use crate::gfx::GpuContext;
use crate::island::renderer::Rect;
use crate::logger;

/// 顶点着色器预编译字节码（SM 5.0）。
///
/// 这里必须是 `&[u8]`（bytes）而不是 `&str`：`.cso` 是 `D3DCompile`/`fxc` 产出的二进制
/// DXBC 容器，内部含任意非 UTF-8 字节与 `\0`，`create_vertex_shader` 也要求裸字节切片；
/// 若用 `str` 既无法通过 UTF-8 校验，也会丢失精确字节长度。
///
/// `concat!(env!("OUT_DIR"), "/liquid_glass_vs.cso")` 在**编译期**拼出构建目录下的绝对路径，
/// 由 `build.rs` 在构建阶段把 HLSL 编译成 `.cso`；`include_bytes!` 再在编译期把文件内容
/// 嵌进可执行文件，从而运行时完全不依赖 `d3dcompiler_47.dll`，也不需要磁盘 IO。
const VS_BYTECODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/liquid_glass_vs.cso"));
/// 像素着色器预编译字节码（折射 / 色散 / 高光的实际实现，见 `build.rs` 内置的 HLSL 源码）。
const PS_BYTECODE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/liquid_glass_ps.cso"));

/// Minimum retry interval after DXGI Desktop Duplication loses access (UAC, lock screen, fullscreen).
/// 桌面复制被系统临时收回（UAC 弹窗、锁屏、独显全屏）后的最小重试间隔，避免每帧都去撞失败。
const DDA_RETRY_BACKOFF: Duration = Duration::from_millis(500);

/// Extra margin (in DIP) captured around the active pill so strong edge bevel refraction (up to 100%)
/// outside the pill silhouette always samples genuine desktop pixels without clamping artifacts.
/// 抓取区域在 pill 之外额外留出的边距（DIP）：边缘倒角折射会采样到形状轮廓之外的像素，
/// 留足余量才能拿到真实桌面内容，否则采样会落到纹理边界被 clamp，出现拖影/拉伸伪影。
const CAPTURE_REACH_DIP: f32 = 48.0;

/// 液态玻璃的外观参数（由用户配置归一化而来，已 clamp 到合法区间）。
///
/// 该结构只在 CPU 侧用于组装常量缓冲，不直接上传到 GPU；字段均为标量，便于 `PartialEq`
/// 比较与拷贝。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LiquidGlassStyle {
    /// 当前是否深色主题：着色器据此选择叠加色的方向（深色是压暗，浅色是提亮）。
    pub is_dark: bool,
    /// 背景叠加层不透明度（0.0 = 完全透明只留折射，1.0 = 最厚）。
    pub bg_overlay_alpha: f32,
    /// 高光描边强度（上下不对称，顶部更亮）。
    pub specular_strength: f32,
    /// 折射强度（倒角处背景偏移量的缩放系数）。
    pub refraction_strength: f32,
}

/// 样式构造：把配置里的「开关 + 数值」折叠成着色器可直接使用的标量。
impl LiquidGlassStyle {
    /// 从应用配置构造样式。
    ///
    /// 返回：四项参数均已 clamp 到 `config` 模块声明的合法区间。
    ///
    /// 注意：当对应功能开关关闭时，强度被置为 0.0 而不是直接忽略——
    /// 这样着色器只需读常量，无需分支，也不会出现「关掉后仍有残留效果」。
    pub fn from_config(cfg: &AppConfig) -> Self {
        Self {
            is_dark: cfg.is_dark_effective(),
            bg_overlay_alpha: if cfg.liquid_glass_bg_enabled {
                cfg.liquid_glass_bg_opacity
                    .clamp(LIQUID_GLASS_BG_OPACITY_MIN, LIQUID_GLASS_BG_OPACITY_MAX)
            } else {
                0.0
            },
            specular_strength: if cfg.liquid_glass_specular_enabled {
                cfg.liquid_glass_specular_strength
                    .clamp(LIQUID_GLASS_SPECULAR_MIN, LIQUID_GLASS_SPECULAR_MAX)
            } else {
                0.0
            },
            refraction_strength: if cfg.liquid_glass_refraction_enabled {
                cfg.liquid_glass_refraction_strength
                    .clamp(LIQUID_GLASS_REFRACTION_MIN, LIQUID_GLASS_REFRACTION_MAX)
            } else {
                0.0
            },
        }
    }

    /// 测试专用：按主题取一组默认强度，作为断言基线（不读取用户配置）。
    #[cfg(test)]
    fn default_for_theme(is_dark: bool) -> Self {
        use crate::config::{
            LIQUID_GLASS_BG_OPACITY_DEFAULT, LIQUID_GLASS_REFRACTION_DEFAULT,
            LIQUID_GLASS_SPECULAR_DEFAULT,
        };
        Self {
            is_dark,
            bg_overlay_alpha: LIQUID_GLASS_BG_OPACITY_DEFAULT,
            specular_strength: LIQUID_GLASS_SPECULAR_DEFAULT,
            refraction_strength: LIQUID_GLASS_REFRACTION_DEFAULT,
        }
    }
}

/// 与 HLSL 像素着色器 `cbuffer GlassCB : register(b0)` 逐字节对应的常量缓冲。
///
/// **对齐铁律**：HLSL 常量缓冲以 16 字节(一个 `float4`)为寄存器槽位，成员既不跨槽也不会被
/// 编译器自动重排；Rust 侧 `#[repr(C)]` 只保证字段按声明顺序排列且各自对齐，并不会把结构体
/// 补齐到 16 的倍数。因此：
/// - 这里的 7 个字段必须**全部是 `[f32; 4]`**，总大小恰好 112 字节 = 7 槽，两侧布局一一对应；
/// - 若将来 HLSL 里出现非 `float4` 成员（如 `float3` + `float`、数组、`float2`），必须像
///   HLSL 规范要求的那样显式插入 `PAD0..PAD3` / `CURSOR_PAD` 之类的填充字段，用 `[f32; 4]`
///   或 `[f32; 2]` 占位，把后续成员推到正确的寄存器边界；否则 Rust 端紧凑排布与 HLSL 的槽位
///   排布会错位，表现是参数「串味」（例如折射强度跑进了高光分量）而不会报任何错误；
/// - `ByteWidth` 必须是 16 的整数倍，改动结构体后要同步核对 `build.rs` 中的 HLSL 定义。
///
/// 字段语义（顺序必须与 HLSL 一致）：
#[repr(C)]
#[derive(Clone, Copy, PartialEq)]
struct GlassConstants {
    /// (宽, 高, 1/宽, 1/高)：画布像素尺寸及其倒数，供 UV 换算。
    viewport: [f32; 4],
    /// (中心 x, 中心 y, 半宽, 半高)：pill 在画布像素坐标系中的位置与尺寸。
    pill_rect: [f32; 4],
    /// (圆角半径, 倒角深度, DPI 缩放, 形状类型标志)。
    shape_params: [f32; 4],
    /// (折射强度, 色散强度, 是否有背景纹理 0/1, 是否深色 0/1)。
    optics: [f32; 4],
    /// (背景叠加透明度, 高光强度, 内缘高光系数, 细描边系数)。
    lighting: [f32; 4],
    /// (光源方向 x, y, 画布原点→背景原点的像素偏移 x, 偏移 y)。
    light_offset: [f32; 4],
    /// (1/背景纹理宽, 1/背景纹理高, 有效宽, 有效高)：把 UV 换算到背景纹理实际有效区域。
    bg_metrics: [f32; 4],
}

/// 单次背景同步的结果，调用方据此决定是否需要重绘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackdropUpdate {
    /// 桌面像素确实变了，`bg_tex` 已更新，需要重绘玻璃。
    Updated,
    /// 桌面无变化（或本轮没有新帧），可跳过重绘。
    Unchanged,
    /// 采集不可用（无权限/多显卡/远程桌面等），调用方回退到半透明纯色方案。
    Unavailable,
}

/// 一次性创建并持有的不变管线状态集合；只在材质切换时重建，逐帧复用。
struct GlassPipeline {
    /// 全屏三角形顶点着色器（无输入布局）。
    vs: ID3D11VertexShader,
    /// 液态玻璃像素着色器。
    ps: ID3D11PixelShader,
    /// 动态常量缓冲（`b0`），每帧按需 `WRITE_DISCARD` 上传。
    cbuffer: ID3D11Buffer,
    /// 线性过滤 + CLAMP 寻址的采样器，防止折射采样越界时出现环绕。
    sampler: ID3D11SamplerState,
    /// 关闭剔除、开启 scissor 的光栅化状态（只需绘制 pill 所在矩形）。
    rasterizer: ID3D11RasterizerState,
    /// 关闭混合：着色器自己输出最终颜色（含预乘 alpha），无需固定管线再做一次混合。
    blend: ID3D11BlendState,
    /// 上一次成功上传的常量快照：与当前值相等时跳过 Map/Unmap，省掉一次映射与拷贝。
    last_cb: Option<GlassConstants>,
}

impl GlassPipeline {
    /// 创建全部管线对象。
    ///
    /// 参数：`device` 为共享的 `ID3D11Device`（来自 `GpuContext`，不新建第二个设备）。
    /// 返回：任一对象创建失败即整体失败，调用方会退化为半透明回退方案。
    ///
    /// 注意：常量缓冲用 DYNAMIC + CPU_ACCESS_WRITE，是为了配合每帧 `Map(WRITE_DISCARD)`；
    /// 若改成 DEFAULT 就只能靠 `UpdateSubresource` 更新，无法复用同一块映射内存。
    fn new(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            // 用内嵌字节码直接创建设备对象，运行时不调用 D3DCompile。
            let mut vs: Option<ID3D11VertexShader> = None;
            device.CreateVertexShader(VS_BYTECODE, None, Some(&mut vs))?;
            let vs = vs.unwrap();

            let mut ps: Option<ID3D11PixelShader> = None;
            device.CreatePixelShader(PS_BYTECODE, None, Some(&mut ps))?;
            let ps = ps.unwrap();

            // 常量缓冲：大小严格取结构体的字节长度（112B，天然是 16 的倍数），
            // DYNAMIC + CPU_ACCESS_WRITE 让每帧可以 Map(WRITE_DISCARD) 直接改写。
            let cb_desc = D3D11_BUFFER_DESC {
                ByteWidth: size_of::<GlassConstants>() as u32,
                Usage: D3D11_USAGE_DYNAMIC,
                BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
                CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
                ..Default::default()
            };
            let mut cbuffer: Option<ID3D11Buffer> = None;
            device.CreateBuffer(&cb_desc, None, Some(&mut cbuffer))?;
            let cbuffer = cbuffer.unwrap();

            // 采样器：三轴都用 CLAMP，因为折射 UV 会在形状边缘短暂越界，
            // 用 WRAP 会把对侧像素卷进来形成明显接缝。
            let samp_desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
                AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                ComparisonFunc: D3D11_COMPARISON_NEVER,
                MaxLOD: f32::MAX,
                ..Default::default()
            };
            let mut sampler: Option<ID3D11SamplerState> = None;
            device.CreateSamplerState(&samp_desc, Some(&mut sampler))?;
            let sampler = sampler.unwrap();

            // 光栅化：不剔除（全屏三角形绕序无意义）＋开 scissor，把像素着色器的执行范围
            // 限制在 pill 包围盒内；关掉深度裁剪免得顶点被裁到屏幕外时整片三角形消失。
            let rast_desc = D3D11_RASTERIZER_DESC {
                FillMode: D3D11_FILL_SOLID,
                CullMode: D3D11_CULL_NONE,
                ScissorEnable: true.into(),
                DepthClipEnable: false.into(),
                ..Default::default()
            };
            let mut rasterizer: Option<ID3D11RasterizerState> = None;
            device.CreateRasterizerState(&rast_desc, Some(&mut rasterizer))?;
            let rasterizer = rasterizer.unwrap();

            // 混合关闭：像素着色器输出的是已经合成好的预乘 alpha 颜色，
            // 交给固定管线再混一次会导致边缘出现双重叠加的暗边。
            let mut blend_desc = D3D11_BLEND_DESC::default();
            blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: false.into(),
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
                ..Default::default()
            };
            let mut blend: Option<ID3D11BlendState> = None;
            device.CreateBlendState(&blend_desc, Some(&mut blend))?;
            let blend = blend.unwrap();

            Ok(Self {
                vs,
                ps,
                cbuffer,
                sampler,
                rasterizer,
                blend,
                last_cb: None,
            })
        }
    }
}

/// 绑定到某一块显示输出的桌面复制器。
struct OutputDuplicator {
    /// DXGI Desktop Duplication 接口本身（`DuplicateOutput` 的产物）。
    duplication: IDXGIOutputDuplication,
    /// 该输出在虚拟桌面坐标系中的矩形，用于把窗口坐标换算成输出内局部坐标。
    desktop_rect: RECT,
}

/// RAII 守卫：`AcquireNextFrame` 成功后必须配对调用 `ReleaseFrame`。
///
/// DXGI 规定同一时刻只能持有一帧，忘记释放会导致后续 `AcquireNextFrame` 全部超时；
/// 而这个结构一旦离开作用域就会在 `Drop` 里自动释放，因此中间任何 `return`/`?` 提前退出
/// 都不会把帧「泄漏」在占用状态。
struct FrameGuard(IDXGIOutputDuplication);

impl Drop for FrameGuard {
    /// 析构即释放帧：与 `sync_backdrop_for_rect` 里的 `AcquireNextFrame` 严格配对。
    fn drop(&mut self) {
        unsafe {
            // 这里忽略错误：Drop 中无处上报，且释放失败通常意味着 duplication 已失效，
            // 上层会通过错误码重新走 `ensure_duplicator` 重建。
            let _ = self.0.ReleaseFrame();
        }
    }
}

/// Lazily-initialized D3D11 Liquid Glass renderer + cropped DXGI Desktop Duplication capturer.
/// 惰性初始化的液态玻璃渲染器：GPU 侧资源与桌面采集资源都按需创建、用完即释放。
pub struct LiquidGlassEngine {
    /// 共享设备的立即上下文（不新建设备，避免与 D2D 竞争）。
    d3d_ctx: Option<ID3D11DeviceContext>,
    /// 不变的管线状态集合（VS/PS/CB/Sampler/Rasterizer/Blend）。
    pipeline: Option<GlassPipeline>,
    /// 交换链后备缓冲的 RTV（`ResizeBuffers` 之前必须释放）。
    backbuffer_rtv: Option<ID3D11RenderTargetView>,
    /// 当前显示输出对应的桌面复制器。
    duplicator: Option<OutputDuplicator>,
    /// 采集失败后的退避截止时间，未到点前不再尝试重建。
    retry_after: Option<Instant>,
    /// 是否已经就「采集不可用」打过日志，避免每帧刷屏。
    logged_unavailable: bool,
    /// 裁剪后的桌面背景纹理（B8G8R8A8_UNORM）。
    bg_tex: Option<ID3D11Texture2D>,
    /// 背景纹理的着色器资源视图，作为 `t0` 供像素着色器采样。
    bg_srv: Option<ID3D11ShaderResourceView>,
    /// 背景纹理的实际尺寸（已按 128x64 分桶放大，可能大于有效区域）。
    bg_tex_size: (u32, u32),
    /// 背景纹理左上角对应的桌面坐标，用于画布坐标→纹理坐标的平移换算。
    bg_origin: (i32, i32),
    /// 背景纹理中真正有效的像素尺寸（≤ `bg_tex_size`）。
    bg_valid_size: (u32, u32),
    /// 是否有可采样的有效背景内容。
    has_valid_bg: bool,
    /// 上次抓取的区域，用于判断窗口/背景是否发生位移从而强制重抓。
    last_capture_rect: Option<RECT>,
    /// 复用的脏矩形缓冲，避免每帧分配。
    dirty_buf: Vec<RECT>,
    /// 复用的移动矩形缓冲，避免每帧分配。
    move_buf: Vec<DXGI_OUTDUPL_MOVE_RECT>,
}

impl LiquidGlassEngine {
    /// 构造一个空引擎：此阶段不接触 GPU，所有资源都在首次使用时惰性创建。
    pub fn new() -> Self {
        Self {
            d3d_ctx: None,
            pipeline: None,
            backbuffer_rtv: None,
            duplicator: None,
            retry_after: None,
            logged_unavailable: false,
            bg_tex: None,
            bg_srv: None,
            bg_tex_size: (0, 0),
            bg_origin: (0, 0),
            bg_valid_size: (0, 0),
            has_valid_bg: false,
            last_capture_rect: None,
            dirty_buf: Vec::new(),
            move_buf: Vec::new(),
        }
    }

    /// 是否仍持有任意 GPU/采集资源；用于外部判断是否已经彻底释放。
    pub fn is_active(&self) -> bool {
        self.pipeline.is_some()
            || self.duplicator.is_some()
            || self.bg_tex.is_some()
            || self.backbuffer_rtv.is_some()
    }

    /// Releases only the SwapChain back buffer RTV (must be called before `SwapChain::ResizeBuffers`).
    /// 只释放后备缓冲 RTV：交换链 Resize 前必须调用，其余资源保留以便继续绘制。
    pub fn release_swap_chain_target(&mut self) {
        self.backbuffer_rtv = None;
    }

    /// Releases all Liquid Glass GPU & duplication resources (called when switching away or hiding).
    /// 释放全部 GPU 与采集资源（切换材质/隐藏岛时调用），并清空两个元数据缓冲。
    pub fn release_resources(&mut self) {
        self.backbuffer_rtv = None;
        self.duplicator = None;
        self.bg_srv = None;
        self.bg_tex = None;
        self.bg_tex_size = (0, 0);
        self.bg_valid_size = (0, 0);
        self.has_valid_bg = false;
        self.last_capture_rect = None;
        self.pipeline = None;
        self.d3d_ctx = None;
        self.retry_after = None;
        self.logged_unavailable = false;
        self.dirty_buf.clear();
        self.dirty_buf.shrink_to_fit();
        self.move_buf.clear();
        self.move_buf.shrink_to_fit();
    }

    /// Holds the immediate context of the shared D3D11 device; cloned per call to avoid borrow conflicts.
    /// 取共享设备的立即上下文（首次调用时创建并缓存）。
    ///
    /// 返回 `None` 表示设备已失效，调用方应当放弃本帧而不是重试。
    fn ensure_context(&mut self, gpu: &GpuContext) -> Option<ID3D11DeviceContext> {
        if self.d3d_ctx.is_none() {
            self.d3d_ctx = unsafe { gpu.d3d_device.GetImmediateContext().ok() };
        }
        self.d3d_ctx.clone()
    }

    /// 确保管线已创建；返回 false 表示着色器初始化失败，本帧应跳过玻璃绘制。
    fn ensure_pipeline(&mut self, gpu: &GpuContext) -> bool {
        if self.pipeline.is_none() {
            match GlassPipeline::new(&gpu.d3d_device) {
                Ok(p) => self.pipeline = Some(p),
                Err(err) => {
                    logger::error("GFX", &format!("Liquid glass shader init failed: {err}"));
                    return false;
                }
            }
        }
        true
    }

    /// 确保后备缓冲的 RTV 已创建（`GetBuffer(0)` 拿到的纹理所有权仍归交换链）。
    ///
    /// 注意：窗口尺寸变化时交换链会 `ResizeBuffers`，此前必须调用
    /// `release_swap_chain_target` 把 RTV 放掉，否则 Resize 会因引用计数非零而失败。
    fn ensure_backbuffer_rtv(
        &mut self,
        gpu: &GpuContext,
        swap_chain: &IDXGISwapChain1,
    ) -> Option<ID3D11RenderTargetView> {
        if self.backbuffer_rtv.is_none() {
            unsafe {
                let tex: ID3D11Texture2D = swap_chain.GetBuffer(0).ok()?;
                let mut rtv: Option<ID3D11RenderTargetView> = None;
                gpu.d3d_device
                    .CreateRenderTargetView(&tex, None, Some(&mut rtv))
                    .ok()?;
                self.backbuffer_rtv = rtv;
            }
        }
        self.backbuffer_rtv.clone()
    }

    /// Invalidates the cached backdrop so the next poll forces a fresh crop copy
    /// (e.g. right after enabling `WDA_EXCLUDEFROMCAPTURE` or moving the island).
    pub fn invalidate_backdrop(&mut self) {
        self.has_valid_bg = false;
        self.last_capture_rect = None;
    }

    /// Queries the current island HWND screen rectangle and updates the cropped desktop backdrop
    /// texture tightly around the active pill rect (+ refraction reach) via non-blocking DXGI
    /// Desktop Duplication.
    ///
    /// Returns `BackdropUpdate::Updated` ONLY when desktop pixels behind the pill actually changed.
    pub fn poll_desktop_backdrop(
        &mut self,
        gpu: &GpuContext,
        hwnd: HWND,
        dpi: f32,
        pill_dip: Rect,
    ) -> BackdropUpdate {
        let mut win_rect = RECT::default();
        if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_err() {
            return BackdropUpdate::Unavailable;
        }
        if win_rect.right <= win_rect.left || win_rect.bottom <= win_rect.top {
            return BackdropUpdate::Unavailable;
        }
        // 把窗口内的 DIP 坐标换算成桌面像素坐标：先按 DPI 缩放，再叠加窗口左上角偏移。
        // 缩放系数下限取 1.0，避免某些高 DPI 场景下 dpi 上报异常把区域缩成 0 像素。
        let scale = (dpi / 96.0).max(1.0);
        let pill_screen = if pill_dip.w > 1.0 && pill_dip.h > 1.0 {
            RECT {
                left: win_rect.left + (pill_dip.x * scale).floor() as i32,
                top: win_rect.top + (pill_dip.y * scale).floor() as i32,
                right: win_rect.left + ((pill_dip.x + pill_dip.w) * scale).ceil() as i32,
                bottom: win_rect.top + ((pill_dip.y + pill_dip.h) * scale).ceil() as i32,
            }
        } else {
            win_rect
        };
        let reach_px = (CAPTURE_REACH_DIP * scale).ceil() as i32;
        self.sync_backdrop_for_rect(gpu, pill_screen, reach_px)
    }

    /// 按「窗口矩形 + 扩展边距」同步背景纹理。
    ///
    /// 参数：`win_rect` 为桌面坐标系下的目标区域；`reach_px` 为倒角折射需要的外扩像素数。
    /// 返回：见 `BackdropUpdate`。
    ///
    /// 流程：定位所在显示输出 → 非阻塞 AcquireNextFrame(0) → 判定脏/移动矩形是否与本区域相交
    /// → 相交才做一次 `CopySubresourceRegion` 的 GPU 间拷贝。桌面其它区域的活动不会产生任何
    /// 拷贝，也不会触发重绘。
    fn sync_backdrop_for_rect(
        &mut self,
        gpu: &GpuContext,
        win_rect: RECT,
        reach_px: i32,
    ) -> BackdropUpdate {
        let center_x = (win_rect.left + win_rect.right) / 2;
        let center_y = (win_rect.top + win_rect.bottom) / 2;

        if !self.ensure_duplicator(gpu, center_x, center_y) {
            return BackdropUpdate::Unavailable;
        }

        let Some(ctx) = self.ensure_context(gpu) else {
            return BackdropUpdate::Unavailable;
        };
        let Some((duplication, out_rect)) = self
            .duplicator
            .as_ref()
            .map(|dup| (dup.duplication.clone(), dup.desktop_rect))
        else {
            return BackdropUpdate::Unavailable;
        };

        let cap_rect = clamp_capture_rect(win_rect, reach_px, out_rect);
        if cap_rect.right <= cap_rect.left || cap_rect.bottom <= cap_rect.top {
            return BackdropUpdate::Unavailable;
        }
        let local_cap = RECT {
            left: cap_rect.left - out_rect.left,
            top: cap_rect.top - out_rect.top,
            right: cap_rect.right - out_rect.left,
            bottom: cap_rect.bottom - out_rect.top,
        };

        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // 已有有效背景时用 0ms 纯非阻塞探测，绝不阻塞 UI 线程；只有在还没有任何背景的
        // 首次（或刚失效）时才最多等一帧(16ms) 去拿首张桌面图像。
        let timeout_ms = if self.has_valid_bg { 0 } else { 16 };
        let acquire_hr = unsafe {
            duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };

        match acquire_hr {
            Ok(()) => {
                // 立即构造 RAII 守卫：本分支后面任何提前 return 都会自动 ReleaseFrame，
                // 保证与上面的 AcquireNextFrame 严格配对。
                let _guard = FrameGuard(duplication.clone());
                let rect_changed = self.last_capture_rect != Some(cap_rect);
                let must_copy = !self.has_valid_bg
                    || rect_changed
                    || frame_touches_rect(
                        &duplication,
                        &frame_info,
                        local_cap,
                        &mut self.dirty_buf,
                        &mut self.move_buf,
                    );
                if !must_copy {
                    return BackdropUpdate::Unchanged;
                }
                let Some(res) = resource else {
                    return BackdropUpdate::Unchanged;
                };
                let Ok(desktop_tex) = res.cast::<ID3D11Texture2D>() else {
                    return BackdropUpdate::Unchanged;
                };
                let valid_w = (cap_rect.right - cap_rect.left) as u32;
                let valid_h = (cap_rect.bottom - cap_rect.top) as u32;
                if !self.ensure_bg_texture(gpu, valid_w, valid_h) {
                    return BackdropUpdate::Unavailable;
                }
                let Some(bg_tex) = self.bg_tex.as_ref() else {
                    return BackdropUpdate::Unavailable;
                };
                // 用 D3D11_BOX 指定源纹理内的像素子矩形：只把背景纹理需要的这一块拷出来，
                // 而不是整屏拷贝（整屏 4K 一次约 33MB，裁剪后通常只有 0.6-1.4MB）。
                let src_box = D3D11_BOX {
                    left: local_cap.left as u32,
                    top: local_cap.top as u32,
                    front: 0,
                    right: local_cap.right as u32,
                    bottom: local_cap.bottom as u32,
                    back: 1,
                };
                unsafe {
                    // GPU→GPU 拷贝，目标偏移恒为 (0,0)，源区域由 src_box 限定；随后记录
                    // 背景原点与有效尺寸，供像素着色器做坐标换算。
                    ctx.CopySubresourceRegion(bg_tex, 0, 0, 0, 0, &desktop_tex, 0, Some(&src_box));
                }
                self.bg_origin = (cap_rect.left, cap_rect.top);
                self.bg_valid_size = (valid_w, valid_h);
                self.has_valid_bg = true;
                self.last_capture_rect = Some(cap_rect);
                BackdropUpdate::Updated
            }
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => BackdropUpdate::Unchanged,
            Err(err)
                if err.code() == DXGI_ERROR_ACCESS_LOST
                    || err.code() == DXGI_ERROR_SESSION_DISCONNECTED
                    || err.code() == E_ACCESSDENIED =>
            {
                if !self.logged_unavailable {
                    logger::warn(
                        "GFX",
                        &format!("Liquid glass DXGI duplication lost ({err}); retrying shortly"),
                    );
                    self.logged_unavailable = true;
                }
                self.duplicator = None;
                self.retry_after = Some(Instant::now() + DDA_RETRY_BACKOFF);
                BackdropUpdate::Unavailable
            }
            Err(err) => {
                if !self.logged_unavailable {
                    logger::warn("GFX", &format!("Liquid glass AcquireNextFrame failed: {err}"));
                    self.logged_unavailable = true;
                }
                self.duplicator = None;
                self.retry_after = Some(Instant::now() + DDA_RETRY_BACKOFF);
                BackdropUpdate::Unavailable
            }
        }
    }

    /// 确保存在与该点所在显示器绑定的桌面复制器。
    ///
    /// 参数：`center_x/center_y` 是桌面坐标（取 pill 中心），用来挑选输出。
    /// 返回：false 表示当前不可用（未到退避时间 / 枚举失败 / `DuplicateOutput` 被拒）。
    ///
    /// 注意：
    /// - `DuplicateOutput` 对同一输出同一进程只能成功一次，所以必须缓存复用，不能每次重建；
    /// - 岛移动到另一块显示器时要主动丢弃旧复制器并重新绑定；
    /// - 失败时记录 `retry_after`，避免每帧都去撞一次必失败的调用。
    fn ensure_duplicator(&mut self, gpu: &GpuContext, center_x: i32, center_y: i32) -> bool {
        if let Some(dup) = &self.duplicator {
            if point_in_rect(center_x, center_y, dup.desktop_rect) {
                return true;
            }
            // Island moved to a different monitor — rebind duplicator to the new output.
            // 岛已跨屏移动：丢弃旧复制器，并让缓存背景失效以便按新输出重新抓取。
            self.duplicator = None;
            self.has_valid_bg = false;
            self.last_capture_rect = None;
        }
        if let Some(retry_at) = self.retry_after {
            if Instant::now() < retry_at {
                return false;
            }
        }

        let Ok(dxgi_device) = gpu.d3d_device.cast::<IDXGIDevice>() else {
            return false;
        };
        let Ok(adapter) = (unsafe { dxgi_device.GetAdapter() }) else {
            return false;
        };

        // 枚举所有已连接桌面的输出：优先选「包含 pill 中心」的那块，
        // 若都不包含（例如坐标落在拼接屏的缝隙里）则退回第一个可用输出。
        let mut chosen: Option<(u32, IDXGIOutput1, RECT)> = None;
        let mut fallback: Option<(u32, IDXGIOutput1, RECT)> = None;
        let mut idx = 0u32;
        loop {
            let output = match unsafe { adapter.EnumOutputs(idx) } {
                Ok(o) => o,
                Err(err) if err.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(_) => break,
            };
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.AttachedToDesktop.as_bool() {
                    if let Ok(out1) = output.cast::<IDXGIOutput1>() {
                        let rect = desc.DesktopCoordinates;
                        if point_in_rect(center_x, center_y, rect) {
                            chosen = Some((idx, out1, rect));
                            break;
                        }
                        if fallback.is_none() {
                            fallback = Some((idx, out1, rect));
                        }
                    }
                }
            }
            idx += 1;
        }

        let Some((output_index, output1, desktop_rect)) = chosen.or(fallback) else {
            self.retry_after = Some(Instant::now() + DDA_RETRY_BACKOFF);
            return false;
        };

        match unsafe { output1.DuplicateOutput(&gpu.d3d_device) } {
            Ok(duplication) => {
                logger::info(
                    "GFX",
                    &format!(
                        "Liquid glass DXGI output duplication attached (output={}, rect={}x{} @ {},{})",
                        output_index,
                        desktop_rect.right - desktop_rect.left,
                        desktop_rect.bottom - desktop_rect.top,
                        desktop_rect.left,
                        desktop_rect.top
                    ),
                );
                self.duplicator = Some(OutputDuplicator {
                    duplication,
                    desktop_rect,
                });
                self.retry_after = None;
                self.logged_unavailable = false;
                true
            }
            Err(err) => {
                if !self.logged_unavailable {
                    logger::warn(
                        "GFX",
                        &format!("Liquid glass DuplicateOutput failed ({err}); using translucent fallback"),
                    );
                    self.logged_unavailable = true;
                }
                self.retry_after = Some(Instant::now() + DDA_RETRY_BACKOFF);
                false
            }
        }
    }

    /// 确保背景纹理至少能容纳 `min_w × min_h` 的有效像素。
    ///
    /// 尺寸按 128(宽)/64(高) 分桶向上取整，并且只有当现有纹理「装得下且不超过目标的两倍」
    /// 时才复用——这样拖动窗口尺寸连续变化时不会每帧重建纹理，避免反复分配显存。
    ///
    /// 返回：false 表示纹理创建失败（显存不足等），调用方应当回退到半透明方案。
    fn ensure_bg_texture(&mut self, gpu: &GpuContext, min_w: u32, min_h: u32) -> bool {
        let target_w = bucket_align(min_w.max(1), 128);
        let target_h = bucket_align(min_h.max(1), 64);
        let (cur_w, cur_h) = self.bg_tex_size;
        let fits = self.bg_tex.is_some()
            && cur_w >= min_w
            && cur_h >= min_h
            && cur_w <= target_w.saturating_mul(2)
            && cur_h <= target_h.saturating_mul(2);
        if fits {
            return true;
        }

        // 背景纹理只需能被采样，因此只要 BIND_SHADER_RESOURCE；使用 DEFAULT 用法
        // 是为了能被 CopySubresourceRegion 直接写入（DYNAMIC 纹理不能作为拷贝目标）。
        let desc = D3D11_TEXTURE2D_DESC {
            Width: target_w,
            Height: target_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        unsafe {
            let mut tex: Option<ID3D11Texture2D> = None;
            if gpu
                .d3d_device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .is_err()
            {
                return false;
            }
            let tex = tex.unwrap();
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            if gpu
                .d3d_device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .is_err()
            {
                return false;
            }
            self.bg_tex = Some(tex);
            self.bg_srv = srv;
            self.bg_tex_size = (target_w, target_h);
            true
        }
    }

    /// Renders the Liquid Glass capsule directly onto the SwapChain back buffer (clearing the
    /// back buffer to transparent first). Must be called BEFORE `dc.BeginDraw()` so Direct2D
    /// composites foreground icons, lyrics, and controls seamlessly over the glass surface.
    ///
    /// 参数：`swap_chain` 提供后备缓冲；`hwnd` 用于查询窗口在桌面上的位置（换算背景坐标）；
    /// 其余参数与 `render_to_rtv` 一致。
    /// 返回：false 表示画布尺寸为 0 或 RTV 创建失败。
    #[allow(clippy::too_many_arguments)]
    pub fn render_to_swap_chain(
        &mut self,
        gpu: &GpuContext,
        swap_chain: &IDXGISwapChain1,
        hwnd: HWND,
        canvas_w_px: u32,
        canvas_h_px: u32,
        dpi: f32,
        pill_dip: Rect,
        corner_r_dip: f32,
        style: LiquidGlassStyle,
    ) -> bool {
        if canvas_w_px == 0 || canvas_h_px == 0 {
            return false;
        }
        let mut win_rect = RECT::default();
        let win_origin = if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok() {
            (win_rect.left, win_rect.top)
        } else {
            (0, 0)
        };
        let Some(rtv) = self.ensure_backbuffer_rtv(gpu, swap_chain) else {
            return false;
        };
        self.render_to_rtv(
            gpu,
            &rtv,
            win_origin,
            canvas_w_px,
            canvas_h_px,
            dpi,
            pill_dip,
            corner_r_dip,
            style,
        )
    }

    /// 把液态玻璃画到给定 RTV 上（后备缓冲或测试用离屏纹理都走这里）。
    ///
    /// 参数：`win_origin` 是窗口左上角的桌面坐标，用于把画布坐标平移到背景纹理坐标；
    /// `canvas_w_px/canvas_h_px` 为像素画布尺寸；`pill_dip/corner_r_dip` 为 DIP 单位的位置与圆角；
    /// `style` 为归一化后的外观参数。
    /// 返回：false 表示管线或上下文不可用；true 表示本帧绘制成功（可能因 scissor 为空而什么都没画）。
    ///
    /// 注意：内部会先把整个后备缓冲清成全透明（(0,0,0,0)），因此必须在 Direct2D 绘制前景之前调用。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_to_rtv(
        &mut self,
        gpu: &GpuContext,
        rtv: &ID3D11RenderTargetView,
        win_origin: (i32, i32),
        canvas_w_px: u32,
        canvas_h_px: u32,
        dpi: f32,
        pill_dip: Rect,
        corner_r_dip: f32,
        style: LiquidGlassStyle,
    ) -> bool {
        if !self.ensure_pipeline(gpu) {
            return false;
        }
        let Some(ctx) = self.ensure_context(gpu) else {
            return false;
        };
        let Some(pipe) = self.pipeline.as_mut() else {
            return false;
        };

        let scale = (dpi / 96.0).max(0.5);
        let pill_x = pill_dip.x * scale;
        let pill_y = pill_dip.y * scale;
        let pill_w = (pill_dip.w * scale).max(2.0);
        let pill_h = (pill_dip.h * scale).max(2.0);
        let half_w = pill_w * 0.5;
        let half_h = pill_h * 0.5;
        let corner_r = (corner_r_dip * scale).min(half_w).min(half_h).max(0.0);
        // liquid-rust: depth clamped to half the shorter side so 28dp compact pills curve smoothly
        // while expanded 142dp cards keep a calm flat interior with a crisp 26dp refractive bevel.
        let depth_px = (26.0 * scale).min(half_w.min(half_h)).max(1.0);

        // 只有「背景有效 + SRV 存在 + 纹理尺寸非零」三者同时成立才允许采样，
        // 否则着色器会走纯色/叠加的回退路径。
        let has_bg = self.has_valid_bg && self.bg_srv.is_some() && self.bg_tex_size.0 > 0;
        let (inv_bg_w, inv_bg_h) = if has_bg {
            (
                1.0 / (self.bg_tex_size.0 as f32),
                1.0 / (self.bg_tex_size.1 as f32),
            )
        } else {
            (1.0, 1.0)
        };
        let canvas_to_bg_x = (win_origin.0 - self.bg_origin.0) as f32;
        let canvas_to_bg_y = (win_origin.1 - self.bg_origin.1) as f32;

        let refract_s = style.refraction_strength.clamp(0.0, 1.0);
        let spec_s = style.specular_strength.clamp(0.0, 1.0);
        let bg_alpha = style.bg_overlay_alpha.clamp(0.0, 1.0);

        // 组装常量缓冲：字段顺序/长度必须与 HLSL cbuffer 完全一致（见 GlassConstants 的说明）。
        let constants = GlassConstants {
            // 画布像素尺寸及其倒数，供着色器把像素坐标归一化成 UV。
            viewport: [
                canvas_w_px as f32,
                canvas_h_px as f32,
                1.0 / (canvas_w_px as f32),
                1.0 / (canvas_h_px as f32),
            ],
            // 传中心点 + 半宽高，着色器用「到中心的归一化距离」构造 SDF，
            // 比传四边更省一次加减，也便于按边长做各向异性缩放。
            pill_rect: [pill_x + half_w, pill_y + half_h, half_w, half_h],
            shape_params: [corner_r, depth_px, scale, 2.0],
            // Default 80% -> 1.16 refraction (noticeably richer than 0.72), 0% when toggle is off.
            optics: [
                refract_s * 1.45,
                refract_s * 0.28,
                if has_bg { 1.0 } else { 0.0 },
                if style.is_dark { 1.0 } else { 0.0 },
            ],
            // bg_overlay_alpha, specular_strength, top/bottom inner rim, top/bottom crisp hairline
            lighting: [bg_alpha, spec_s, spec_s * 0.20, spec_s * 0.22],
            // light_offset 的后两分量把「画布原点」平移到「背景纹理原点」：
            // 两者不一定重合（窗口在屏上移动后抓取区域会更新），差值就是采样需要的偏移。
            light_offset: [0.0, -1.0, canvas_to_bg_x, canvas_to_bg_y],
            bg_metrics: [
                inv_bg_w,
                inv_bg_h,
                self.bg_valid_size.0.max(1) as f32,
                self.bg_valid_size.1.max(1) as f32,
            ],
        };

        // Scissor 只覆盖 pill 包围盒（外扩 2px 兜住抗锯齿边）：硬件会直接裁掉外部像素，
        // 省下大量无用的像素着色器调用。
        let sc_left = (pill_x.floor() as i32 - 2).clamp(0, canvas_w_px as i32);
        let sc_top = (pill_y.floor() as i32 - 2).clamp(0, canvas_h_px as i32);
        let sc_right = ((pill_x + pill_w).ceil() as i32 + 2).clamp(sc_left, canvas_w_px as i32);
        let sc_bottom = ((pill_y + pill_h).ceil() as i32 + 2).clamp(sc_top, canvas_h_px as i32);

        unsafe {
            // 先清成全透明：玻璃之外的区域必须透出下层合成内容，而不是残留上一帧的颜色。
            ctx.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0]);
            if sc_right <= sc_left || sc_bottom <= sc_top {
                return true;
            }

            // 常量上传路径：只有参数真的变化时才做 Map → memcpy → Unmap。
            // `WRITE_DISCARD` 让驱动直接换一块新的 backing 存储，不等待 GPU 读完旧数据，
            // 因此这里不需要额外的同步；`last_cb` 去重则让「静止不掉帧」的场景完全跳过映射。
            if pipe.last_cb != Some(constants) {
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                if ctx
                    .Map(
                        &pipe.cbuffer,
                        0,
                        D3D11_MAP_WRITE_DISCARD,
                        0,
                        Some(&mut mapped),
                    )
                    .is_ok()
                {
                    // 按字节整块拷贝 112 字节结构体到映射地址；pData 按 16 字节对齐，
                    // 因此用一次 copy_nonoverlapping 比逐字段写更快也更不容易写错。
                    core::ptr::copy_nonoverlapping(
                        &constants as *const GlassConstants,
                        mapped.pData.cast::<GlassConstants>(),
                        1,
                    );
                    ctx.Unmap(&pipe.cbuffer, 0);
                    // 记录本帧已上传的常量，下一帧若参数相同可直接复用显存里的内容。
                    pipe.last_cb = Some(constants);
                }
            }

            let vp = D3D11_VIEWPORT {
                TopLeftX: 0.0,
                TopLeftY: 0.0,
                Width: canvas_w_px as f32,
                Height: canvas_h_px as f32,
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            let scissor = RECT {
                left: sc_left,
                top: sc_top,
                right: sc_right,
                bottom: sc_bottom,
            };

            // 绑定本帧所需的全部状态：注意 `IASetInputLayout(None)`——全屏三角形不读顶点缓冲，
            // 顶点位置完全由着色器按 SV_VertexID 在裁剪空间内直接生成。
            ctx.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);
            ctx.OMSetBlendState(&pipe.blend, None, u32::MAX);
            ctx.RSSetState(&pipe.rasterizer);
            ctx.RSSetViewports(Some(&[vp]));
            ctx.RSSetScissorRects(Some(&[scissor]));
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&pipe.vs, None);
            ctx.PSSetShader(&pipe.ps, None);
            ctx.PSSetConstantBuffers(0, Some(&[Some(pipe.cbuffer.clone())]));
            if has_bg {
                ctx.PSSetShaderResources(0, Some(&[self.bg_srv.clone()]));
            } else {
                ctx.PSSetShaderResources(0, Some(&[None]));
            }
            ctx.PSSetSamplers(0, Some(&[Some(pipe.sampler.clone())]));
            // 一次 Draw(3) 即完成整块玻璃：三个顶点构成覆盖整个 viewport 的大三角形，
            // 形状判定、折射、色散、高光全部在像素着色器里按 SDF 逐像素完成。
            ctx.Draw(3, 0);

            // Unbind RTV & SRV cleanly so Direct2D can immediately bind the same SwapChain target.
            // 顺序很关键：先解绑 SRV(PS t0) 再解绑 RTV，把 D3D11 对同一张纹理的读写占用彻底放开，
            // 之后 `dc.BeginDraw()` / `dc.SetTarget()` 才能接管这张后备缓冲；
            // 若漏掉任何一步，D2D 拿到的是「仍被 D3D 绑定中」的目标，轻则绘制丢失、重则设备错误。
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
        true
    }

    /// 测试专用：用一段 BGRA 像素直接填充背景纹理，绕过 DXGI 采集。
    ///
    /// 参数：`bgra` 长度必须恰好为 `width * height * 4`（断言校验）。
    /// 用于在单元测试里构造高对比度条纹背景，从而可量化地验证折射/高光是否生效。
    #[cfg(test)]
    pub(crate) fn set_test_backdrop_bgra(
        &mut self,
        gpu: &GpuContext,
        width: u32,
        height: u32,
        bgra: &[u8],
    ) {
        use std::ffi::c_void;
        use windows::Win32::Graphics::Direct3D11::D3D11_SUBRESOURCE_DATA;
        assert_eq!(bgra.len(), (width * height * 4) as usize);
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: bgra.as_ptr().cast::<c_void>(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        unsafe {
            let mut tex: Option<ID3D11Texture2D> = None;
            gpu.d3d_device
                .CreateTexture2D(&desc, Some(&init), Some(&mut tex))
                .expect("CreateTexture2D test backdrop");
            let tex = tex.unwrap();
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            gpu.d3d_device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .expect("CreateShaderResourceView test backdrop");
            self.bg_tex = Some(tex);
            self.bg_srv = srv;
            self.bg_tex_size = (width, height);
            self.bg_origin = (0, 0);
            self.bg_valid_size = (width, height);
            self.has_valid_bg = true;
        }
    }
}

/// 把 `v` 向上对齐到 `align` 的整数倍（`align` 必须非零）。
///
/// 用于把背景纹理尺寸按 128/64 分桶，减少尺寸抖动导致的重复分配。
fn bucket_align(v: u32, align: u32) -> u32 {
    let rem = v % align;
    if rem == 0 { v } else { v + (align - rem) }
}

/// 点是否落在矩形内（左闭右开，符合 Windows `RECT` 的惯例）。
///
/// 用来判断 pill 中心属于哪块显示输出。
fn point_in_rect(x: i32, y: i32, r: RECT) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

/// 两个矩形是否相交（严格不等号：仅共边不算相交，与 DXGI 脏矩形语义一致）。
fn rects_intersect(a: RECT, b: RECT) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

/// 把目标区域向外扩 `reach_px` 并裁剪到显示输出范围内。
///
/// 参数：`win_rect` 目标区域；`reach_px` 倒角折射需要的外扩像素；`out_rect` 输出边界。
/// 返回：可直接用于采集的桌面坐标矩形；若完全落在输出之外会得到空矩形（宽/高为 0）。
///
/// 注意：输出矩形允许负坐标（左侧副屏），因此这里用 `clamp` 而不是取 `max(0)`。
fn clamp_capture_rect(win_rect: RECT, reach_px: i32, out_rect: RECT) -> RECT {
    RECT {
        left: (win_rect.left - reach_px).clamp(out_rect.left, out_rect.right),
        top: (win_rect.top - reach_px).clamp(out_rect.top, out_rect.bottom),
        right: (win_rect.right + reach_px).clamp(out_rect.left, out_rect.right),
        bottom: (win_rect.bottom + reach_px).clamp(out_rect.top, out_rect.bottom),
    }
}

/// 判断本帧的元数据是否触及我们关心的采集区域。
///
/// 参数：`duplication` 用于拉取移动/脏矩形；`frame_info` 为本帧统计信息；
/// `local_cap` 为换算到输出局部坐标的采集区域；`dirty_buf`/`move_buf` 为复用缓冲。
/// 返回：true 表示需要重新拷贝背景；false 表示本帧可完全跳过（省下一次 GPU 拷贝）。
///
/// 判定顺序：先看移动矩形（新旧位置都算），再看脏矩形；元数据解析失败时保守地返回 true。
fn frame_touches_rect(
    duplication: &IDXGIOutputDuplication,
    frame_info: &DXGI_OUTDUPL_FRAME_INFO,
    local_cap: RECT,
    dirty_buf: &mut Vec<RECT>,
    move_buf: &mut Vec<DXGI_OUTDUPL_MOVE_RECT>,
) -> bool {
    if frame_info.LastPresentTime == 0 {
        // Pointer-only update without desktop image presentation.
        return false;
    }
    if frame_info.TotalMetadataBufferSize == 0 {
        return true;
    }

    unsafe {
        // 1. Check move rects (both destination and source regions).
        // 移动矩形：窗口/内容被搬动时，新位置和旧位置都会「变脏」，两侧都要判定。
        let move_cap = (frame_info.TotalMetadataBufferSize as usize)
            / size_of::<DXGI_OUTDUPL_MOVE_RECT>().max(1);
        if move_cap > 0 {
            if move_buf.len() < move_cap {
                // 只扩容不缩容：缓冲由引擎持有并在 `release_resources` 里统一释放，
                // 避免每帧重新分配元数据数组造成堆抖动。
                move_buf.resize(move_cap, DXGI_OUTDUPL_MOVE_RECT::default());
            }
            let mut required = 0u32;
            let buf_bytes = (move_buf.len() * size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
            if duplication
                .GetFrameMoveRects(buf_bytes, move_buf.as_mut_ptr(), &mut required)
                .is_ok()
            {
                let count = (required as usize) / size_of::<DXGI_OUTDUPL_MOVE_RECT>();
                for mv in &move_buf[..count.min(move_buf.len())] {
                    let dst = mv.DestinationRect;
                    if rects_intersect(dst, local_cap) {
                        return true;
                    }
                    let src = RECT {
                        left: mv.SourcePoint.x,
                        top: mv.SourcePoint.y,
                        right: mv.SourcePoint.x + (dst.right - dst.left),
                        bottom: mv.SourcePoint.y + (dst.bottom - dst.top),
                    };
                    if rects_intersect(src, local_cap) {
                        return true;
                    }
                }
            }
        }

        // 2. Check dirty rects.
        // 脏矩形：只有真正被重绘过的像素区域，逐个与采集区域求交。
        let dirty_cap = (frame_info.TotalMetadataBufferSize as usize) / size_of::<RECT>().max(1);
        if dirty_cap > 0 {
            if dirty_buf.len() < dirty_cap {
                dirty_buf.resize(dirty_cap, RECT::default());
            }
            let mut required = 0u32;
            let buf_bytes = (dirty_buf.len() * size_of::<RECT>()) as u32;
            if duplication
                .GetFrameDirtyRects(buf_bytes, dirty_buf.as_mut_ptr(), &mut required)
                .is_ok()
            {
                let count = (required as usize) / size_of::<RECT>();
                if count == 0 {
                    // No dirty rects despite LastPresentTime != 0 — conservatively skip only if move rects existed.
                    return false;
                }
                for &dirty in &dirty_buf[..count.min(dirty_buf.len())] {
                    if rects_intersect(dirty, local_cap) {
                        return true;
                    }
                }
                return false;
            }
        }
    }
    true
}

/// 单元测试模块：覆盖坐标裁剪、着色器光学效果验证，以及两个需要硬件的手动基准（默认 ignore）。
#[cfg(test)]
mod tests {
    use super::*;
    use crate::gfx::get_process_memory_mb;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE,
        D3D11_MAP_READ, D3D11_USAGE_STAGING,
    };

    /// 验证抓取矩形裁剪在负坐标显示器（左侧副屏）下依然正确，并顺带校验相交判定。
    #[test]
    fn capture_rect_clamps_to_output_including_negative_monitor_origins() {
        let out = RECT {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let win = RECT {
            left: -1200,
            top: 0,
            right: -520,
            bottom: 224,
        };
        let cap = clamp_capture_rect(win, 36, out);
        assert_eq!(cap.left, -1236);
        assert_eq!(cap.top, 0);
        assert_eq!(cap.right, -484);
        assert_eq!(cap.bottom, 260);

        assert!(rects_intersect(
            RECT { left: 10, top: 10, right: 50, bottom: 50 },
            RECT { left: 40, top: 40, right: 90, bottom: 90 }
        ));
        assert!(!rects_intersect(
            RECT { left: 10, top: 10, right: 40, bottom: 40 },
            RECT { left: 40, top: 40, right: 90, bottom: 90 }
        ));
    }

    /// 端到端验证像素着色器的光学行为：形状外透明、深色叠加变暗、顶部高光强于底部、
    /// 左右边缘无高光、且倒角折射确实让背景采样发生位移（用回读像素做量化断言）。
    #[test]
    fn liquid_glass_shader_refracts_bevel_and_lights_specular_rim() {
        let gpu = GpuContext::new().expect("gpu");
        let w = 320u32;
        let h = 120u32;
        // High-contrast vertical stripe backdrop (left half bright cyan, right half deep orange)
        // plus horizontal grid lines so bevel Snell refraction is measurably verifiable.
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for y in 0..h {
            for x in 0..w {
                let idx = ((y * w + x) * 4) as usize;
                let stripe = ((x / 16) + (y / 16)) % 2 == 0;
                if stripe {
                    bgra[idx] = 230; // B
                    bgra[idx + 1] = 170; // G
                    bgra[idx + 2] = 60; // R
                    bgra[idx + 3] = 255;
                } else {
                    bgra[idx] = 45;
                    bgra[idx + 1] = 95;
                    bgra[idx + 2] = 220;
                    bgra[idx + 3] = 255;
                }
            }
        }

        let mut engine = LiquidGlassEngine::new();
        engine.set_test_backdrop_bgra(&gpu, w, h, &bgra);

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let stage_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..rt_desc
        };

        let (rt_tex, rtv, stage_tex) = unsafe {
            let mut rt: Option<ID3D11Texture2D> = None;
            gpu.d3d_device.CreateTexture2D(&rt_desc, None, Some(&mut rt)).unwrap();
            let rt = rt.unwrap();
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            gpu.d3d_device.CreateRenderTargetView(&rt, None, Some(&mut rtv)).unwrap();
            let mut st: Option<ID3D11Texture2D> = None;
            gpu.d3d_device.CreateTexture2D(&stage_desc, None, Some(&mut st)).unwrap();
            (rt, rtv.unwrap(), st.unwrap())
        };

        let pill = Rect { x: 60.0, y: 20.0, w: 200.0, h: 80.0 };
        let ctx = unsafe { gpu.d3d_device.GetImmediateContext().unwrap() };
        let readback = |engine: &mut LiquidGlassEngine, style: LiquidGlassStyle| -> Vec<u8> {
            assert!(engine.render_to_rtv(&gpu, &rtv, (0, 0), w, h, 96.0, pill, 24.0, style));
            unsafe {
                ctx.CopyResource(&stage_tex, &rt_tex);
                let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
                ctx.Map(&stage_tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).unwrap();
                let mut out = vec![0u8; (w * h * 4) as usize];
                let src = std::slice::from_raw_parts(
                    mapped.pData.cast::<u8>(),
                    (mapped.RowPitch * h) as usize,
                );
                for y in 0..h as usize {
                    let row = &src[y * mapped.RowPitch as usize
                        ..y * mapped.RowPitch as usize + (w as usize) * 4];
                    out[y * (w as usize) * 4..(y + 1) * (w as usize) * 4].copy_from_slice(row);
                }
                ctx.Unmap(&stage_tex, 0);
                out
            }
        };
        let px_of = |buf: &[u8], x: u32, y: u32| -> [u8; 4] {
            let i = ((y * w + x) * 4) as usize;
            [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
        };
        let lum_of = |c: [u8; 4]| -> u32 { (c[0] as u32) + (c[1] as u32) + (c[2] as u32) };

        // 1. Dark mode default: outside transparent, dark overlay darkens center vs bg_overlay=0,
        //    top rim strictly brighter than bottom rim, and left/right edges get ZERO specular glare.
        let dark_default = readback(&mut engine, LiquidGlassStyle::default_for_theme(true));
        let dark_no_bg = readback(
            &mut engine,
            LiquidGlassStyle { bg_overlay_alpha: 0.0, ..LiquidGlassStyle::default_for_theme(true) },
        );
        let dark_no_spec = readback(
            &mut engine,
            LiquidGlassStyle { specular_strength: 0.0, ..LiquidGlassStyle::default_for_theme(true) },
        );

        assert_eq!(px_of(&dark_default, 10, 10), [0, 0, 0, 0]);
        assert_eq!(px_of(&dark_default, 55, 60), [0, 0, 0, 0]);
        assert_eq!(px_of(&dark_default, 160, 60)[3], 255);

        // Dark mode overlay must darken (NOT whiten!) the interior compared to bg_overlay_alpha=0.
        assert!(
            lum_of(px_of(&dark_default, 160, 60)) < lum_of(px_of(&dark_no_bg, 160, 60)),
            "dark overlay must darken interior: default={:?} vs no_bg={:?}",
            px_of(&dark_default, 160, 60),
            px_of(&dark_no_bg, 160, 60),
        );

        // Top specular contribution must be strictly brighter than bottom specular contribution.
        let top_delta = lum_of(px_of(&dark_default, 160, 20))
            .saturating_sub(lum_of(px_of(&dark_no_spec, 160, 20)));
        let bot_delta = lum_of(px_of(&dark_default, 160, 99))
            .saturating_sub(lum_of(px_of(&dark_no_spec, 160, 99)));
        assert!(
            top_delta > bot_delta && bot_delta > 0,
            "expected top_delta ({top_delta}) > bot_delta ({bot_delta}) > 0",
        );

        // Left & right mid-edges must have ZERO specular glare (identical with specular ON vs OFF).
        assert_eq!(
            px_of(&dark_default, 61, 60),
            px_of(&dark_no_spec, 61, 60),
            "left edge must not receive specular border highlight",
        );
        assert_eq!(
            px_of(&dark_default, 258, 60),
            px_of(&dark_no_spec, 258, 60),
            "right edge must not receive specular border highlight",
        );

        // Refraction 80% vs 0% must measurably bend the inner bevel across stripe boundaries.
        let no_refract = readback(
            &mut engine,
            LiquidGlassStyle { refraction_strength: 0.0, ..LiquidGlassStyle::default_for_theme(true) },
        );
        let displaced_pixels = (61..76u32)
            .filter(|&x| px_of(&dark_default, x, 60) != px_of(&no_refract, x, 60))
            .count();
        assert!(
            displaced_pixels > 0,
            "inner bevel refraction must displace background sampling across the bevel",
        );

        engine.release_resources();
        assert!(!engine.is_active());
    }

    /// 显存与帧耗时基准（默认 ignore，需真实 GPU）：先跑 600 帧暖机建立驱动基线，
    /// 再对同一 pill 连续渲染 1800 帧，统计私有内存增量与 p50/p95 耗时。
    #[test]
    #[ignore = "GPU hardware memory and frame-time benchmark"]
    fn benchmark_liquid_glass_gpu_memory_and_frame_time() {
        use crate::gfx::rgba;
        use windows::Win32::Graphics::Direct2D::Common::D2D_RECT_F;
        use windows::Win32::Graphics::Direct2D::{
            D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ROUNDED_RECT,
            D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
        };

        let gpu = GpuContext::new().expect("gpu");
        let dc = gpu.create_device_context(96.0).expect("dc");
        let w = 680u32;
        let h = 224u32;
        let d2d_target = gpu.create_offscreen_bitmap(&dc, w, h, 96.0).expect("d2d target");
        let brush = unsafe {
            dc.SetTarget(&d2d_target);
            dc.CreateSolidColorBrush(&rgba(0.055, 0.055, 0.065, 1.0), None)
                .unwrap()
        };
        let ctx = unsafe { gpu.d3d_device.GetImmediateContext().unwrap() };

        // Phase A: Warm up shared D3D11/D2D driver baseline (600 standard pill frames, matching Xiaoyu bench).
        for i in 0..600u32 {
            unsafe {
                dc.BeginDraw();
                dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: 240.0,
                            top: 10.0,
                            right: 440.0,
                            bottom: 38.0,
                        },
                        radiusX: 14.0,
                        radiusY: 14.0,
                    },
                    &brush,
                );
                let _ = dc.EndDraw(None, None);
                if i % 4 == 3 {
                    ctx.Flush();
                }
            }
        }
        unsafe { ctx.Flush() };

        let rt_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let (rt_tex, rtv) = unsafe {
            let mut rt: Option<ID3D11Texture2D> = None;
            gpu.d3d_device.CreateTexture2D(&rt_desc, None, Some(&mut rt)).unwrap();
            let rt = rt.unwrap();
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            gpu.d3d_device
                .CreateRenderTargetView(&rt, None, Some(&mut rtv))
                .unwrap();
            (rt, rtv.unwrap())
        };
        // Simulate an already-resident DWM desktop texture in VRAM (GPU-to-GPU CopySubresourceRegion).
        let desktop_tex = unsafe {
            let mut dt: Option<ID3D11Texture2D> = None;
            gpu.d3d_device.CreateTexture2D(&rt_desc, None, Some(&mut dt)).unwrap();
            dt.unwrap()
        };
        unsafe { ctx.Flush() };

        let (ws0, priv0) = get_process_memory_mb();
        let mut engine = LiquidGlassEngine::new();
        let m_bg = {
            assert!(engine.ensure_bg_texture(&gpu, 384, 128));
            let src_box = D3D11_BOX {
                left: 0,
                top: 0,
                front: 0,
                right: 384,
                bottom: 128,
                back: 1,
            };
            unsafe {
                ctx.CopySubresourceRegion(
                    engine.bg_tex.as_ref().unwrap(),
                    0,
                    0,
                    0,
                    0,
                    &desktop_tex,
                    0,
                    Some(&src_box),
                );
            }
            engine.bg_origin = (0, 0);
            engine.bg_valid_size = (384, 128);
            engine.has_valid_bg = true;
            get_process_memory_mb()
        };
        let _keep_rt = &rt_tex;
        let m_pipe = {
            assert!(engine.ensure_pipeline(&gpu));
            get_process_memory_mb()
        };
        let m_first = {
            let pill = Rect { x: 240.0, y: 10.0, w: 200.0, h: 28.0 };
            assert!(engine.render_to_rtv(
                &gpu,
                &rtv,
                (0, 0),
                w,
                h,
                96.0,
                pill,
                14.0,
                LiquidGlassStyle::default_for_theme(false),
            ));
            unsafe { ctx.Flush() };
            get_process_memory_mb()
        };
        eprintln!(
            "LIQUID_GLASS_STEPS base=({:.2},{:.2}) after_bg=({:+.2},{:+.2}) after_pipe=({:+.2},{:+.2}) after_1st_draw=({:+.2},{:+.2})",
            ws0, priv0,
            m_bg.0 - ws0, m_bg.1 - priv0,
            m_pipe.0 - ws0, m_pipe.1 - priv0,
            m_first.0 - ws0, m_first.1 - priv0,
        );

        let mut samples_us = Vec::with_capacity(1800);
        let mut snap_300 = (0.0, 0.0);
        let mut snap_900 = (0.0, 0.0);
        for frame in 0..1800u32 {
            let t = (frame as f32 * 0.02).sin() * 0.5 + 0.5;
            let pill_w = 196.0 + t * 130.0;
            let pill_h = 28.0 + t * 114.0;
            let pill = Rect {
                x: (680.0 - pill_w) * 0.5,
                y: 10.0,
                w: pill_w,
                h: pill_h,
            };
            let t0 = Instant::now();
            assert!(engine.render_to_rtv(
                &gpu,
                &rtv,
                (0, 0),
                w,
                h,
                96.0,
                pill,
                14.0 + t * 18.0,
                LiquidGlassStyle::default_for_theme(frame % 2 == 0),
            ));
            unsafe { ctx.Flush() };
            samples_us.push(t0.elapsed().as_secs_f64() * 1e6);
            if frame == 299 {
                snap_300 = get_process_memory_mb();
            } else if frame == 899 {
                snap_900 = get_process_memory_mb();
            }
        }
        let (ws_end, priv_end) = get_process_memory_mb();
        engine.release_resources();
        gpu.trim_gpu_memory();
        let (ws_rel, priv_rel) = get_process_memory_mb();
        samples_us.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let avg = samples_us.iter().sum::<f64>() / samples_us.len() as f64;
        let p50 = samples_us[samples_us.len() / 2];
        let p95 = samples_us[(samples_us.len() * 95) / 100];

        eprintln!(
            "LIQUID_GLASS_BENCH gpu={} ws_delta={:+.3}MB priv_delta={:+.3}MB after_rel=({:+.3}MB,{:+.3}MB) drift_priv={:+.3}MB avg={:.1}us p50={:.1}us p95={:.1}us",
            gpu.gpu_name,
            ws_end - ws0,
            priv_end - priv0,
            ws_rel - ws0,
            priv_rel - priv0,
            priv_end - snap_300.1,
            avg,
            p50,
            p95,
        );
        eprintln!(
            "LIQUID_GLASS_SNAPS base=({:.2},{:.2}) f300=({:.2},{:.2}) f900=({:.2},{:.2}) f1800=({:.2},{:.2})",
            ws0, priv0, snap_300.0, snap_300.1, snap_900.0, snap_900.1, ws_end, priv_end
        );
        assert!(priv_end - priv0 < 3.0, "memory delta exceeded 3 MB red line");
        assert!((priv_end - snap_300.1).abs() < 0.25, "memory leak detected");
    }

    /// 真实 DXGI 桌面复制联调（默认 ignore，需真实桌面会话）：跑 10 轮采集，
    /// 输出复制器是否附加、更新次数、背景纹理尺寸以及采集前后的内存增量。
    #[test]
    #[ignore = "Live DXGI Desktop Duplication hardware check"]
    fn benchmark_liquid_glass_dda_live_capture() {
        use windows::Win32::UI::HiDpi::{
            SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        unsafe {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        }
        let gpu = GpuContext::new().expect("gpu");
        let (ws0, priv0) = get_process_memory_mb();
        let mut engine = LiquidGlassEngine::new();
        let win_rect = RECT {
            left: 620,
            top: 0,
            right: 1300,
            bottom: 224,
        };
        let mut updated = 0u32;
        for _ in 0..10 {
            if engine.sync_backdrop_for_rect(&gpu, win_rect, 36) == BackdropUpdate::Updated {
                updated += 1;
            }
            std::thread::sleep(Duration::from_millis(16));
        }
        let (ws1, priv1) = get_process_memory_mb();
        let bg_size = engine.bg_tex_size;
        let has_bg = engine.has_valid_bg;
        let dup_attached = engine.duplicator.is_some();
        engine.release_resources();
        gpu.trim_gpu_memory();
        let (ws2, priv2) = get_process_memory_mb();
        eprintln!(
            "LIQUID_GLASS_DDA gpu={} dup_attached={} updated={} has_bg={} bg_tex={:?} active_delta=({:+.3}MB WS, {:+.3}MB Priv) after_release=({:+.3}MB WS, {:+.3}MB Priv)",
            gpu.gpu_name,
            dup_attached,
            updated,
            has_bg,
            bg_size,
            ws1 - ws0,
            priv1 - priv0,
            ws2 - ws0,
            priv2 - priv0,
        );
    }
}
