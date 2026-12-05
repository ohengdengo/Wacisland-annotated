use std::env;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=app.rc");
    println!("cargo:rerun-if-changed=app.manifest");
    println!("cargo:rerun-if-changed=assets/wacisland.svg");
    println!("cargo:rerun-if-changed=src/gfx/liquid_glass.hlsl");

    let ico_path = Path::new("assets/wacisland.ico");
    if let Some(parent) = ico_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    generate_ico(ico_path).expect("failed to generate assets/wacisland.ico");

    let out_dir = PathBuf::from(env::var_os("OUT_DIR").expect("Cargo build output directory"));
    compile_hlsl_shader(
        Path::new("src/gfx/liquid_glass.hlsl"),
        "vs_glass",
        "vs_5_0",
        &out_dir.join("liquid_glass_vs.cso"),
    );
    compile_hlsl_shader(
        Path::new("src/gfx/liquid_glass.hlsl"),
        "fs_glass",
        "ps_5_0",
        &out_dir.join("liquid_glass_ps.cso"),
    );
    let [major, minor, patch] = [
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH"),
    ]
    .map(|part| part.parse::<u16>().expect("Windows version components must fit in 16 bits"));
    let version = env!("CARGO_PKG_VERSION");
    fs::write(
        out_dir.join("wacisland-version.h"),
        format!("#define WACISLAND_VERSION {major},{minor},{patch},0\n#define WACISLAND_VERSION_TEXT \"{version}\"\n"),
    )
    .expect("failed to generate Windows version header");

    embed_resource::compile("app.rc", embed_resource::ParamsIncludeDirs([out_dir]))
        .manifest_required()
        .expect("failed to compile Windows resources");
}

fn generate_ico(path: &Path) -> std::io::Result<()> {
    let sizes: &[u32] = &[16, 24, 32, 48, 256];
    let mut png_blobs: Vec<(u32, Vec<u8>)> = Vec::with_capacity(sizes.len());

    for &size in sizes {
        let rgba = render_icon_rgba(size);
        let mut buf = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut buf, size, size);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder.set_compression(png::Compression::Best);
            encoder.set_filter(png::FilterType::Paeth);
            let mut writer = encoder.write_header().expect("png header");
            writer.write_image_data(&rgba).expect("png data");
        }
        png_blobs.push((size, buf));
    }

    let mut file = File::create(path)?;
    file.write_all(&0u16.to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&(png_blobs.len() as u16).to_le_bytes())?;

    let mut offset: u32 = 6 + (png_blobs.len() as u32) * 16;
    for &(size, ref blob) in &png_blobs {
        let dim: u8 = if size >= 256 { 0 } else { size as u8 };
        file.write_all(&[dim, dim, 0, 0])?;
        file.write_all(&1u16.to_le_bytes())?;
        file.write_all(&32u16.to_le_bytes())?;
        file.write_all(&(blob.len() as u32).to_le_bytes())?;
        file.write_all(&offset.to_le_bytes())?;
        offset += blob.len() as u32;
    }

    for (_, blob) in &png_blobs {
        file.write_all(blob)?;
    }
    Ok(())
}

#[inline]
fn clamp01(x: f32) -> f32 {
    x.clamp(0.0, 1.0)
}

#[inline]
fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp01((x - e0) / (e1 - e0));
    t * t * (3.0 - 2.0 * t)
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hw: f32, hh: f32, r: f32) -> f32 {
    let dx = (px - cx).abs() - (hw - r);
    let dy = (py - cy).abs() - (hh - r);
    let out = (dx.max(0.0).powi(2) + dy.max(0.0).powi(2)).sqrt();
    let inn = dx.max(dy).min(0.0);
    out + inn - r
}

#[inline]
fn blend(dst: [f32; 4], src: [f32; 4]) -> [f32; 4] {
    let sa = src[3];
    let da = dst[3];
    let out_a = sa + da * (1.0 - sa);
    if out_a <= 1e-6 {
        return [0.0; 4];
    }
    let inv = 1.0 - sa;
    [
        (src[0] * sa + dst[0] * da * inv) / out_a,
        (src[1] * sa + dst[1] * da * inv) / out_a,
        (src[2] * sa + dst[2] * da * inv) / out_a,
        out_a,
    ]
}

/// Minimalist modern obsidian-and-white Dynamic Island icon (zero neon/blue-purple gradients).
fn sample_icon(u: f32, v: f32, px_size: f32) -> [f32; 4] {
    let x = u * 256.0;
    let y = v * 256.0;
    let aa = (256.0 / px_size).max(1.0);

    // 1. Matte Obsidian Squircle (#141417 with subtle neutral vertical depth)
    let d_bg = sd_rounded_box(x, y, 128.0, 128.0, 112.0, 112.0, 52.0);
    let bg_mask = 1.0 - smoothstep(-aa * 0.7, aa * 0.7, d_bg);
    if bg_mask <= 0.001 {
        return [0.0; 4];
    }

    let shade = 0.078 + (1.0 - v) * 0.018;
    let mut col = [shade, shade, shade + 0.008, bg_mask];

    // Subtle 1px neutral top-to-bottom hairline border
    let d_rim = (d_bg + 1.8).abs() - 1.5;
    let rim_mask = (1.0 - smoothstep(-aa * 0.6, aa * 0.6, d_rim)) * bg_mask;
    if rim_mask > 0.001 {
        col = blend(col, [1.0, 1.0, 1.0, 0.11 * rim_mask]);
    }

    // 2. Crisp Pure White Dynamic Island Capsule (#F4F4F5)
    let d_pill = sd_rounded_box(x, y, 128.0, 128.0, 84.0, 30.0, 30.0);
    let pill_mask = 1.0 - smoothstep(-aa * 0.7, aa * 0.7, d_pill);
    if pill_mask > 0.001 {
        col = blend(col, [0.957, 0.957, 0.961, pill_mask]);
    }

    // 3. Minimalist Left Sensor Dot (#141417)
    let d_dot = ((x - 76.0).powi(2) + (y - 128.0).powi(2)).sqrt() - 11.0;
    let dot_mask = (1.0 - smoothstep(-aa * 0.7, aa * 0.7, d_dot)) * pill_mask;
    if dot_mask > 0.001 {
        col = blend(col, [0.078, 0.078, 0.090, dot_mask]);
    }

    // 4. Minimalist 3-Bar Sound Cutout on Right (#141417)
    let bars: &[(f32, f32)] = &[(152.0, 8.0), (168.0, 16.0), (184.0, 6.0)];
    for &(bx, half_h) in bars {
        let d_bar = sd_rounded_box(x, y, bx, 128.0, 4.0, half_h, 4.0);
        let bar_mask = (1.0 - smoothstep(-aa * 0.7, aa * 0.7, d_bar)) * pill_mask;
        if bar_mask > 0.001 {
            col = blend(col, [0.078, 0.078, 0.090, bar_mask]);
        }
    }

    col
}

fn render_icon_rgba(size: u32) -> Vec<u8> {
    let mut out = vec![0u8; (size * size * 4) as usize];
    let samples = if size <= 48 { 4 } else { 2 };
    let inv_s = 1.0 / (samples as f32);
    let inv_n = 1.0 / ((samples * samples) as f32);

    for py in 0..size {
        for px in 0..size {
            let mut acc = [0.0f32; 4];
            for sy in 0..samples {
                for sx in 0..samples {
                    let u = (px as f32 + (sx as f32 + 0.5) * inv_s) / (size as f32);
                    let v = (py as f32 + (sy as f32 + 0.5) * inv_s) / (size as f32);
                    let c = sample_icon(u, v, size as f32);
                    acc[0] += c[0] * c[3];
                    acc[1] += c[1] * c[3];
                    acc[2] += c[2] * c[3];
                    acc[3] += c[3];
                }
            }
            let a = acc[3] * inv_n;
            let (r, g, b) = if a > 1e-6 {
                (acc[0] * inv_n / a, acc[1] * inv_n / a, acc[2] * inv_n / a)
            } else {
                (0.0, 0.0, 0.0)
            };
            let idx = ((py * size + px) * 4) as usize;
            out[idx] = (clamp01(r) * 255.0).round() as u8;
            out[idx + 1] = (clamp01(g) * 255.0).round() as u8;
            out[idx + 2] = (clamp01(b) * 255.0).round() as u8;
            out[idx + 3] = (clamp01(a) * 255.0).round() as u8;
        }
    }
    out
}

#[repr(C)]
struct D3DBlobVtbl {
    query_interface: usize,
    add_ref: usize,
    release: unsafe extern "system" fn(*mut D3DBlob) -> u32,
    get_buffer_pointer: unsafe extern "system" fn(*mut D3DBlob) -> *const core::ffi::c_void,
    get_buffer_size: unsafe extern "system" fn(*mut D3DBlob) -> usize,
}

#[repr(C)]
struct D3DBlob {
    vtbl: *const D3DBlobVtbl,
}

#[link(name = "d3dcompiler")]
extern "system" {
    fn D3DCompile(
        p_src_data: *const core::ffi::c_void,
        src_data_size: usize,
        p_source_name: *const u8,
        p_defines: *const core::ffi::c_void,
        p_include: *const core::ffi::c_void,
        p_entrypoint: *const u8,
        p_target: *const u8,
        flags1: u32,
        flags2: u32,
        pp_code: *mut *mut D3DBlob,
        pp_error_msgs: *mut *mut D3DBlob,
    ) -> i32;
}

fn compile_hlsl_shader(src_path: &Path, entry: &str, target: &str, out_path: &Path) {
    let source = fs::read(src_path).expect("failed to read HLSL shader source");
    let src_name = format!("{}\0", src_path.display());
    let entry_c = format!("{entry}\0");
    let target_c = format!("{target}\0");
    let mut code: *mut D3DBlob = core::ptr::null_mut();
    let mut errors: *mut D3DBlob = core::ptr::null_mut();
    // D3DCOMPILE_OPTIMIZATION_LEVEL3 = 1 << 15
    const D3DCOMPILE_OPT3: u32 = 1 << 15;
    let hr = unsafe {
        D3DCompile(
            source.as_ptr().cast(),
            source.len(),
            src_name.as_ptr(),
            core::ptr::null(),
            core::ptr::null(),
            entry_c.as_ptr(),
            target_c.as_ptr(),
            D3DCOMPILE_OPT3,
            0,
            &mut code,
            &mut errors,
        )
    };
    if hr < 0 {
        let msg = if !errors.is_null() {
            unsafe {
                let ptr = ((*(*errors).vtbl).get_buffer_pointer)(errors).cast::<u8>();
                let len = ((*(*errors).vtbl).get_buffer_size)(errors);
                let text = String::from_utf8_lossy(core::slice::from_raw_parts(ptr, len)).into_owned();
                ((*(*errors).vtbl).release)(errors);
                text
            }
        } else {
            format!("HRESULT 0x{:08X}", hr as u32)
        };
        if !code.is_null() {
            unsafe {
                ((*(*code).vtbl).release)(code);
            }
        }
        panic!("HLSL compile failed for {entry} ({target}): {msg}");
    }
    if !errors.is_null() {
        unsafe {
            ((*(*errors).vtbl).release)(errors);
        }
    }
    assert!(!code.is_null(), "D3DCompile succeeded without bytecode blob");
    let bytes = unsafe {
        let ptr = ((*(*code).vtbl).get_buffer_pointer)(code).cast::<u8>();
        let len = ((*(*code).vtbl).get_buffer_size)(code);
        let slice = core::slice::from_raw_parts(ptr, len).to_vec();
        ((*(*code).vtbl).release)(code);
        slice
    };
    fs::write(out_path, bytes).expect("failed to write compiled shader .cso");
}
