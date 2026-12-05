# Wacisland Rust 源码学习指南

> 源码位置：`C:/Users/hengdeng/WorkBuddy/2026-12-05-12-52-18/Wacisland`
> 版本：0.5.0（Cargo.toml）｜ Edition 2021 ｜ 约 29,600 行 Rust
> 项目性质：纯 Rust 编写的 Windows 原生「灵动岛」，直接调用 Win32 / Direct3D 11 / Direct2D 1.3 / DirectWrite / Windows.UI.Composition / WASAPI / SMTC，**没有** winit、tao、tokio、wgpu 等框架。

---

## 1. 先建立全局地图

### 1.1 一句话理解它在做什么

后台线程从 Windows 媒体会话（SMTC）、WASAPI 回环音频、歌词源、toast 数据库抓数据 → 通过 channel + `PostMessage` 通知 UI 线程 → UI 线程在手写消息循环里调用 `tick_and_render` → Direct2D 画文字/图标，D3D11 + 着色器画液态玻璃，Composition 画亚克力背景。

### 1.2 模块分层

```
src/main.rs ──────────────────────────────────────────────────────
  │ 入口 · 单实例锁 · 手写消息循环 · AppState · 三个 WndProc · GPU 恢复
  │
  ├─ 基础设施    config.rs        serde 配置、原子保存、数值消毒
  │              logger.rs        OnceLock 日志 + panic hook + SEH 过滤器
  │              physics.rs       解析式阻尼弹簧（纯数学）
  │              desktop.rs       自启注册表、全屏检测、Z 序守卫、未导出 API
  │
  ├─ 图形 gfx/   mod.rs           GpuContext：D3D11/DXGI/D2D/DWrite 设备工厂
  │              backdrop.rs      Windows.UI.Composition 亚克力背景 + Win10 回退
  │              liquid_glass.rs  前景液态玻璃：D3D11 全屏三角形 + DXGI 桌面复制
  │              album_art.rs     WIC/GDI 封面解码 → BGRA 像素 → D2D 位图
  │              svg.rs           D2D SVG 矢量图标缓存
  │
  ├─ 主界面      island/mod.rs    状态机、布局、输入、动画调度（2342 行）
  │              island/renderer.rs  纯绘制层（4292 行，全项目最大）
  │              island/region.rs / side.rs   HRGN 裁剪与侧边几何
  │
  ├─ 数据源      smtc.rs          媒体会话快照 + 播放控制
  │              audio.rs         WASAPI loopback + FFT → 5 段频谱
  │              lyrics/*         5 个歌词源 + 评分 + LRC 解析 + WinHTTP
  │              toast.rs         Windows toast 数据库监听与激活
  │
  ├─ 周边        settings/*       设置窗口（3595 行，enum 驱动 UI）
  │              tray.rs          托盘图标与 GPU 自绘右键菜单
  │              update/*         检查/下载/校验/安装/回滚
  │              xiaoyu/*         虚拟角色：rig、表情、行为状态机、绘制
  │
  └─ build.rs ── 编译期：程序生成 ICO、D3DCompile 编译 HLSL、嵌入 Windows 资源
```

### 1.3 渲染的「两层玻璃」

理解这个，图形模块就通了：

1. **背景层**（`gfx/backdrop.rs`）：在 HWND 之后用 Composition 视觉树 `HostBackdropBrush → GaussianBlur → Saturation`，裁成胶囊形状 = 原生亚克力。
2. **前景层**（`gfx/liquid_glass.rs` + Direct2D）：在同一个 SwapChain 后缓冲上，**先**用 D3D11 画液态玻璃（折射/色散/高光），**再**用 D2D `BeginDraw()` 画文字图标，**最后** Present。零额外 blit。

---

## 2. 推荐学习路线（由易到难）

### 阶段 1：先读「没有 unsafe 的纯 Rust」（建立信心）

| 顺序 | 文件与行号 | 学什么 |
| --- | --- | --- |
| 1 | `src/physics.rs` 全文（135 行） | `derive(Copy)`、`#[inline]`、闭式解动画、区间断言单测 |
| 2 | `src/lyrics/lrc.rs:31-112`（`parse_lrc`） | 字符串处理、迭代器、`Option` 链 |
| 3 | `src/lyrics/scoring.rs:206-289`（`score_candidate`） | 归一化 + 加权评分 + `Option<i32>` 表达「不参与比较」 |
| 4 | `src/update/mod.rs:25-59` | 自定义 Error 枚举 + `Display` + `From` + `?` |
| 5 | `src/config.rs:25-49, 143-196, 290-332` | serde `default`/`alias`/`flatten`、原子写文件 |

> 小练习：`cd Wacisland && cargo test physics` —— 这些测试不碰 Win32，能直接跑。

### 阶段 2：并发与状态共享（Rust 的核心优势）

| 顺序 | 文件与行号 | 学什么 |
| --- | --- | --- |
| 6 | `src/smtc.rs:722-742`（`publish_media`） | `Arc<Mutex<Arc<T>>>`、`Arc::make_mut` 写时复制、显式 `drop` 提前释放锁 |
| 7 | `src/smtc.rs:119-141` | 控制器模式：共享状态 + 命令 channel + worker 线程 |
| 8 | `src/audio.rs:36-73` | `Arc<[AtomicU32; 5]>` 无锁频谱；`atomic f32` 用 `to_bits/from_bits` |
| 9 | `src/update/dialog.rs:122-133`（`launch_worker`） | 泛型 + `impl FnOnce() -> Result<T>` + `move` + channel，一个函数七种武器 |
| 10 | `src/lyrics/mod.rs:88-96` | `slice::partition_point` 二分查找 + `checked_sub` 防下溢 |

### 阶段 3：安全边界（unsafe / FFI / RAII）

| 顺序 | 文件与行号 | 学什么 |
| --- | --- | --- |
| 11 | `src/logger.rs:11-14, 46-68, 81-100` | `OnceLock<Mutex<File>>`、`Box<dyn Fn>` panic hook、`Any::downcast_ref`、SEH 回调 |
| 12 | `src/gfx/mod.rs:54-115` | 硬件失败降级 WARP；`windows` crate 的 `Result<HRESULT>` + `?` + `.cast()` |
| 13 | `src/desktop.rs:209-227` | `GetProcAddress` + `transmute` 调用未导出 API（高危但经典） |
| 14 | `src/gfx/liquid_glass.rs:213-221, 418` | `FrameGuard` + `Drop` 保证 DXGI `ReleaseFrame` 配对 |
| 15 | `src/gfx/liquid_glass.rs:52-53, 110-120` | `include_bytes!` 嵌入编译期 HLSL；`#[repr(C)]` 与着色器 cbuffer 对齐 |
| 16 | `build.rs:214-243, 269-300` | 手写 COM vtable，`extern "system"` + `#[link]`，内存生命周期 |

### 阶段 4：状态机与大型 UI（最后读）

| 顺序 | 文件与行号 | 学什么 |
| --- | --- | --- |
| 17 | `src/island/mod.rs:114-278` | `PagePhase` 五态 + `SessionPager`：动画状态机 |
| 18 | `src/update/dialog.rs:41-60` | `Phase` 枚举携带 Receiver/取消标志，状态切换自动释放资源 |
| 19 | `src/xiaoyu/rig.rs:21-132`、`expression.rs:4-36,119-214` | 仿射变换 POD 结构 + 弹簧解算 + enum 表情状态机 |
| 20 | `src/island/region.rs:52-124`、`side.rs:144-221` | unsafe Win32 封装 + 几何 hit-test 单测 |
| 21 | `src/main.rs:564-893` | 手写 WndProc 消息分发；重点看 861 与 1123 行的重入规避 |
| 22 | `src/island/renderer.rs`、`settings/mod.rs`、`toast.rs` | 数千行绘制/UI，按需跳读，不必通读 |

---

## 3. 十个值得精读的 Rust 知识点（全部来自本项目真实代码）

### 3.1 全局可变状态：两种内部可变性的分工

```rust
// src/main.rs:154-156
thread_local! {
    static APP: RefCell<Option<AppState>> = const { RefCell::new(None) };
}
```

- 三个 WndProc 都在 UI 线程 → 用 `thread_local! + RefCell`，无锁、无 mutex 毒化问题。
- `const { ... }` 是 Rust 1.79 起稳定的内联 const 块，让 `RefCell::new(None)` 在编译期求值。
- 跨线程则用 `OnceLock<Mutex<File>>`（`logger.rs:11`）或 `Arc<Mutex<T>>`（`smtc.rs:119`）。
- 所有权交接发生在 `main.rs:336-339`：初始化阶段独占的 `state` 被 `move` 进 `Option`，之后所有 WndProc 只能通过 `APP.with` 借用。

### 3.2 ⚠️ 最大的坑：`RefCell` 重入 panic

```rust
// src/main.rs:1122-1132（注释是原文）
// Run modal window drag OUTSIDE APP RefCell borrow so Wacisland never freezes/drops messages!
if start_drag {
    let _ = ReleaseCapture();
    SendMessageW(hwnd, WM_NCLBUTTONDOWN, WPARAM(HTCAPTION as usize), LPARAM(0));
    return LRESULT(0);
}
```

`SendMessageW` 是**同步**调用，会阻塞到用户松开鼠标，期间其它窗口消息仍要进 WndProc。如果它在 `APP.borrow_mut()` 期间执行，重入会触发 `BorrowMutError`；而 release profile 是 `panic = "abort"`，直接进程崩溃。项目用局部标志 `start_drag` / `pending_menu: Option<Option<(i32,i32)>>`（`main.rs:575, 861-886`）把动作**延迟到借用结束之后**执行。这是本项目最值得学习的工程模式。

### 3.3 enum 状态机代替布尔标志堆砌

```rust
// src/island/mod.rs:114-121
enum PagePhase {
    Idle,
    WindUp,
    Exit,
    WaitSwap,
    Enter,
}
```

```rust
// src/xiaoyu/motion.rs:68-74 —— variant 自带参数
pub enum XiaoyuLifecycle {
    Hidden,
    Entering(EnterStyle),
    Active,
    Exiting(ExitStyle),
}
```

带数据的 variant 把「状态」和「该状态需要的参数」绑在一起，编译器保证 `match` 穷尽。同样的手法还见于 `update/dialog.rs:41-60` 的 `Phase`（`Checking { worker: Receiver<...>, cancelled: Arc<AtomicBool>, manual: bool }`）——切换状态时资源自动析构。

### 3.4 `Result` / `?` / `let-else` / `.ok()?` 的组合拳

```rust
// src/smtc.rs:727
let Ok(mut current) = state.lock() else { return };

// src/gfx/liquid_glass.rs:295-299 —— 失败就跳过本帧
fn ensure_context(&mut self, gpu: &GpuContext) -> Option<ID3D11DeviceContext> {
    if self.d3d_ctx.is_none() {
        self.d3d_ctx = unsafe { gpu.d3d_device.GetImmediateContext().ok() };
    }
    self.d3d_ctx.clone()
}
```

同一份代码里：`?` 在 `Result` 函数传播 `Error`，在 `Option` 函数传播 `None`；`.ok()` 把 `Result` 降级成 `Option`；`let-else` 让「拿不到锁就算了」一行写完。

### 3.5 自定义错误类型的教科书结构

```rust
// src/update/mod.rs:25-59
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Error {
    Cancelled,
    Message(&'static str),
    Http(u32),
    Io(io::Error),
    Windows(windows::core::Error),
}

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self { Self::Io(value) }
}
```

`Display` 里还用 `Self::Http(403 | 429)` 模式匹配给出本土化提示。`From` 实现让 `?` 自动把底层错误包进 `Error`。

### 3.6 `Arc::make_mut` 写时复制 + 差异通知

```rust
// src/smtc.rs:722-742（节选）
let Ok(mut current) = state.lock() else { return };
let changed = current.has_session != next.has_session
    || current.is_playing != next.is_playing
    /* ... 多个字段比较 ... */
    || (current.live_position_secs() - next.position_secs).abs() > 0.8;
*Arc::make_mut(&mut *current) = next;
drop(current);          // 关键：先释放锁
if changed {
    post_notify(notify_hwnd);
}
```

`Arc<Mutex<Arc<MediaSnapshot>>>` 双层结构：内层 `Arc` 让读者廉价克隆快照，外层 `Mutex` 只保护「替换指针」这一瞬间。`Arc::make_mut` 在只有一个引用时原地改，多个引用时才克隆（COW）。显式 `drop(current)` 避免在持锁时发消息。

### 3.7 原子变量的三种用法

```rust
// src/audio.rs:36-50 —— 用 AtomicU32 存 f32
let bands: Arc<[AtomicU32; 5]> = Arc::new(std::array::from_fn(|_| AtomicU32::new(0.0f32.to_bits())));
// 读取时 f32::from_bits(v.load(Ordering::Relaxed))
```

```rust
// src/gfx/mod.rs:427-434 —— AtomicU8 做一次性缓存
static SYSTEM_THEME: AtomicU8 = AtomicU8::new(0); // 0=未初始化 1=亮 2=暗
```

```rust
// src/desktop.rs:379-405 —— HWND 不是 Send，转成 isize 跨线程传
ZORDER_NOTIFY_HWND.store(island.0 as isize, Ordering::Release);
// 回调线程：HWND(value as *mut c_void)，配 Ordering::Acquire
```

### 3.8 泛型 worker 启动器

```rust
// src/update/dialog.rs:122-133
fn launch_worker<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<Receiver<Result<T>>> {
    let (send, receive) = mpsc::channel();
    std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let _ = send.send(work());
        })?;
    Ok(receive)
}
```

一个函数里集齐：泛型参数、`impl Trait` 参数、闭包、`move` 捕获、mpsc channel、`thread::Builder`、`?` 传播。项目里 `lyrics`、`toast`、`smtc`、`audio` 都遵循同一模式：**worker → channel → `PostMessageW` → WndProc → 重绘**。

### 3.9 RAII / `Drop`：把「配对操作」绑到作用域

```rust
// src/gfx/liquid_glass.rs:213-221
struct FrameGuard(IDXGIOutputDuplication);

impl Drop for FrameGuard {
    fn drop(&mut self) {
        unsafe { let _ = self.0.ReleaseFrame(); }
    }
}
// 使用：let _guard = FrameGuard(duplication.clone()); 之后即使 return 也会释放
```

同类例子：`TopmostEventGuard`（`desktop.rs:408-419`）卸载 WinEvent hook；`InternetHandle`（`lyrics/http.rs:28-34`）关闭 WinHTTP handle；`WindowSwapChainComposition`（`backdrop.rs:840-844`）断开视觉树根。

### 3.10 serde 兼容旧配置

```rust
// src/config.rs:25-31
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GlassMaterial {
    #[serde(alias = "Obsidian")]   // 旧版本的取值仍可反序列化
    Solid,
    Acrylic,
    LiquidGlass,
}
```

```rust
// src/config.rs:143-196（节选）—— 结构体级 default + 吞掉未知字段
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub material: GlassMaterial,
    // ... 50+ 字段
    #[serde(flatten)]
    extra: BTreeMap<String, serde_json::Value>,
}
```

加载时先 `trim_start_matches('\u{FEFF}')` 去掉 UTF-8 BOM，失败只记 warn 并回退 `default()`，绝不因配置损坏阻止启动（`config.rs:290-314`）。保存用 `(|| { ... })()` 立即调用闭包包住多个 `?`，写临时文件 → `sync_all()` → `drop(file)`（Windows 上文件被占用不能 rename）→ `fs::rename` 原子替换（`config.rs:316-332`）。

---

## 4. unsafe / FFI 速查（想学系统编程重点看）

| 手法 | 位置 | 说明 |
| --- | --- | --- |
| `unsafe extern "system" fn` | `main.rs:564, 895, 978` | WndProc 回调必须显式 ABI；x64 上与 C 一致但仍需标注 |
| `w!` / `s!` 宏 | 全项目 | 编译期生成 UTF-16 `PCWSTR` / ANSI `PCSTR` |
| `&mut *(lparam.0 as *mut WINDOWPOS)` | `main.rs:624` | 把 `LPARAM` 转型并改写系统结构 |
| `let-else` + 三步符号扩展 | `main.rs:556-562` | `(lp.0 & 0xFFFF) as i16 as i32`，先解释成有符号再扩展 |
| 未导出 API 动态解析 | `desktop.rs:209-227` | 函数指针类型别名 + `GetProcAddress` + `std::mem::transmute`；失败回退标准 API |
| `#[implement(...)]` 实现 COM | `backdrop.rs:42-55, 171-331`、`audio.rs:111-141` | 宏生成 `_Impl` trait 与 vtable；`&self` 签名迫使可变状态用 `RefCell` |
| `#[repr(C)]` 与裸指针 | `liquid_glass.rs:110-120`、`build.rs:214-226` | 常量缓冲与 HLSL cbuffer 逐字节对齐；手写 COM vtable |
| `copy_nonoverlapping` 映射常量 | `liquid_glass.rs:763-783` | `Map(WRITE_DISCARD)` → 拷贝 → `Unmap`，并缓存 `last_cb` 跳过重复上传 |
| `include_bytes!(concat!(env!("OUT_DIR"), ...))` | `liquid_glass.rs:52-53` | 嵌入 build.rs 编译好的着色器二进制（注意是 `include_bytes!` 不是 `include_str!`） |
| `unsafe impl Send` | `update/install.rs:34-37` | 内核事件句柄可跨线程；用注释书面论证 unsafe 正当性 |

---

## 5. 动手建议

1. **先跑测试**：`cargo test physics`（纯数学，最容易验证）。然后试试 `cargo test --lib` 看 config / lyrics / audio FFT 的单测。
2. **跟一条消息走完全程**：从 `smtc.rs` 的 `publish_media` → `post_notify` → `main.rs:564` 的 `WM_APP_SMTC_UPDATED` → `island/mod.rs::tick_and_render` → `island/renderer.rs::render`。这条链贯穿整个项目。
3. **做一个小改动**：给 `physics.rs` 的 spring 参数加一个单测；或仿照 `update/mod.rs` 给你自己的错误类型加 `From` 实现；或给 `gfx/svg.rs:10` 的 `IconKind` 加一个图标（注意要让 `build_svg_xml` 的 `match` 穷尽）。
4. **构建前提**：需要 Rust MSVC 工具链（`x86_64-pc-windows-msvc`）、Visual Studio Build Tools（C++ 工作负载）和 Windows SDK，然后 `cargo build --release --locked`。缺 MSVC 链接器时 README 给了 winget 安装命令。`build.rs` 依赖 `d3dcompiler` 和 `embed-resource`，Linux/macOS 无法构建。
5. **调试技巧**：`--settings` 参数直接打开设置；日志在 exe 同目录 `logs/wacisland.log`（2 MiB 轮转），panic hook 和 SEH 过滤器都会写日志。

---

## 6. 文件速查表

| 文件 | 行数 | 职责 | 难度 |
| --- | ---: | --- | --- |
| `src/physics.rs` | 135 | 解析式阻尼弹簧、插值和单测 | ★ |
| `src/logger.rs` | 130 | 日志轮转、panic hook、SEH 过滤 | ★★ |
| `src/lyrics/lrc.rs` / `scoring.rs` | 260 / 556 | LRC 解析、匹配评分 | ★ |
| `src/update/mod.rs` | 351 | 错误类型、版本比较、校验 | ★★ |
| `src/config.rs` | 511 | serde 配置、消毒、原子保存 | ★★ |
| `src/desktop.rs` | 536 | 自启、全屏检测、Z 序守卫、未导出 API | ★★★ |
| `src/audio.rs` | 625 | WASAPI、FFT、无锁频谱 | ★★★ |
| `src/smtc.rs` | 883 | 媒体会话、控制、封面 | ★★ |
| `src/lyrics/http.rs` | 300 | WinHTTP 异步回调 + channel | ★★★ |
| `src/lyrics/mod.rs` | 1201 | 并发抓取、generation 取消、LRU | ★★★ |
| `src/xiaoyu/rig.rs` / `expression.rs` | 419 / 241 | 骨骼解算、表情状态机 | ★★ |
| `src/island/region.rs` / `side.rs` | 249 / 221 | HRGN 裁剪、侧边几何 | ★★ |
| `src/gfx/mod.rs` | 475 | GPU 设备工厂、降级、主题探测 | ★★ |
| `src/gfx/svg.rs` / `album_art.rs` | 210 / 239 | 矢量图标缓存、封面解码 | ★★ |
| `src/gfx/backdrop.rs` | 891 | Composition 亚克力、Win10 回退 | ★★★ |
| `src/gfx/liquid_glass.rs` | 1403 | D3D11 液态玻璃、桌面复制 | ★★★★ |
| `src/island/mod.rs` | 2342 | 岛窗口状态机与调度 | ★★★ |
| `src/settings/mod.rs` | 3595 | enum 驱动的设置窗口 | ★★★ |
| `src/island/renderer.rs` | 4292 | Direct2D 绘制与命中测试 | ★★★★ |
| `src/main.rs` | 1151 | 入口、消息循环、重入规避 | ★★★★ |
| `build.rs` | 303 | ICO 生成、HLSL 编译、资源嵌入 | ★★★ |

---

## 7. 一个提醒

这个项目**没有**用 `dyn` trait object（全项目 `src/` 下几乎没有动态分发），UI 与数据流完全靠 enum + 泛型 + 具体类型组织。这是性能敏感桌面应用里刻意的架构选择——读代码时不要期待传统 OOP 的「接口→实现」结构，而要顺着 **enum variant → match 分支** 去理解控制流。
