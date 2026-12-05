//! 桌面背景（Desktop Backdrop / Acrylic）合成层。
//!
//! 本模块负责「窗口背后那一层毛玻璃」：把 DWM 提供的实时桌面像素采样进来，
//! 经高斯模糊 + 饱和度调整后，再用一条几何路径裁成岛形（圆角胶囊 / 侧边轮廓），
//! 最终与上层的 Direct3D11/Direct2D 交换链内容合成为作者的窗口画面。
//!
//! 在渲染管线中的位置：
//!   `gfx` 层在启动时创建 [`CompositionHost`]（独立 DispatcherQueue + Compositor），
//!   再用 [`IslandCompositionSurface`] / [`WindowSwapChainComposition`] 把交换链包成
//!   `Windows.UI.Composition` 的可视树，插到 DWM 合成器上；上层绘制代码只需要照常
//!   往交换链渲染，背景模糊完全由合成器完成。
//!
//! 关键设计与坑：
//!   1. `Windows.UI.Composition` 的 `CreateHostBackdropBrush` 在 Win32 HWND 上必须
//!      先让 DWM 把该窗口当作「背景采样源」——Win11 走 `DWMWA_USE_HOSTBACKDROPBRUSH`，
//!      Win10（17763–19045）没有该属性，只能走未文档化的
//!      `user32!SetWindowCompositionAttribute` + `ACCENT_ENABLE_HOSTBACKDROP`。
//!      这条链路一旦失败，`CreateHostBackdropBrush` 仍返回 S_OK，但采到的是全透明
//!      表面——因此本模块用 `backdrop_unavailable` 显式记录失败并降级。
//!   2. Win10 上还有第二级降级：用 `ACCENT_ENABLE_ACRYLICBLURBEHIND` 让 DWM 直接
//!      画 Acrylic（`use_win10_swca_fallback`）。这条路径的材质在可视树之外，
//!      圆角裁切必须交给前景层自己处理，所以此时会主动放弃 `pill_clip`。
//!   3. 高斯模糊 / 饱和度不是 Win2D 提供的，而是自己实现
//!      `IGraphicsEffectD2D1Interop` 把 D2D 效果节点「冒充」成 WinRT 效果图节点，
//!      好处是零 Win2D 依赖、可在 C++/Rust 侧直接拼装效果图。
//!   4. 所有合成器对象（Compositor / Visual / Geometry）都要在创建它们的
//!      DispatcherQueue 线程上访问，故 [`CompositionHost`] 持有 controller 防其被回收。
use std::cell::RefCell;
use windows::core::{implement, s, IInspectable, Interface, Result, GUID, HSTRING, PCWSTR};
use windows::Foundation::Numerics::{Matrix3x2, Vector2};
use windows::Foundation::{IPropertyValue, PropertyValue};
use windows::Graphics::Effects::{
    IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectSource_Impl, IGraphicsEffect_Impl,
};
use windows::Graphics::{IGeometrySource2D, IGeometrySource2D_Impl};
use windows::System::DispatcherQueueController;
use windows::Win32::Foundation::{BOOL, E_NOTIMPL, HWND};
use windows::Win32::Graphics::Direct2D::Common::D2D1_BORDER_MODE_HARD;
use windows::Win32::Graphics::Direct2D::{
    CLSID_D2D1GaussianBlur, CLSID_D2D1Saturation, ID2D1Factory, ID2D1Geometry,
    D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED,
    D2D1_GAUSSIANBLUR_PROP_BORDER_MODE, D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION,
    D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION, D2D1_SATURATION_PROP_SATURATION,
};
use windows::Win32::Graphics::Dwm::{
    DwmExtendFrameIntoClientArea, DwmSetWindowAttribute, DWMWA_USE_HOSTBACKDROPBRUSH,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain1;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::System::WinRT::Composition::{ICompositorDesktopInterop, ICompositorInterop};
use windows::Win32::System::WinRT::Graphics::Direct2D::{
    IGeometrySource2DInterop, IGeometrySource2DInterop_Impl,
    IGraphicsEffectD2D1Interop, IGraphicsEffectD2D1Interop_Impl, GRAPHICS_EFFECT_PROPERTY_MAPPING,
    GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT,
};
use windows::Win32::System::WinRT::{
    CreateDispatcherQueueController, DispatcherQueueOptions, DQTAT_COM_NONE, DQTYPE_THREAD_CURRENT,
};
use windows::Win32::UI::Controls::MARGINS;
use windows::UI::Composition::Desktop::DesktopWindowTarget;
use windows::UI::Composition::{
    CompositionBorderMode, CompositionEffectBrush, CompositionEffectSourceParameter,
    CompositionGeometricClip, CompositionPath, CompositionPathGeometry,
    CompositionRoundedRectangleGeometry, Compositor, ContainerVisual,
    SpriteVisual,
};

/// 把 Direct2D 的 `ID2D1Geometry` 包装成 WinRT 的 `IGeometrySource2D`。
///
/// `CompositionPath::Create` 只接受 WinRT 几何源，而本项目的路径（岛屿侧边轮廓）
/// 是 Direct2D 直接生成的，因此需要这层适配。字段是裸的 D2D 几何对象，
/// 由 COM 引用计数管理生命周期，`clone()` 只是加一次引用。
#[implement(IGeometrySource2D, IGeometrySource2DInterop)]
struct GeometrySource(ID2D1Geometry);

// 不用实现 `IGeometrySource2D` 的任何方法：合成器只通过 Interop 接口取几何。
impl IGeometrySource2D_Impl for GeometrySource_Impl {}

impl IGeometrySource2DInterop_Impl for GeometrySource_Impl {
    /// 直接返回内部持有的 D2D 几何（add-ref 后交给调用方）。
    fn GetGeometry(&self) -> Result<ID2D1Geometry> {
        Ok(self.0.clone())
    }

    /// 不支持「用指定工厂重建几何」这条路径，返回 E_NOTIMPL 即可，
    /// 合成器会退回到 `GetGeometry`。
    fn TryGetGeometryUsingFactory(&self, _: Option<&ID2D1Factory>) -> Result<ID2D1Geometry> {
        Err(E_NOTIMPL.into())
    }
}

use crate::config::{GlassMaterial, ACRYLIC_BLUR_MAX, ACRYLIC_BLUR_MIN};
use crate::gfx::windows_version;
use crate::logger;

// --- Windows 10 SetWindowCompositionAttribute Acrylic Fallback ---

/// `SetWindowCompositionAttribute(WCA_ACCENT_POLICY)` 的负载结构，布局必须与
/// user32 内部的 `ACCENT_POLICY` 完全一致（16 字节，见文件末尾的 ABI 测试）。
#[repr(C)]
struct AccentPolicy {
    /// 强调状态，取值见下面的 `ACCENT_*` 常量。
    accent_state: u32,
    /// 附加标志位。Acrylic 路径传 2，其余传 0（未文档化，实测值）。
    accent_flags: u32,
    /// 着色（tint）颜色，字节序为 AABBGGRR。
    gradient_color: u32, // AABBGGRR
    /// 动画 ID，非动画场景固定为 0。
    animation_id: u32,
}

/// `SetWindowCompositionAttribute` 的入参结构：属性 ID + 负载指针 + 负载字节数。
#[repr(C)]
struct WindowCompositionAttribData {
    /// 属性 ID，本模块只用 `WCA_ACCENT_POLICY`。
    attrib: u32,
    /// 指向 `AccentPolicy` 的裸指针，调用期间必须保持有效。
    pv_data: *mut core::ffi::c_void,
    /// 负载大小（字节）。
    cb_data: usize,
}

// WCA_ACCENT_POLICY 是 user32 未文档化枚举中的固定值，各 Windows 版本一致。
const WCA_ACCENT_POLICY: u32 = 19;
// 关闭强调效果（恢复 DWM 默认绘制）。
const ACCENT_DISABLED: u32 = 0;
// Win10 原生 Acrylic：由 DWM 自己模糊窗口背后内容并叠加 tint。
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
// 仅开启「采样宿主背景」，不改变窗口材质；供 CreateHostBackdropBrush 取像素。
const ACCENT_ENABLE_HOSTBACKDROP: u32 = 5;

/// 调用未文档化的 `user32!SetWindowCompositionAttribute`，设置窗口的 Accent 策略。
///
/// 参数：
/// - `hwnd`：目标窗口（必须属于当前进程）。
/// - `accent_state`：`ACCENT_*` 常量之一。
/// - `accent_flags`：`AccentPolicy.accent_flags` 的原始值。
/// - `gradient_color`：AABBGGRR 格式的 tint 颜色。
///
/// 返回：Win32 调用返回非 0 视为成功；找不到 user32 或导出函数时返回 `false`。
/// 注意：该 API 未公开，未来 Windows 版本可能失效，调用方必须准备降级路径。
fn set_window_accent_policy(
    hwnd: HWND,
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
) -> bool {
    // SAFETY: `WindowCompositionAttribData` / `AccentPolicy` 均按 `#[repr(C)]` 与
    // user32 内部结构对齐；`data` 与 `policy` 在整个调用期间都活在栈上，
    // 因此裸指针不会悬垂。函数指针签名按 Win32 声明 `extern "system"` 转写。
    unsafe {
        // 动态取函数指针而非静态导入，避免在不支持的系统上加载失败。
        let Ok(user32) = GetModuleHandleA(s!("user32.dll")) else {
            return false;
        };
        let Some(proc_fn) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) else {
            return false;
        };
        let set_wca: extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32 =
            std::mem::transmute(proc_fn);
        let mut policy = AccentPolicy {
            accent_state,
            accent_flags,
            gradient_color,
            animation_id: 0,
        };
        let mut data = WindowCompositionAttribData {
            attrib: WCA_ACCENT_POLICY,
            pv_data: &mut policy as *mut _ as *mut core::ffi::c_void,
            cb_data: std::mem::size_of::<AccentPolicy>(),
        };
        set_wca(hwnd, &mut data) != 0
    }
}

/// Enables or disables Windows 10 HostBackdrop sampling (`ACCENT_ENABLE_HOSTBACKDROP`)
/// so `Compositor::CreateHostBackdropBrush` receives live desktop pixels on Win32 HWNDs
/// (Windows 10 1809–22H2 / Build 17763–19045, where `DWMWA_USE_HOSTBACKDROPBRUSH` does not exist).
///
/// 中文说明：Win10 专属开关。开启后 DWM 才会把该窗口背后的桌面内容
/// 「让渡」给 `CreateHostBackdropBrush` 采样；关闭则恢复默认（避免残留合成开销）。
/// 返回 `true` 表示 user32 调用成功，但并不保证采样器一定有内容。
pub fn set_win10_host_backdrop(hwnd: HWND, enable: bool) -> bool {
    set_window_accent_policy(
        hwnd,
        if enable {
            ACCENT_ENABLE_HOSTBACKDROP
        } else {
            ACCENT_DISABLED
        },
        0,
        0,
    )
}

/// Enables or disables Windows 10 native Acrylic blur via `user32!SetWindowCompositionAttribute`.
///
/// 中文说明：Win10 的第二级降级方案。此时模糊由 DWM 在窗口外部完成，
/// 本模块的可视树里不再有 HostBackdrop 采样器，因此圆角裁剪也需要放弃。
///
/// 参数：
/// - `tint_abgr`：AABBGGRR 格式的叠加色；alpha 为 0 时会被强制补成 0x01，
///   否则 Win10 DWM 会直接忽略整个 Acrylic 请求（见下方注释）。
///
/// 返回：user32 调用是否成功。
pub fn set_win10_swca_acrylic(hwnd: HWND, enable: bool, tint_abgr: u32) -> bool {
    // Win10 DWM ignores ACCENT_ENABLE_ACRYLICBLURBEHIND when the alpha byte is 0x00.
    let safe_tint = if enable && (tint_abgr & 0xFF00_0000) == 0 {
        tint_abgr | 0x0100_0000
    } else {
        tint_abgr
    };
    set_window_accent_policy(
        hwnd,
        if enable {
            ACCENT_ENABLE_ACRYLICBLURBEHIND
        } else {
            ACCENT_DISABLED
        },
        // flags=2 是未文档化的「启用 blur 组」标志，非 2 时 Win10 不生效。
        if enable { 2 } else { 0 },
        if enable { safe_tint } else { 0 },
    )
}

/// Checks whether Windows "Transparency effects" (`EnableTransparency`) is enabled.
///
/// 中文说明：读 `HKCU\...\Themes\Personalize\EnableTransparency`。
/// 用户关闭「透明效果」时，DWM 会跳过全部模糊合成，Acrylic 看起来像一块实心色板——
/// 这里只用于打日志提醒，不做任何功能开关。
/// 返回：注册表读失败时视为「已开启」（`val` 默认 1），避免误报。
fn system_transparency_enabled() -> bool {
    use windows::core::w;
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    // SAFETY: 输出缓冲区是栈上的 `u32`，`cb` 已按实际字节数初始化，
    // API 只会写入至多 `cb` 字节；路径字符串均为 `w!` 生成的静态宽字符。
    unsafe {
        let mut val: u32 = 1;
        let mut cb: u32 = std::mem::size_of::<u32>() as u32;
        let err = RegGetValueW(
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize"),
            w!("EnableTransparency"),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut _ as *mut _),
            Some(&mut cb),
        );
        !err.is_ok() || val != 0
    }
}

// --- Custom Zero-Win2D Direct2D Effect Graph Nodes for Windows.UI.Composition ---

// 下面的两个节点是「手写的 D2D 效果图节点」：Composition 在构建效果图时会通过
// `IGraphicsEffectD2D1Interop` 询问「你对应哪个 D2D 内置效果（CLSID）」
// 「第 n 个属性是什么」，据此把它翻译成 D2D 效果图。
// 这样无需引入 Win2D，就能直接拿到 `CLSID_D2D1GaussianBlur` / `CLSID_D2D1Saturation`。
/// 高斯模糊效果节点，供 `build_host_backdrop_brush` 拼装 HostBackdrop 效果图。
///
/// 暴露 3 个属性（顺序与 `GetProperty` 的 index 严格对应）：
/// `BlurAmount`（标准偏差）、`Optimization`、`BorderMode`。
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct BlurEffectNode {
    /// 效果名，Composition 用它来区分效果图里的各个节点。
    name: RefCell<HSTRING>,
    /// 上游输入（HostBackdrop 源参数，或另一个效果）。
    source: IGraphicsEffectSource,
    /// 高斯模糊的标准偏差（DIP），越大越糊。
    blur_amount: f32,
}

// 该节点没有自定义的源枚举逻辑，空的 Source 实现即可。
impl IGraphicsEffectSource_Impl for BlurEffectNode_Impl {}

impl IGraphicsEffect_Impl for BlurEffectNode_Impl {
    /// 读取效果名（`RefCell` 是因为 WinRT 侧只给 `&self`）。
    fn Name(&self) -> Result<HSTRING> {
        Ok(self.name.borrow().clone())
    }
    /// 覆盖效果名。
    fn SetName(&self, name: &HSTRING) -> Result<()> {
        *self.name.borrow_mut() = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for BlurEffectNode_Impl {
    /// 声明底层 D2D 效果类型为高斯模糊。
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(CLSID_D2D1GaussianBlur)
    }

    /// 把 Composition 侧的属性名映射到 D2D 的属性索引。
    ///
    /// `name` 是 `PCWSTR` 裸指针，必须先拷成 `HSTRING` 才能安全比较；
    /// 未知属性返回 `E_INVALIDARG`，Composition 会把它当作非法效果图。
    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        // SAFETY: `name` 由 Composition 保证是合法的 NUL 结尾宽字符串，仅在本次调用内有效。
        let s = unsafe { name.to_string().unwrap_or_default() };
        // SAFETY: `index` / `mapping` 是调用方提供的有效可写指针（WinRT 约定）。
        unsafe {
            match s.as_str() {
                "BlurAmount" => {
                    *index = D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32;
                    *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                    Ok(())
                }
                "Optimization" => {
                    *index = D2D1_GAUSSIANBLUR_PROP_OPTIMIZATION.0 as u32;
                    *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                    Ok(())
                }
                "BorderMode" => {
                    *index = D2D1_GAUSSIANBLUR_PROP_BORDER_MODE.0 as u32;
                    *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                    Ok(())
                }
                _ => Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_INVALIDARG,
                )),
            }
        }
    }

    /// 属性总数：BlurAmount / Optimization / BorderMode。
    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(3)
    }

    /// 按索引返回属性值。索引顺序必须与 `GetNamedPropertyMapping` 的返回值一致，
    /// 否则 Composition 取到的参数会错位。
    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        let val: IInspectable = match index {
            // 0 -> 标准偏差（与上面 PS 属性映射对应）。
            0 => PropertyValue::CreateSingle(self.blur_amount)?,
            // 1 -> 优化级别：BALANCED 在质量与耗时之间折中（动画场景每帧都要重建效果图）。
            1 => PropertyValue::CreateUInt32(D2D1_GAUSSIANBLUR_OPTIMIZATION_BALANCED.0 as u32)?,
            // 2 -> 边缘模式：HARD 不向外扩散采样，避免窗口边缘出现暗边。
            2 => PropertyValue::CreateUInt32(D2D1_BORDER_MODE_HARD.0 as u32)?,
            _ => {
                return Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_INVALIDARG,
                ))
            }
        };
        val.cast()
    }

    /// 返回第 `index` 个输入源；本节点只有一个输入。
    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(windows::core::Error::from(
                windows::Win32::Foundation::E_INVALIDARG,
            ))
        }
    }

    /// 输入源数量固定为 1。
    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

/// 饱和度调整效果节点，接在模糊之后做一次轻微的色彩收敛。
///
/// 只有 1 个属性 `Saturation`（1.0 = 原样，<1 降低饱和度），用于把
/// 桌面背景的艳色压下去，让 Acrylic 材质看起来更「玻璃」而不是「彩色玻璃」。
#[implement(IGraphicsEffect, IGraphicsEffectSource, IGraphicsEffectD2D1Interop)]
struct SaturationEffectNode {
    /// 效果名，在效果图中唯一。
    name: RefCell<HSTRING>,
    /// 上游输入（通常是 `BlurEffectNode`）。
    source: IGraphicsEffectSource,
    /// 饱和度倍率，1.0 为不变。
    saturation: f32,
}

impl IGraphicsEffectSource_Impl for SaturationEffectNode_Impl {}

impl IGraphicsEffect_Impl for SaturationEffectNode_Impl {
    /// 读取效果名。
    fn Name(&self) -> Result<HSTRING> {
        Ok(self.name.borrow().clone())
    }
    /// 覆盖效果名。
    fn SetName(&self, name: &HSTRING) -> Result<()> {
        *self.name.borrow_mut() = name.clone();
        Ok(())
    }
}

impl IGraphicsEffectD2D1Interop_Impl for SaturationEffectNode_Impl {
    /// 声明底层 D2D 效果类型为饱和度调整。
    fn GetEffectId(&self) -> Result<GUID> {
        Ok(CLSID_D2D1Saturation)
    }

    /// 唯一属性 `Saturation` 映射到 D2D 的饱和度属性；其余名字一律拒绝。
    fn GetNamedPropertyMapping(
        &self,
        name: &PCWSTR,
        index: *mut u32,
        mapping: *mut GRAPHICS_EFFECT_PROPERTY_MAPPING,
    ) -> Result<()> {
        // SAFETY: `name` 是 Composition 传入的合法宽字符串，作用域仅限本次调用。
        let s = unsafe { name.to_string().unwrap_or_default() };
        // SAFETY: `index` / `mapping` 由调用方保证可写。
        unsafe {
            if s == "Saturation" {
                *index = D2D1_SATURATION_PROP_SATURATION.0 as u32;
                *mapping = GRAPHICS_EFFECT_PROPERTY_MAPPING_DIRECT;
                Ok(())
            } else {
                Err(windows::core::Error::from(
                    windows::Win32::Foundation::E_INVALIDARG,
                ))
            }
        }
    }

    fn GetPropertyCount(&self) -> Result<u32> {
        Ok(1)
    }

    fn GetProperty(&self, index: u32) -> Result<IPropertyValue> {
        if index == 0 {
            let val = PropertyValue::CreateSingle(self.saturation)?;
            val.cast()
        } else {
            Err(windows::core::Error::from(
                windows::Win32::Foundation::E_INVALIDARG,
            ))
        }
    }

    fn GetSource(&self, index: u32) -> Result<IGraphicsEffectSource> {
        if index == 0 {
            Ok(self.source.clone())
        } else {
            Err(windows::core::Error::from(
                windows::Win32::Foundation::E_INVALIDARG,
            ))
        }
    }

    fn GetSourceCount(&self) -> Result<u32> {
        Ok(1)
    }
}

/// Manages Windows.UI.Composition visual tree for real-time shaped Desktop Backdrop Blur + D2D SwapChain.
///
/// 中文说明：合成器宿主。持有一个绑定到当前线程的 `DispatcherQueueController`，
/// 用它创建 `Compositor`；所有 Visual / Geometry / Brush 都必须在这个队列线程上创建和使用。
/// 该结构通常与进程同寿命（放在 App 状态里），控制器被 drop 会导致整棵可视树失效。
pub struct CompositionHost {
    /// 保持 DispatcherQueue 存活；进程退出时才会真正释放，故加下划线避免 unused 警告。
    _dispatcher: DispatcherQueueController,
    /// 对外暴露的合成器，用于创建可视树、效果图与背景采样刷。
    pub compositor: Compositor,
}

impl CompositionHost {
    /// 为当前线程创建一个 Composition 宿主。
    ///
    /// 返回：成功时包含新 `Compositor`；创建 DispatcherQueue 失败（例如线程已绑定了
    /// 不兼容的 COM apartment）会直接向上传播 HRESULT。
    pub fn new() -> Result<Self> {
        let options = DispatcherQueueOptions {
            dwSize: std::mem::size_of::<DispatcherQueueOptions>() as u32,
            // 绑定到「当前」线程：后续所有 Composition 调用都必须在同一线程。
            threadType: DQTYPE_THREAD_CURRENT,
            // 不初始化 COM apartment，由宿主程序自行管理。
            apartmentType: DQTAT_COM_NONE,
        };
        // SAFETY: `options` 已正确填充 `dwSize`，是 WinRT 要求的入参形式。
        let dispatcher = unsafe { CreateDispatcherQueueController(options)? };
        let compositor = Compositor::new()?;
        Ok(Self {
            _dispatcher: dispatcher,
            compositor,
        })
    }
}

/// A window's composed visual stack:
///   [0] backdrop_visual (HostBackdropBrush -> GaussianBlur -> Saturation, clipped to animated rounded pill)
///   [1] content_visual  (Direct3D 11 / Direct2D premultiplied SwapChain on top)
///
/// 中文说明：主岛（悬浮胶囊）背后的合成表面。可视树只有两层：
/// 底层负责「实时桌面背景 + 模糊 + 饱和度」，并按当前胶囊形状做几何裁切；
/// 上层是应用程序自己的交换链内容，保持原样叠在背景之上。
/// 圆角裁切优先加在 `root` 上（一次裁切即同时作用于两层），
/// 只有在根节点不支持时才对 `backdrop_visual` 单独裁切。
pub struct IslandCompositionSurface {
    /// 宿主窗口句柄，Win10 的 SWCA / HostBackdrop 开关都需要它。
    hwnd: HWND,
    /// 桌面窗口目标；持有它才能让可视树挂到 DWM 上，drop 即解绑。
    _target: DesktopWindowTarget,
    /// 可视树根节点（ContainerVisual），承载背景层与内容层。
    _root: ContainerVisual,
    /// 背景层：铺一张 HostBackdrop 效果刷，负责显示模糊后的桌面。
    backdrop_visual: SpriteVisual,
    /// 胶囊形圆角矩形几何，随窗口动画逐帧改 offset/size/圆角半径。
    pill_clip_geom: CompositionRoundedRectangleGeometry,
    /// 由 `pill_clip_geom` 生成的可视裁切对象。
    pill_clip: CompositionGeometricClip,
    /// 侧边轮廓裁切：(裁切对象, 路径几何, 上次使用的缩放)；
    /// 缩放缓存用于避免每帧重复设置变换矩阵。`None` 表示当前用胶囊裁切。
    side_clip: Option<(CompositionGeometricClip, CompositionPathGeometry, f32)>,
    /// 侧边裁切是否曾经创建失败；失败后不再重试，直接退回胶囊/窗口区域裁切。
    side_clip_failed: bool,
    /// 根节点裁切是否已生效。为 `true` 时改 `_root`，否则改 `backdrop_visual`。
    clips_pill: bool,
    /// 内容层：把 D3D11 交换链包成的 SurfaceBrush 显示出来。
    _content_visual: SpriteVisual,
    /// 背景效果刷（HostBackdrop -> Blur -> Saturation）。`None` 表示当前未挂背景。
    backdrop_brush: Option<CompositionEffectBrush>,
    /// 合成器引用，用于按需重建几何 / 效果刷。
    compositor: Compositor,
    /// 上次应用的模糊强度，用于判断是否需要重建效果刷（效果刷属性不可原地改）。
    last_blur: f32,
    /// 上次应用的胶囊几何 (x, y, w, h, 圆角半径)，全为 -1.0 表示无效/待刷新。
    last_rect: (f32, f32, f32, f32, f32),
    /// 上次的背景可见状态；`None` 表示尚未同步过。
    last_visible: Option<bool>,
    /// 背景采样是否不可用（Win10 上开启 HostBackdrop 失败）。
    backdrop_unavailable: bool,
    /// 是否已降级到 Win10 SWCA Acrylic（材质在窗口外部，需放弃几何裁切）。
    use_win10_swca_fallback: bool,
    /// Win10 `ACCENT_ENABLE_HOSTBACKDROP` 当前是否处于开启状态，避免重复设置。
    win10_host_backdrop_active: bool,
}

impl IslandCompositionSurface {
    /// 为某个窗口搭建两层可视树并完成平台相关的背景初始化。
    ///
    /// 参数：
    /// - `host`：合成器宿主，提供 `Compositor`（必须在同一线程调用）。
    /// - `hwnd`：窗口句柄，Win10 分支会用它设置 Accent 策略。
    /// - `swap_chain`：已创建的 DXGI 交换链，会被包装成 CompositionSurface。
    /// - `width_px` / `height_px`：初始像素尺寸。
    ///
    /// 注意：Win11 会同时关闭 DWM 自带圆角（`DWMWCP_DONOTROUND`），
    /// 因为圆角由本模块的几何裁切自己画，避免出现「双圆角」。
    pub fn new(
        host: &CompositionHost,
        hwnd: HWND,
        swap_chain: &IDXGISwapChain1,
        width_px: f32,
        height_px: f32,
    ) -> Result<Self> {
        let compositor = host.compositor.clone();
        let os = windows_version();
        let mut backdrop_unavailable = false;
        let mut use_win10_swca_fallback = false;
        let mut win10_host_backdrop_active = false;

        // Ask DWM to supply live host backdrop behind this Win32 HWND on both Win11 & Win10.
        // 中文：这一步只是「让 DWM 允许采样」，真正取像素发生在
        // `CreateHostBackdropBrush()`；两者缺一不可。
        // SAFETY: 所有参数都是本函数栈上的就地数据，DWM 调用期间保持有效。
        unsafe {
            if os.is_win11() {
                let enable = BOOL(1);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_HOSTBACKDROPBRUSH,
                    &enable as *const _ as *const _,
                    std::mem::size_of::<BOOL>() as u32,
                );
                let preference = DWMWCP_DONOTROUND;
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_WINDOW_CORNER_PREFERENCE,
                    (&preference as *const _ as *const core::ffi::c_void).cast(),
                    std::mem::size_of_val(&preference) as u32,
                );
            } else {
                // On Windows 10 (1809–22H2, e.g. Build 19045), DWMWA_USE_HOSTBACKDROPBRUSH does
                // not exist. Without ACCENT_ENABLE_HOSTBACKDROP, CreateHostBackdropBrush() returns
                // S_OK but samples an empty/transparent surface on Win32 HWNDs.
                // 中文：先把客户区扩展到整个窗口（MARGINS 全 -1），否则 DWM 认为
                // 客户区不透明，背景采样会被裁掉，只剩四周一圈模糊。
                let margins = MARGINS {
                    cxLeftWidth: -1,
                    cxRightWidth: -1,
                    cyTopHeight: -1,
                    cyBottomHeight: -1,
                };
                let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
                if set_win10_host_backdrop(hwnd, true) {
                    win10_host_backdrop_active = true;
                    logger::info(
                        "GFX",
                        &format!("Win10 ACCENT_ENABLE_HOSTBACKDROP enabled on {}", os.os_label()),
                    );
                } else {
                    backdrop_unavailable = true;
                    use_win10_swca_fallback = true;
                    logger::warn(
                        "GFX",
                        &format!(
                            "Win10 ACCENT_ENABLE_HOSTBACKDROP failed on {}; falling back to SWCA Acrylic",
                            os.os_label()
                        ),
                    );
                }
            }
        }

        let desktop_interop: ICompositorDesktopInterop = compositor.cast()?;
        // SAFETY: `hwnd` 由调用方保证有效；`true` 表示目标窗口是顶层窗口。
        let target = unsafe { desktop_interop.CreateDesktopWindowTarget(hwnd, true)? };

        // 根容器：尺寸跟随窗口像素尺寸，子节点插入顺序决定前后关系。
        let root = compositor.CreateContainerVisual()?;
        root.SetSize(Vector2::new(width_px, height_px))?;
        target.SetRoot(&root)?;

        // Layer 0: Live desktop backdrop under the swap chain.
        // 初始不透明度为 0：只有真正挂上效果刷、且材质为 Acrylic 时才显示。
        let backdrop_visual = compositor.CreateSpriteVisual()?;
        backdrop_visual.SetSize(Vector2::new(width_px, height_px))?;
        backdrop_visual.SetOpacity(0.0)?;

        let pill_clip_geom = compositor.CreateRoundedRectangleGeometry()?;
        pill_clip_geom.SetSize(Vector2::new(1.0, 1.0))?;
        let pill_clip = compositor.CreateGeometricClipWithGeometry(&pill_clip_geom)?;
        // Composite the background and foreground first, then apply one soft edge.
        // The SWCA compatibility material is outside the visual tree.
        // 中文：先合成再裁切的顺序很重要——`Soft` 边框模式让裁切边缘带抗锯齿，
        // 若裁切先于合成，抗锯齿会在层与层之间重复叠加，出现一圈浅色描边。
        let clips_pill = !use_win10_swca_fallback
            && root.SetBorderMode(CompositionBorderMode::Soft).is_ok()
            && root.SetClip(&pill_clip).is_ok();
        // 根节点不支持裁切时的退路：只裁背景层，内容层交由上层自己的圆角绘制。
        if !clips_pill && !use_win10_swca_fallback {
            let _ = backdrop_visual.SetBorderMode(CompositionBorderMode::Soft);
            backdrop_visual.SetClip(&pill_clip)?;
        }

        // Layer 1: Hardware D3D11/Direct2D SwapChain Visual
        // 中文：交换链本身不能直接放进可视树，需要包成 CompositionSurface 再套 SurfaceBrush。
        let comp_interop: ICompositorInterop = compositor.cast()?;
        let swap_unknown: windows::core::IUnknown = swap_chain.cast()?;
        // SAFETY: 交换链必须由同一 D3D 设备创建，且调用方保证其存活期长于本表面。
        let comp_surface =
            unsafe { comp_interop.CreateCompositionSurfaceForSwapChain(&swap_unknown)? };
        let surface_brush = compositor.CreateSurfaceBrushWithSurface(&comp_surface)?;

        let content_visual = compositor.CreateSpriteVisual()?;
        content_visual.SetSize(Vector2::new(width_px, height_px))?;
        content_visual.SetBrush(&surface_brush)?;

        let children = root.Children()?;
        children.InsertAtBottom(&backdrop_visual)?;
        children.InsertAtTop(&content_visual)?;

        // 22.0 接近 Win11 默认 Acrylic 观感；`last_rect` 置为非法值，
        // 保证首帧一定会重建一次胶囊几何。
        Ok(Self {
            hwnd,
            _target: target,
            _root: root,
            backdrop_visual,
            pill_clip_geom,
            pill_clip,
            side_clip: None,
            side_clip_failed: false,
            clips_pill,
            _content_visual: content_visual,
            backdrop_brush: None,
            compositor,
            last_blur: 22.0,
            last_rect: (-1.0, -1.0, -1.0, -1.0, -1.0),
            last_visible: None,
            backdrop_unavailable,
            use_win10_swca_fallback,
            win10_host_backdrop_active,
        })
    }

    /// 当前是否由合成器（而非上层绘制）负责胶囊圆角裁切。
    /// 上层据此决定自己是否还要再画一次圆角遮罩，避免重复裁切。
    pub fn clips_pill(&self) -> bool {
        self.clips_pill
    }

    /// 是否走 Win10 SWCA Acrylic 降级路径（材质由 DWM 在窗口外部绘制）。
    pub fn uses_hwnd_acrylic(&self) -> bool {
        self.use_win10_swca_fallback
    }

    /// 用一条 Direct2D 路径作为背景裁切形状（用于「岛展开成侧边长条」等形态）。
    ///
    /// 参数：
    /// - `outline`：上层用 Direct2D 算好的轮廓几何，坐标系为 DIP。
    /// - `scale`：轮廓到像素的缩放（DPI 比例）。
    ///
    /// 注意：首次调用会把裁切挂到根节点（或背景层）上，之后复用同一个裁切对象，
    /// 只更新路径与变换——但 `set_side_outline` / `update_pill_backdrop` 会同时被调用时，
    /// 以侧边裁切优先（此时胶囊几何不再刷新）。
    /// 任何一步失败都会永久标记 `side_clip_failed` 并回退到窗口区域。
    pub fn set_side_outline(&mut self, outline: &ID2D1Geometry, scale: f32) {
        // 降级路径下材质在窗口外部，几何裁切无意义；已失败过也不再重试。
        if self.use_win10_swca_fallback || self.side_clip_failed {
            return;
        }
        // 用闭包把 Result 串起来，失败时统一在下面做清理与降级。
        let mut update = || -> Result<()> {
            // 包装成 WinRT 几何源；`CompositionPath` 是创建 PathGeometry 的唯一入口。
            let source: IGeometrySource2D = GeometrySource(outline.clone()).into();
            let path = CompositionPath::Create(&source)?;
            // 只缩放不平移：轮廓本身已包含位置信息。
            let transform = Matrix3x2 {
                M11: scale,
                M22: scale,
                ..Matrix3x2::identity()
            };
            if let Some((clip, geometry, previous_scale)) = &mut self.side_clip {
                // 复用已有对象：先换路径，缩放变了才重设变换矩阵。
                geometry.SetPath(&path)?;
                if *previous_scale != scale {
                    clip.SetTransformMatrix(transform)?;
                    *previous_scale = scale;
                }
            } else {
                // 首次创建：几何 + 裁切 + 变换，然后替换掉当前的胶囊裁切。
                let geometry = self.compositor.CreatePathGeometryWithPath(&path)?;
                let clip = self.compositor.CreateGeometricClipWithGeometry(&geometry)?;
                clip.SetTransformMatrix(transform)?;
                if self.clips_pill {
                    self._root.SetClip(&clip)?;
                } else {
                    self.backdrop_visual.SetClip(&clip)?;
                }
                self.side_clip = Some((clip, geometry, scale));
            }
            Ok(())
        };
        if let Err(err) = update() {
            // 失败就彻底回到「不裁切」状态：宁可让背景溢出到窗口区域，
            // 也不要留下半生效的裁切导致画面撕裂。
            self.side_clip = None;
            self.side_clip_failed = true;
            let _ = self._root.SetClip(None);
            let _ = self.backdrop_visual.SetClip(None);
            logger::warn(
                "GFX",
                &format!("Side backdrop clip unavailable, using window region: {err}"),
            );
        }
    }

    /// 侧边轮廓裁切当前是否生效（降级路径下恒为 false）。
    pub fn clips_side_outline(&self) -> bool {
        self.clips_pill && self.side_clip.is_some()
    }

    /// 撤销侧边轮廓裁切，恢复为胶囊裁切。
    ///
    /// 只有在确实存在侧边裁切（或曾经失败）时才动裁切对象，
    /// 避免无意义地重置根节点并引起一次多余的重绘。
    pub fn clear_side_outline(&mut self) {
        if (self.side_clip.take().is_some() || self.side_clip_failed)
            && !self.use_win10_swca_fallback
        {
            if self.clips_pill {
                let _ = self._root.SetClip(&self.pill_clip);
            } else {
                let _ = self.backdrop_visual.SetClip(&self.pill_clip);
            }
        }
        self.side_clip_failed = false;
    }

    /// Resizes the composition visual tree when the island DPI scale changes.
    ///
    /// 中文说明：DPI 变化或窗口尺寸变化时调用。尺寸下限压到 1.0，
    /// 避免 0 尺寸的 SpriteVisual 在部分驱动上触发除零或纹理创建失败；
    /// 同时作废 `last_rect`，让下一帧 `update_pill_backdrop` 重新同步几何。
    pub fn resize(&mut self, width_px: f32, height_px: f32) {
        let sz = Vector2::new(width_px.max(1.0), height_px.max(1.0));
        let _ = self._root.SetSize(sz);
        let _ = self.backdrop_visual.SetSize(sz);
        let _ = self._content_visual.SetSize(sz);
        self.last_rect = (-1.0, -1.0, -1.0, -1.0, -1.0);
    }

    /// Synchronizes the GPU-clipped desktop backdrop shape & optical blur/saturation with the current pill frame.
    ///
    /// 中文说明：每帧调用，是背景层的唯一驱动力。做四件事：
    ///   1. 若未走降级路径且没有侧边轮廓，就把胶囊几何同步到当前帧
    ///      （位置 / 尺寸 / 圆角半径），并用 `last_rect` 做脏检查避免重复设置；
    ///   2. 材质不是 Acrylic 时，拆除效果刷、关闭 Win10 背景采样并提前返回；
    ///   3. 模糊强度变化超过 0.75 时重建效果刷——效果图节点的属性是不可变的，
    ///      只能整条效果图重创建；
    ///   4. 效果刷创建失败时标记 `backdrop_unavailable`，Win10 上顺带降级到 SWCA。
    ///
    /// 参数：
    /// - `material`：当前玻璃材质，只有 `Acrylic` 才启用背景模糊。
    /// - `blur_strength`：期望模糊半径（DIP），会被夹到配置的上下限之间。
    /// - `pill_x_px` / `pill_y_px` / `pill_w_px` / `pill_h_px`：胶囊的像素矩形。
    /// - `corner_r_px`：胶囊圆角半径（像素），会被夹到不超过短边一半。
    ///
    /// 注意：该函数不返回错误。所有失败都以「降级 + 日志」的方式吞掉，
    /// 因为背景模糊只是观感增强，不能让它中断主渲染循环。
    pub fn update_pill_backdrop(
        &mut self,
        material: GlassMaterial,
        blur_strength: f32,
        pill_x_px: f32,
        pill_y_px: f32,
        pill_w_px: f32,
        pill_h_px: f32,
        corner_r_px: f32,
    ) {
        // 只有在使用 HostBackdrop 采样、且裁切形状仍是胶囊时才更新胶囊几何；
        // 侧边轮廓生效期间由 `set_side_outline` 接管裁切。
        if !self.use_win10_swca_fallback && self.side_clip.is_none() && !self.side_clip_failed {
            // 圆角半径不能超过短边一半，否则 D2D 圆角矩形会退化成异常形状。
            let r = corner_r_px.min(pill_w_px * 0.5).min(pill_h_px * 0.5);
            let rect = (pill_x_px, pill_y_px, pill_w_px, pill_h_px, r);
            // 逐项设置：任何一项失败都不更新 `last_rect`，下一帧会重试。
            if self.last_rect != rect
                && self
                    .pill_clip_geom
                    .SetOffset(Vector2::new(pill_x_px, pill_y_px))
                    .is_ok()
                && self
                    .pill_clip_geom
                    .SetSize(Vector2::new(pill_w_px, pill_h_px))
                    .is_ok()
                && self
                    .pill_clip_geom
                    .SetCornerRadius(Vector2::new(r, r))
                    .is_ok()
            {
                self.last_rect = rect;
            }
        }
        let visible = material == GlassMaterial::Acrylic;
        let os = windows_version();
        // ---- 关闭路径：非 Acrylic 时把一切背景资源撤干净 ----
        if !visible {
            // 先关 DWM 侧的 SWCA Acrylic，否则窗口会一直保持毛玻璃状态。
            if self.use_win10_swca_fallback && self.last_visible == Some(true) {
                if set_win10_swca_acrylic(self.hwnd, false, 0) {
                    self.last_visible = Some(false);
                }
            }
            // 再把背景层不透明度归零并摘掉刷子；摘刷成功后才丢引用，
            // 避免失败时留下「状态与实际不符」的分支。
            if self.backdrop_brush.is_some() {
                let _ = self.backdrop_visual.SetOpacity(0.0);
                if self.backdrop_visual.SetBrush(None).is_ok() {
                    self.backdrop_brush = None;
                    self.last_visible = Some(false);
                }
            }
            if !os.is_win11() && self.win10_host_backdrop_active {
                if set_win10_host_backdrop(self.hwnd, false) {
                    self.win10_host_backdrop_active = false;
                }
            }
            return;
        }

        // ---- 开启路径前的兜底：Win10 若之前没开成，这里再试一次 ----
        if !os.is_win11() && !self.backdrop_unavailable && !self.win10_host_backdrop_active {
            if set_win10_host_backdrop(self.hwnd, true) {
                self.win10_host_backdrop_active = true;
            } else {
                self.backdrop_unavailable = true;
                self.use_win10_swca_fallback = true;
                if self.clips_pill {
                    let _ = self._root.SetClip(None);
                    self.clips_pill = false;
                }
                logger::warn(
                    "GFX",
                    &format!(
                        "Win10 ACCENT_ENABLE_HOSTBACKDROP failed on {}; switching to SWCA Acrylic",
                        os.os_label()
                    ),
                );
            }
        }

        // 模糊强度先夹到配置范围；`blur == MIN` 单独判一次，
        // 是因为下限附近视觉差异极小，但每帧重建效果刷的代价很高。
        let blur = blur_strength.clamp(ACRYLIC_BLUR_MIN, ACRYLIC_BLUR_MAX);
        let blur_changed = (blur - self.last_blur).abs() > 0.75
            || (blur == ACRYLIC_BLUR_MIN && blur != self.last_blur);
        // 效果刷不存在或模糊值有明显变化时才重建（效果图属性不可原地修改）。
        if !self.backdrop_unavailable && (self.backdrop_brush.is_none() || blur_changed) {
            match build_host_backdrop_brush(&self.compositor, blur, 1.35)
                .and_then(|brush| {
                    self.backdrop_visual.SetOpacity(1.0)?;
                    self.backdrop_visual.SetBrush(&brush)?;
                    Ok(brush)
                }) {
                Ok(brush) => {
                    if self.backdrop_brush.is_none() {
                        let transparency_on = system_transparency_enabled();
                        logger::info(
                            "GFX",
                            &format!(
                                "Host backdrop attached on {} (blur={:.1}, transparency={})",
                                os.os_label(),
                                blur,
                                transparency_on
                            ),
                        );
                        if !transparency_on {
                            logger::warn(
                                "GFX",
                                "Windows transparency effects are disabled in system settings; Acrylic may appear solid",
                            );
                        }
                    }
                    self.backdrop_brush = Some(brush);
                    self.last_blur = blur;
                    self.last_visible = Some(true);
                }
                Err(err) if self.backdrop_brush.is_none() => {
                    // 首次创建就失败：说明当前系统拿不到 HostBackdrop，
                    // 直接标记不可用，避免每帧重复尝试与刷日志。
                    self.backdrop_unavailable = true;
                    if !os.is_win11() {
                        self.use_win10_swca_fallback = true;
                        self.win10_host_backdrop_active = false;
                        // The HWND material is outside this tree. The foreground
                        // supplies its own antialiased clip on this path.
                        if self.clips_pill {
                            let _ = self._root.SetClip(None);
                            self.clips_pill = false;
                        }
                    }
                    logger::warn("GFX", &format!("Host backdrop unavailable on {}: {err}", os.os_label()));
                }
                Err(_) => {}
            }
        }
        // 降级路径：让 DWM 自己画 Acrylic。tint 取 0x0110_1012（深灰、alpha=1），
        // 因为 alpha 为 0 时 Win10 会忽略整个请求。
        if self.use_win10_swca_fallback && self.last_visible != Some(true) {
            if set_win10_swca_acrylic(self.hwnd, true, 0x0110_1012) {
                self.last_visible = Some(true);
                logger::info(
                    "GFX",
                    &format!("Win10 SWCA Acrylic fallback attached on {}", os.os_label()),
                );
            } else {
                logger::warn(
                    "GFX",
                    &format!("Win10 SWCA Acrylic fallback failed on {}", os.os_label()),
                );
            }
        }
    }
}

/// SwapChain + live HostBackdropBrush Acrylic Composition wrapper for the Settings window.
/// Supports both Windows 11 and Windows 10 (with rounded-corner clip & SWCA fallback on Win10).
///
/// 中文说明：设置窗口用的简化版合成表面。与 [`IslandCompositionSurface`] 的区别：
///   - 形状固定为整窗矩形 + 8dp 圆角（Win11 交给 DWM，Win10 自己裁）；
///   - 背景模糊强度固定 26.0，不随帧变化，因此不需要每帧同步状态；
///   - 没有侧边轮廓 / 胶囊动画，也不做 Win10 SWCA 降级（失败就不显示背景）。
pub struct WindowSwapChainComposition {
    /// 桌面窗口目标；`Drop` 里会把它的 root 置空以解除挂载。
    _target: DesktopWindowTarget,
    /// 可视树根容器。
    _root: ContainerVisual,
    /// Win10 的圆角裁切对象；Win11 为 `None`（由 DWM 负责圆角）。
    _root_clip: Option<CompositionGeometricClip>,
    /// 圆角矩形几何，窗口尺寸变化时需要同步更新。
    rounded_geometry: Option<CompositionRoundedRectangleGeometry>,
    /// 背景层（HostBackdrop 效果刷）。为 `None` 表示该窗口没有背景模糊。
    _backdrop: Option<SpriteVisual>,
    /// 内容层：交换链 SurfaceBrush。
    _content: SpriteVisual,
    /// 是否成功挂上 HostBackdrop 背景；上层据此决定窗口背景是否画纯色。
    pub has_host_backdrop: bool,
}

impl WindowSwapChainComposition {
    /// 为设置窗口搭建整窗合成表面。
    ///
    /// 参数：
    /// - `host`：合成器宿主（借用，不持有）。
    /// - `hwnd`：目标窗口。
    /// - `swap_chain`：设置窗口自己的交换链。
    /// - `width_px` / `height_px`：初始像素尺寸。
    /// - `dpi`：当前 DPI 比例（96 为 1.0），用于把 8dp 圆角换算成像素。
    ///
    /// 注意：Win10 上若 `set_win10_host_backdrop` 失败，函数仍返回 `Ok`，
    /// 但 `has_host_backdrop == false`，背景层不会创建——这是「静默降级」策略。
    pub fn new(
        host: &CompositionHost,
        hwnd: HWND,
        swap_chain: &IDXGISwapChain1,
        width_px: f32,
        height_px: f32,
        dpi: f32,
    ) -> Result<Self> {
        let compositor = &host.compositor;
        let os = windows_version();
        // Win11 默认认为支持（DWM 属性设置失败也不影响 DWM 自己的 Acrylic 行为）。
        let mut host_backdrop_supported = os.is_win11();
        // SAFETY: 与 `IslandCompositionSurface::new` 同理，入参全部是栈上就地数据。
        unsafe {
            if os.is_win11() {
                let enable = BOOL(1);
                let _ = DwmSetWindowAttribute(
                    hwnd,
                    DWMWA_USE_HOSTBACKDROPBRUSH,
                    &enable as *const _ as *const _,
                    std::mem::size_of::<BOOL>() as u32,
                );
            } else {
                let margins = MARGINS {
                    cxLeftWidth: -1,
                    cxRightWidth: -1,
                    cyTopHeight: -1,
                    cyBottomHeight: -1,
                };
                let _ = DwmExtendFrameIntoClientArea(hwnd, &margins);
                host_backdrop_supported = set_win10_host_backdrop(hwnd, true);
            }
        }

        let desktop_interop: ICompositorDesktopInterop = compositor.cast()?;
        // SAFETY: `hwnd` 有效，`true` 表示顶层窗口。
        let target = unsafe { desktop_interop.CreateDesktopWindowTarget(hwnd, true)? };

        let root = compositor.CreateContainerVisual()?;
        root.SetSize(Vector2::new(width_px, height_px))?;

        // On Windows 10 (no DWMWA_WINDOW_CORNER_PREFERENCE), clip root visual to crisp 8dp rounded corners!
        // 中文：Win10 没有 `DWMWA_WINDOW_CORNER_PREFERENCE`，只能自己用几何裁切画出圆角；
        // 半径 8dp 按 DPI 换算成像素，保证不同缩放下观感一致。
        let mut root_clip = None;
        let mut rounded_geometry = None;
        if !os.is_win11() {
            // 几何 / 裁切创建失败不报错：退化为直角窗口，功能不受影响。
            if let Ok(geom) = compositor.CreateRoundedRectangleGeometry() {
                let r = 8.0 * (dpi / 96.0);
                let _ = geom.SetOffset(Vector2::new(0.0, 0.0));
                let _ = geom.SetSize(Vector2::new(width_px, height_px));
                let _ = geom.SetCornerRadius(Vector2::new(r, r));
                if let Ok(clip) = compositor.CreateGeometricClipWithGeometry(&geom) {
                    let _ = root.SetClip(&clip);
                    root_clip = Some(clip);
                    rounded_geometry = Some(geom);
                }
            }
        }
        target.SetRoot(&root)?;

        let mut backdrop = None;
        let mut has_host_backdrop = false;
        // 只有宿主确实支持背景采样时才创建背景层；
        // 失败时保持 `has_host_backdrop = false`，上层会画不透明背景。
        if host_backdrop_supported {
            // 26.0 为设置窗口的固定模糊值，1.35 为轻微降饱和。
            if let Ok(brush) = build_host_backdrop_brush(compositor, 26.0, 1.35) {
                let bv = compositor.CreateSpriteVisual()?;
                bv.SetSize(Vector2::new(width_px, height_px))?;
                bv.SetBrush(&brush)?;
                let _ = root.Children()?.InsertAtBottom(&bv);
                backdrop = Some(bv);
                has_host_backdrop = true;
            }
        }

        let comp_interop: ICompositorInterop = compositor.cast()?;
        let swap_unknown: windows::core::IUnknown = swap_chain.cast()?;
        let comp_surface =
            unsafe { comp_interop.CreateCompositionSurfaceForSwapChain(&swap_unknown)? };
        let surface_brush = compositor.CreateSurfaceBrushWithSurface(&comp_surface)?;

        let content = compositor.CreateSpriteVisual()?;
        content.SetSize(Vector2::new(width_px, height_px))?;
        content.SetBrush(&surface_brush)?;
        root.Children()?.InsertAtTop(&content)?;

        Ok(Self {
            _target: target,
            _root: root,
            _root_clip: root_clip,
            rounded_geometry,
            _backdrop: backdrop,
            _content: content,
            has_host_backdrop,
        })
    }

    /// 窗口尺寸 / DPI 变化时同步全部可视节点。
    ///
    /// 只更新尺寸与圆角半径，不重建裁切对象——Composition 的几何属性是可变的，
    /// 原地改比重新创建省一次 GPU 资源分配。
    pub fn resize(&self, width: f32, height: f32, dpi: f32) {
        let size = Vector2::new(width, height);
        let _ = self._root.SetSize(size);
        let _ = self._content.SetSize(size);
        if let Some(backdrop) = &self._backdrop {
            let _ = backdrop.SetSize(size);
        }
        if let Some(geometry) = &self.rounded_geometry {
            let radius = 8.0 * dpi / 96.0;
            let _ = geometry.SetSize(size);
            let _ = geometry.SetCornerRadius(Vector2::new(radius, radius));
        }
    }
}

impl Drop for WindowSwapChainComposition {
    /// 解除可视树与窗口的挂载关系。
    ///
    /// 必须先 `SetRoot(None)` 再释放各个 COM 对象，否则 DWM 仍持有引用，
    /// 窗口销毁后可能残留一层「幽灵」合成内容。
    fn drop(&mut self) {
        let _ = self._target.SetRoot(None);
    }
}

/// 构建「HostBackdrop 采样 -> 高斯模糊 -> 饱和度」的效果刷。
///
/// 参数：
/// - `compositor`：用于创建效果工厂与背景采样器。
/// - `blur_amount`：高斯模糊标准偏差（DIP）。
/// - `saturation`：饱和度倍率，通常 1.35（略微增艳）或略小于 1。
///
/// 返回：可直接 `SetBrush` 到 SpriteVisual 的 `CompositionEffectBrush`。
///
/// 关键点：效果图是一个 DAG——模糊节点的输入是「源参数」，饱和度节点的输入是模糊节点，
/// 最后把 `Backdrop` 源参数绑定到 `CreateHostBackdropBrush()` 上，
/// 由合成器在 GPU 上实时采样窗口背后的桌面。
fn build_host_backdrop_brush(
    compositor: &Compositor,
    blur_amount: f32,
    saturation: f32,
) -> Result<CompositionEffectBrush> {
    let source_param = CompositionEffectSourceParameter::Create(&HSTRING::from("Backdrop"))?;
    // 源参数同时充当「效果节点」与「效果源」：先当作模糊节点的输入。
    let source_as_effect: IGraphicsEffectSource = source_param.cast()?;

    // 第一级：模糊。名字 "Blur" 只是效果图内部标识，与属性映射表无关。
    let blur_node: IGraphicsEffect = BlurEffectNode {
        name: RefCell::new(HSTRING::from("Blur")),
        source: source_as_effect,
        blur_amount,
    }
    .into();
    let blur_as_source: IGraphicsEffectSource = blur_node.cast()?;

    // 第二级：饱和度，输入接模糊节点的输出。
    let sat_node: IGraphicsEffect = SaturationEffectNode {
        name: RefCell::new(HSTRING::from("Saturation")),
        source: blur_as_source,
        saturation,
    }
    .into();

    // 以末端节点为入口编译整张效果图，再生成可用的画刷。
    let factory = compositor.CreateEffectFactory(&sat_node)?;
    let effect_brush = factory.CreateBrush()?;
    // 最后把 "Backdrop" 参数接到实时桌面采样器上（此处才真正产生 GPU 背景采样）。
    let host_backdrop = compositor.CreateHostBackdropBrush()?;
    effect_brush.SetSourceParameter(&HSTRING::from("Backdrop"), &host_backdrop)?;
    Ok(effect_brush)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 校验手写的 `#[repr(C)]` 结构与 Win32 侧 ABI 一致。
    /// 这两个结构是「未文档化 API」的载荷，一旦字段顺序/大小写错，
    /// 调用时不会报错，而是静默把随机数据当政策应用——所以必须有编译期外的断言。
    #[test]
    fn swca_structs_match_win32_abi() {
        assert_eq!(std::mem::size_of::<AccentPolicy>(), 16);
        assert_eq!(
            std::mem::size_of::<WindowCompositionAttribData>(),
            if cfg!(target_pointer_width = "64") { 24 } else { 12 }
        );
        assert_eq!(WCA_ACCENT_POLICY, 19);
        assert_eq!(ACCENT_ENABLE_ACRYLICBLURBEHIND, 4);
        assert_eq!(ACCENT_ENABLE_HOSTBACKDROP, 5);
    }
}
