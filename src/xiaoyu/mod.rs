//! 小雨（Xiaoyu）桌面助手模块的对外门面。
//!
//! 架构位置：这是 `xiaoyu` 子系统的唯一入口，上层（灵动岛窗口/渲染调度）只通过
//! 这里重新导出的类型与常量与小雨交互，不直接依赖内部子模块的路径。
//! 内部划分为四层：
//! - `motion`：状态机与动画曲线，决定「现在该是什么姿态/表情」；
//! - `rig`：三节点骨骼解算，把目标姿态平滑成世界矩阵；
//! - `expression`：表情目录与眨眼/特效驱动；
//! - `render`：Direct2D 绘制，把骨骼矩阵应用到预制路径上。
//!
//! 关键设计与坑：
//! - 只重导出稳定接口（控制器/帧/渲染器/几个尺寸常量），其余类型由调用方按需
//!   通过 `xiaoyu::motion::...` 等显式路径访问，避免门面层变成万能 `pub use`。
//! - 文件末尾的 `perf_bench` 是 `#[ignore]` 的硬件基准测试，不参与常规 `cargo test`，
//!   因为它会创建真实 GPU 设备并做 1800 帧绘制，需要手动 `--ignored` 触发。
pub mod expression;
pub mod motion;
pub mod render;
pub mod rig;

// 重新导出运动层最常用的类型与尺寸常量，上层无需关心它们定义在哪个子模块。
pub use motion::{
    XiaoyuChatWave, XiaoyuController, XiaoyuFrame, XIAOYU_COMPACT_H, XIAOYU_COMPACT_REST_W,
    XIAOYU_EXPANDED_H,
};
// 渲染器是上层唯一需要的绘制入口，隐藏其内部实现细节。
pub use render::XiaoyuRenderer;

#[cfg(test)]
mod perf_bench {
    use super::*;
    use crate::xiaoyu::motion::XIAOYU_COMPACT_UNIT_DIP;
    use std::time::Instant;
    use windows::Win32::Graphics::Direct2D::Common::{D2D_POINT_2F, D2D_RECT_F};
    use windows::Win32::Graphics::Direct2D::{
        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_ELLIPSE, D2D1_ROUNDED_RECT,
        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
    };
    use windows::Win32::System::ProcessStatus::EmptyWorkingSet;
    use windows::Win32::System::Threading::GetCurrentProcess;

    use crate::gfx::{get_process_memory_mb, rgba, GpuContext};
    use crate::xiaoyu::motion::{EnterStyle, ExitStyle};

    /// 小雨渲染的显存/内存占用与逐帧耗时基准（需手动 `cargo test -- --ignored` 运行）。
    ///
    /// 之所以设成 `#[ignore]`：它需要真实 GPU、跑 2400+ 帧并主动 `Flush` 与
    /// `EmptyWorkingSet`，在无显卡的 CI 上必然失败，也会显著拖慢常规测试。
    #[test]
    #[ignore = "hardware GPU memory and frame-time benchmark for Xiaoyu Assistant"]
    fn benchmark_xiaoyu_gpu_memory_and_frame_time() {
        let gpu = GpuContext::new().expect("GpuContext::new");
        let dc = gpu.create_device_context(96.0).expect("create_device_context");
        let d3d_ctx = unsafe { gpu.d3d_device.GetImmediateContext().expect("d3d ctx") };
        // 用一个固定尺寸的离屏位图代替窗口表面，保证测量结果不受窗口尺寸/DPI 影响。
        let target = gpu
            .create_offscreen_bitmap(&dc, 680, 224, 96.0)
            .expect("create_offscreen_bitmap");
        let brush = unsafe {
            dc.SetTarget(&target);
            dc.CreateSolidColorBrush(&rgba(1.0, 1.0, 1.0, 1.0), None)
                .expect("CreateSolidColorBrush")
        };

        // 采样当前进程工作集/私有内存，并打印带标签的一行，便于人工对照各阶段增量。
        let log_mem = |tag: &str| {
            let (ws, priv_mb) = get_process_memory_mb();
            println!("{tag:<28} WS={ws:6.2} MB | Priv={priv_mb:6.2} MB");
            (ws, priv_mb)
        };

        println!("=== XIAOYU MEMORY BREAKDOWN ({}) ===", gpu.gpu_name);
        log_mem("0. After GpuContext+DC:");

        // Phase A: 600 baseline pill frames (NO Xiaoyu) with Flush every 4 frames
        // 中文：先测「只有灵动岛胶囊、没有小雨」的基线，后续增量才有可比对象。
        for i in 0..600 {
            unsafe {
                dc.BeginDraw();
                dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                dc.Clear(Some(&rgba(0.0, 0.0, 0.0, 0.0)));
                brush.SetColor(&rgba(0.055, 0.055, 0.065, 1.0));
                dc.FillRoundedRectangle(
                    &D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F { left: 280.0, top: 10.0, right: 400.0, bottom: 38.0 },
                        radiusX: 14.0,
                        radiusY: 14.0,
                    },
                    &brush,
                );
                brush.SetColor(&rgba(0.95, 0.95, 0.96, 1.0));
                dc.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: D2D_POINT_2F { x: 340.0 + (i % 10) as f32, y: 24.0 },
                        radiusX: 4.0,
                        radiusY: 4.0,
                    },
                    &brush,
                );
                let _ = dc.EndDraw(None, None);
                // 每 4 帧 Flush 一次：既让 GPU 真正提交命令，又不至于让 Flush 本身主导耗时。
                if i % 4 == 3 {
                    d3d_ctx.Flush();
                }
            }
        }
        let (base_ws, base_priv) = log_mem("1. After 600 baseline pill:");

        // Phase B: Build Xiaoyu meshes + draw 1 frame
        // 中文：只画一帧，用于测量「首次构建网格/着色器」带来的一次性内存跃升。
        let mut ctrl = XiaoyuController::new(20261204);
        let mut renderer = XiaoyuRenderer::new();
        ctrl.start_enter_with_style(EnterStyle::JumpScare, XIAOYU_COMPACT_REST_W);
        ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, 10, 15, false);
        let f0 = ctrl.frame_for_stage(340.0, 24.0, XIAOYU_COMPACT_UNIT_DIP, 1.0);
        unsafe {
            dc.BeginDraw();
            dc.Clear(Some(&rgba(0.055, 0.055, 0.065, 1.0)));
            renderer.draw(&dc, &brush, &f0, true, 1.0);
            let _ = dc.EndDraw(None, None);
            d3d_ctx.Flush();
        }
        log_mem("2. After 1st Xiaoyu frame:");

        // Phase C: 1800 Xiaoyu frames with realistic pacing Flush
        // 中文：1800 帧里穿插多次入场/退场，覆盖不同动画分支，避免只测到单一代码路径。
        let mut frame_us = Vec::with_capacity(1800);
        for i in 0..1800 {
            // 在固定帧号处切换动画，保证每次运行的时间线完全一致，便于对比。
            if i == 600 {
                ctrl.start_exit_with_style(ExitStyle::LeapOut { to_right: true });
            } else if i == 660 {
                ctrl.start_enter_with_style(EnterStyle::SneakCrawl, XIAOYU_COMPACT_REST_W);
            } else if i == 1200 {
                ctrl.start_exit_with_style(ExitStyle::SneakOut);
            } else if i == 1260 {
                ctrl.start_enter_with_style(
                    EnterStyle::SlidePeek { from_left: true },
                    XIAOYU_COMPACT_REST_W,
                );
            }
            let t0 = Instant::now();
            // 用变化的波形值模拟真实音量，避免编译器/驱动对常量输入做特殊优化。
            ctrl.tick(1.0 / 60.0, XIAOYU_COMPACT_REST_W, ((i / 100) % 24) as u16, 15, false);
            let frame = ctrl.frame_for_stage(340.0, 24.0, XIAOYU_COMPACT_UNIT_DIP, 1.0);
            // 每 300 帧翻转一次深浅主题，覆盖两套配色分支。
            let is_dark = (i / 300) % 2 == 0;
            unsafe {
                dc.BeginDraw();
                dc.SetAntialiasMode(D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                dc.Clear(Some(&rgba(0.055, 0.055, 0.065, 1.0)));
                renderer.draw(&dc, &brush, &frame, is_dark, 1.0);
                let _ = dc.EndDraw(None, None);
                d3d_ctx.Flush();
            }
            frame_us.push(t0.elapsed().as_secs_f64() * 1_000_000.0);
            // Let GPU retire completed command buffers like real 60 FPS VSync pacing
            // 中文：每 30 帧睡 2ms，模拟 60FPS 垂直同步下 GPU 的退场节奏；
            // 否则连续满速提交会让命令队列无限增长，测出的内存是「未消费积压」而非真实占用。
            if i % 30 == 29 {
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            // 中途采样两次，便于判断内存是「一次性跃升」还是「持续泄漏」。
            if i == 299 {
                log_mem("2b. After  300 Xiaoyu frames:");
            } else if i == 899 {
                log_mem("2c. After  900 Xiaoyu frames:");
            }
        }
        let (end_ws, end_priv) = log_mem("3. After 1800 Xiaoyu frames:");

        // 主动释放缓存并收缩工作集，验证「退出/隐藏小雨后内存能否回到基线」。
        renderer.clear();
        gpu.trim_gpu_memory();
        unsafe {
            let _ = EmptyWorkingSet(GetCurrentProcess());
        }
        log_mem("4. After clear+Trim+EWS:");

        // 统计分位数：平均值容易被少量长尾帧拉高，p95 更能反映卡顿观感。
        frame_us.sort_by(|a, b| a.total_cmp(b));
        let avg_us = frame_us.iter().sum::<f64>() / frame_us.len() as f64;
        let p50_us = frame_us[frame_us.len() / 2];
        let p95_us = frame_us[(frame_us.len() * 95) / 100];
        let delta_ws = end_ws - base_ws;
        let delta_priv = end_priv - base_priv;
        println!("Delta vs baseline pill:      WS={delta_ws:+.3} MB | Priv={delta_priv:+.3} MB");
        println!("Tick+Draw+Flush Latency:     avg={avg_us:.1} us | p50={p50_us:.1} us | p95={p95_us:.1} us");
        // 红线：小雨带来的额外内存不得超过 3 MB——它是常驻挂件，不能占用可观资源。
        assert!(
            delta_ws < 3.0 && delta_priv < 3.0,
            "Xiaoyu memory delta exceeded 3.0 MB redline: WS={delta_ws:+.2} MB, Priv={delta_priv:+.2} MB"
        );
        assert!(avg_us < 500.0, "Frame latency too high: {avg_us:.1} us");
    }
}
