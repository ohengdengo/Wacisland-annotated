//! 专辑封面/应用图标的解码与上传模块。
//!
//! 作用：把外部图片（音频文件内嵌封面、PNG/JPEG 文件字节流）或 Win32 图标资源
//! （`HICON` / `HBITMAP`）统一转换成"正方形、预乘 alpha、BGRA"的像素缓冲，
//! 再上传成 Direct2D 位图交给 `gfx` 层的设备上下文绘制。
//!
//! 在整体架构中的位置：位于 `gfx::mod` 之下，作为 GPU 资源的"数据入口"；
//! 解码在 CPU 侧完成（WIC / GDI），只有最终上传那一刻才接触 GPU。
//!
//! 关键设计与坑：
//! - 统一输出预乘 alpha（PREMULTIPLIED）的 32bpp BGRA，因为 D2D 的
//!   `D2D1_ALPHA_MODE_PREMULTIPLIED` 不接受直通 alpha，混用会导致边缘发亮。
//! - 非正方形图片一律从中心裁成正方形，避免绘制时被拉伸变形。
//! - 边长上限 256：封面最大只显示约 50 DIP，即便 500% 缩放也足够，
//!   再大只会浪费显存与解码时间。
//! - GDI 路径拿到的图标常带全零 alpha（老式图标），需要检测后补成不透明；
//!   否则整张图会被当作全透明画不出来。
use windows::core::{Interface, Result};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_SIZE_U,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, ID2D1DeviceContext5, D2D1_BITMAP_PROPERTIES1,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    CreateCompatibleDC, DeleteDC, DeleteObject, GetDIBits, GetObjectW, BITMAP, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HBITMAP,
};
use windows::Win32::UI::WindowsAndMessaging::{GetIconInfo, HICON, ICONINFO};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapSource, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand, WICRect,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// 一张已解码、已规范化成正方形的封面图。
///
/// 像素格式固定为 32bpp 预乘 alpha 的 BGRA，`pixels` 长度为 `edge * edge * 4`，
/// 可以直接原样作为 `CreateBitmap` 的源数据，无需再做格式转换。
#[derive(Debug)]
pub struct AlbumArt {
    /// 正方形边长（像素）。宽高相同，所以只存一个值。
    edge: u32,
    /// 像素缓冲，布局为逐行、每像素 4 字节 BGRA。
    pixels: Box<[u8]>,
    /// 从封面中提取的主题强调色（0~1 的 RGB），供玻璃背景等 UI 元素取色。
    pub accent: [f32; 3],
}

impl AlbumArt {
    /// 解码一段图片字节流（音频内嵌封面的原始字节，或任意 WIC 支持的图片文件）。
    ///
    /// 参数 `bytes`：完整的图片文件内容，内部会包成内存流交给 WIC。
    /// 返回：成功时得到正方形、预乘 alpha 的 `AlbumArt`；
    /// 图片损坏、尺寸过大或解码器不支持时返回 HRESULT 错误。
    ///
    /// 处理流程：WIC 解码 → 中心裁正方形 → 缩放到不超过 256 →
    /// 转成 32bppPBGRA → CopyPixels 到 CPU 缓冲 → 提取强调色。
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        unsafe {
            // WIC 工厂通过 COM 创建，要求调用线程已初始化 COM（上层窗口线程已做）。
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            // SHCreateMemStream 只是把内存包装成 IStream，不做复制，生命周期与 bytes 无关
            // （流内部持有自己的引用计数缓冲）。
            let stream =
                SHCreateMemStream(Some(bytes)).ok_or_else(|| windows::core::Error::from_win32())?;
            // OnDemand 表示只在真正需要时才解析元数据，可以加快首帧出图。
            let decoder = factory.CreateDecoderFromStream(
                &stream,
                std::ptr::null(),
                WICDecodeMetadataCacheOnDemand,
            )?;
            let frame = decoder.GetFrame(0)?;
            let mut width = 0;
            let mut height = 0;
            frame.GetSize(&mut width, &mut height)?;
            let side = width.min(height);
            // 拒绝空图与超大图：2400 万像素约等于 8K 单帧，超过这个量级
            // 既可能是恶意构造的图片（解码炸弹），也远超封面展示所需。
            if side == 0 || u64::from(width) * u64::from(height) > 24_000_000 {
                return Err(windows::core::Error::from_hresult(
                    windows::Win32::Foundation::E_INVALIDARG,
                ));
            }
            // 非正方形时用 BitmapClipper 从中心裁出最大的正方形区域，
            // 偏移量取 (边长差)/2，保证裁掉的是两侧等宽的边。
            let source: IWICBitmapSource = if width != height {
                let clip = factory.CreateBitmapClipper()?;
                clip.Initialize(
                    &frame,
                    &WICRect {
                        X: ((width - side) / 2) as i32,
                        Y: ((height - side) / 2) as i32,
                        Width: side as i32,
                        Height: side as i32,
                    },
                )?;
                clip.cast()?
            } else {
                frame.cast()?
            };
            // The cover is at most 50 DIP. 256 physical pixels are enough
            // even at Windows' 500% scale.
            // 中文补充：封面最多显示约 50 DIP，按 500% 缩放计算也就 250 物理像素，
            // 因此 256 是兼顾清晰度与内存的合适上限。
            let edge = side.min(256);
            // 超限才缩放；Fant（高质量插值）比线性插值慢一点，但缩小封面时锯齿更少，
            // 且这张图只解码一次，性能可以忽略。
            let source: IWICBitmapSource = if edge < side {
                let scaler = factory.CreateBitmapScaler()?;
                scaler.Initialize(&source, edge, edge, WICBitmapInterpolationModeFant)?;
                scaler.cast()?
            } else {
                source
            };
            // 统一转成 32bppPBGRA（预乘 alpha 的 BGRA），这是 D2D 能直接吃下的格式，
            // 放到这里转换可以避免上传时再做一次 CPU 格式转换。
            let converter = factory.CreateFormatConverter()?;
            converter.Initialize(
                &source,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeCustom,
            )?;

            let stride = edge * 4;
            let mut pixels = vec![0u8; (stride * edge) as usize];
            // 传空矩形表示复制整幅图；stride 必须与缓冲实际行宽一致，否则会写坏数据。
            converter.CopyPixels(std::ptr::null(), stride, &mut pixels)?;
            let accent = super::extract_vibrant_accent(&pixels, edge, edge);

            Ok(Self {
                edge,
                pixels: pixels.into_boxed_slice(),
                accent,
            })
        }
    }

    /// Converts a Win32 `HICON` (e.g. from `PrivateExtractIconsW`) into a premultiplied square `AlbumArt`.
    /// Caller still owns `hicon` and must call `DestroyIcon`.
    ///
    /// 把 Win32 图标句柄转成 `AlbumArt`。参数 `hicon` 由调用方拥有，
    /// 本函数不会销毁它，调用方仍需自行 `DestroyIcon`。
    ///
    /// 注意：`GetIconInfo` 会额外产出两个位图句柄（彩色图与掩码图），
    /// 这两个句柄即使转换失败也必须 `DeleteObject`，否则每次取图标都会泄漏 GDI 对象，
    /// 长时间运行会把 GDI 句柄配额耗尽（默认上限约 1 万）。
    pub fn from_hicon(hicon: HICON) -> Option<Self> {
        unsafe {
            let mut info = ICONINFO::default();
            if GetIconInfo(hicon, &mut info).is_err() {
                return None;
            }
            // 只有带彩色位图的图标才能直接取像素；纯掩码图标（单色）在这里返回 None。
            let art = if !info.hbmColor.is_invalid() {
                Self::from_hbitmap(info.hbmColor)
            } else {
                None
            };
            // 无论成功与否都要释放 GetIconInfo 产出的两个位图，这是最容易漏的一步。
            if !info.hbmColor.is_invalid() {
                let _ = DeleteObject(info.hbmColor);
            }
            if !info.hbmMask.is_invalid() {
                let _ = DeleteObject(info.hbmMask);
            }
            art
        }
    }

    /// Converts a Windows `HBITMAP` (32-bit BGRA icon)
    /// into a premultiplied square `AlbumArt` GPU-ready buffer. Caller still owns `hbitmap`.
    ///
    /// 把 32 位 BGRA 位图转成预乘 alpha 的正方形像素缓冲。调用方仍拥有 `hbitmap`，
    /// 本函数不会释放它。
    ///
    /// 返回：位图无效、尺寸异常、DIB 取像素失败或图像全透明时返回 `None`。
    ///
    /// 注意：GDI 位图既可能是"自上而下"也可能是"自下而上"排列，
    /// 这里通过 `biHeight` 取负值强制成自上而下，避免图像上下翻转。
    pub fn from_hbitmap(hbitmap: HBITMAP) -> Option<Self> {
        unsafe {
            let mut bm = BITMAP::default();
            // GetObjectW 返回写入的字节数，0 表示句柄不是有效位图。
            if GetObjectW(
                hbitmap,
                std::mem::size_of::<BITMAP>() as i32,
                Some((&mut bm as *mut BITMAP).cast()),
            ) == 0
            {
                return None;
            }
            let w = bm.bmWidth.max(0) as u32;
            let h = bm.bmHeight.max(0) as u32;
            // 上下限保护：0 尺寸会让后续乘法得到空缓冲，超过 512 的图标不是我们预期的输入。
            if w == 0 || h == 0 || w > 512 || h > 512 {
                return None;
            }
            let mut bmi = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: w as i32,
                    // 负数高度表示自上而下（top-down）的 DIB，省掉一次手动翻行。
                    biHeight: -(h as i32), // top-down DIB
                    biPlanes: 1,
                    // 固定按 32 位读取：即使原图是 24 位，GDI 也会补成 32 位输出。
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut raw = vec![0u8; (w * h * 4) as usize];
            // GetDIBits 需要一个"兼容 DC"来提供像素格式上下文，即使不真正绘制。
            let hdc = CreateCompatibleDC(None);
            if hdc.is_invalid() {
                return None;
            }
            let lines = GetDIBits(
                hdc,
                hbitmap,
                0,
                h,
                Some(raw.as_mut_ptr().cast()),
                &mut bmi,
                DIB_RGB_COLORS,
            );
            // DC 必须在读完之后立刻释放，早于后续像素处理，避免异常路径漏释放。
            let _ = DeleteDC(hdc);
            // 返回 0 行表示读取失败，此时的 raw 全是 0，不能继续使用。
            if lines == 0 {
                return None;
            }

            // Detect whether alpha channel is populated; premultiply for Direct2D
            // 中文补充：先探测是否存在有效 alpha 通道。老式图标（尤其是从 PE 资源
            // 提取的）alpha 字节全为 0，这并不代表"完全透明"，而是"没有 alpha 信息"，
            // 必须按不透明处理，否则整张图会被 D2D 当成全透明而消失。
            let has_alpha = raw.chunks_exact(4).any(|px| px[3] != 0);
            if !has_alpha {
                // Legacy opaque icon without alpha
                // 中文补充：把 alpha 全部补成 255，得到完全不透明的图标。
                for px in raw.chunks_exact_mut(4) {
                    px[3] = 255;
                }
            } else {
                // 有 alpha 时必须做预乘：每个颜色分量乘以 alpha/255。
                // 这里用 u16 中间值并加 127 做四舍五入，比浮点实现更快且不引入误差累积。
                for px in raw.chunks_exact_mut(4) {
                    let a = px[3] as u16;
                    px[0] = ((px[0] as u16 * a + 127) / 255) as u8;
                    px[1] = ((px[1] as u16 * a + 127) / 255) as u8;
                    px[2] = ((px[2] as u16 * a + 127) / 255) as u8;
                }
            }

            // Reject completely blank/transparent icons
            // 中文补充：阈值取 8 而不是 0，是因为少数图标带几乎看不见的极淡边缘，
            // 若允许这种图通过，界面上会出现一块"看似空白"的占位区域。
            if !raw.chunks_exact(4).any(|px| px[3] > 8) {
                return None;
            }

            // 中心裁正方形：与 WIC 路径保持一致的处理策略，避免图标被拉伸。
            let edge = w.min(h);
            let pixels = if w == h {
                raw
            } else {
                let ox = (w - edge) / 2;
                let oy = (h - edge) / 2;
                let mut sq = vec![0u8; (edge * edge * 4) as usize];
                // 逐行拷贝：按行 slice 拷贝比逐像素循环快得多，也更容易读。
                for y in 0..edge {
                    let src_start = (((oy + y) * w + ox) * 4) as usize;
                    let dst_start = (y * edge * 4) as usize;
                    let row_bytes = (edge * 4) as usize;
                    sq[dst_start..dst_start + row_bytes]
                        .copy_from_slice(&raw[src_start..src_start + row_bytes]);
                }
                sq
            };
            let accent = super::extract_vibrant_accent(&pixels, edge, edge);
            Some(Self {
                edge,
                pixels: pixels.into_boxed_slice(),
                accent,
            })
        }
    }

    /// 把像素缓冲上传成 GPU 位图（`ID2D1Bitmap1`），之后可直接作为绘制源。
    ///
    /// 参数 `dc`：目标设备上下文，位图与它所属的 D2D 设备绑定，
    /// 不能跨设备或跨显卡驱动重置后继续使用。
    ///
    /// 返回：上传成功时返回位图；显存不足或上下文状态非法时返回 HRESULT 错误。
    ///
    /// 注意：`dpiX/dpiY` 固定为 96，因为像素已经是按目标尺寸裁好的，
    /// 若跟随系统 DPI 设置，D2D 会额外做一次缩放，反而可能变模糊。
    pub fn upload(&self, dc: &ID2D1DeviceContext5) -> Result<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        unsafe {
            // 传 Some(指针) 让 D2D 立即拷贝像素；stride 必须写成 edge*4（字节/行），
            // 写成 edge 会导致整张图错位成斜条纹。
            dc.CreateBitmap(
                D2D_SIZE_U {
                    width: self.edge,
                    height: self.edge,
                },
                Some(self.pixels.as_ptr().cast()),
                self.edge * 4,
                &props,
            )
        }
    }
}
