//! # 日志与崩溃记录
//!
//! 项目要求「单文件便携」，所以日志直接写到 exe 同目录的 `logs/wacisland.log`。
//! 本模块建立三层兜底，保证程序异常退出时至少留下线索：
//!
//! 1. **常规日志**：`info` / `warn` / `error` 三个入口，写文件后立即 flush。
//! 2. **Rust panic hook**：捕获 `panic!`，记录线程名、源码位置和 payload。
//! 3. **Win32 SEH 过滤器**：捕获空指针、访问违例等「Rust 拦不住」的原生异常。
//!
//! 日志文件超过 2 MiB 时轮转为 `wacisland.log.1`（只保留一份历史）。
//!
//! 全局状态用 `OnceLock<Mutex<File>>`：只在启动时初始化一次，之后所有线程
//! 通过 `Mutex` 串行写入，避免日志行交错。

use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows::Win32::System::Diagnostics::Debug::{
    SetUnhandledExceptionFilter, EXCEPTION_CONTINUE_SEARCH, EXCEPTION_POINTERS,
};
use windows::Win32::System::SystemInformation::GetLocalTime;

/// 已打开的日志文件句柄。`OnceLock` 保证全进程只初始化一次，且读取无需加锁。
static LOG_FILE: OnceLock<Mutex<File>> = OnceLock::new();
/// 日志文件路径缓存。避免每次写日志都调用 `current_exe()`（会访问文件系统）。
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// 单个日志文件的大小上限：2 MiB，超过就轮转。
const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// 计算日志文件路径：优先 `exe 所在目录/logs/wacisland.log`。
///
/// 取不到 exe 路径时（极端情况）退化为当前工作目录下的相对路径，保证不 panic。
pub fn log_path() -> PathBuf {
    if let Some(p) = LOG_PATH.get() {
        return p.clone();
    }
    if let Ok(mut exe) = std::env::current_exe() {
        // 去掉文件名，得到 exe 所在目录
        exe.pop();
        let dir = exe.join("logs");
        let _ = fs::create_dir_all(&dir);
        return dir.join("wacisland.log");
    }
    PathBuf::from("wacisland.log")
}

/// Initializes portable file logging + Rust panic hook + Win32 SEH unhandled crash filter.
///
/// 初始化顺序是有讲究的：
/// 1. 先确定路径并缓存，避免后续 `current_exe()` 失败；
/// 2. 文件过大就先轮转，否则后续都是追加写；
/// 3. 打开文件后才安装 panic hook 和 SEH 过滤器，保证真的能写进去。
pub fn init() {
    let path = log_path();
    let _ = LOG_PATH.set(path.clone());

    // 超过上限就轮转：先删旧备份，再把当前文件改名为 .log.1
    if let Ok(meta) = fs::metadata(&path) {
        if meta.len() >= MAX_LOG_BYTES {
            let rotated = path.with_extension("log.1");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&path, &rotated);
        }
    }

    // create + append：不覆盖已有日志；打开失败也不影响程序运行
    if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = LOG_FILE.set(Mutex::new(file));
    }

    // Install Rust panic hook
    // 安装 Rust panic hook：`Box<dyn Fn>` 是 trait object，这里用闭包捕获日志文件。
    std::panic::set_hook(Box::new(|info| {
        // 线程名：后台 worker 线程当初都起了名字，这里能直接定位是谁崩的
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        // 源码位置（文件:行:列）
        let loc = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown".to_string());
        // payload 可能是 &str 或 String，用 downcast_ref 分别尝试。
        // 这是 `Any` 类型向下转型的典型用法。
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_string()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "non-string panic payload".to_string()
        };
        write_line(
            "FATAL",
            "PANIC",
            &format!("thread='{}' at {} :: {}", thread_name, loc, payload),
        );
    }));

    // Install Win32 native SEH crash handler
    // 安装 Windows 结构化异常（SEH）过滤器，兜住 Rust 无法捕获的访问违例等。
    unsafe {
        SetUnhandledExceptionFilter(Some(seh_exception_filter));
    }

    info(
        "BOOT",
        &format!("========== Wacisland v{} starting ==========", env!("CARGO_PKG_VERSION")),
    );
}

/// SEH 未处理异常回调。
///
/// `extern "system"` 是 Windows 回调约定的 ABI（x64 上与 C 一致）。
/// 返回 `EXCEPTION_CONTINUE_SEARCH` 表示「我不处理，继续交给系统」，让系统照常崩溃，
/// 我们只负责把现场写进日志。注意这里**绝不能**分配堆内存或加锁太久——
/// 崩溃现场堆可能已经损坏，所以只做最小化的格式化与写入。
unsafe extern "system" fn seh_exception_filter(info: *const EXCEPTION_POINTERS) -> i32 {
    if !info.is_null() {
        let rec = (*info).ExceptionRecord;
        if !rec.is_null() {
            let code = (*rec).ExceptionCode.0 as u32;
            let addr = (*rec).ExceptionAddress as usize;
            write_line(
                "FATAL",
                "SEH_CRASH",
                &format!(
                    "Unhandled Windows exception code=0x{:08X} addr=0x{:016X}",
                    code, addr
                ),
            );
        } else {
            write_line("FATAL", "SEH_CRASH", "Unhandled Windows exception (null record)");
        }
    }
    EXCEPTION_CONTINUE_SEARCH
}

/// 生成本地时间戳字符串，精确到毫秒。用 Win32 `GetLocalTime` 而不是标准库，
/// 是为了避免引入 chrono 之类的依赖（项目极度在意体积）。
fn timestamp_now() -> String {
    let st = unsafe { GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds
    )
}

/// 真正写文件的地方。格式：`[时间] [级别] [模块] 消息\r\n`。
///
/// 用 `\r\n` 是因为目标读者是 Windows 记事本之类的工具。
/// 拿不到锁（例如持锁线程 panic）时静默放弃，日志不能反过来让程序崩。
fn write_line(level: &str, module: &str, msg: &str) {
    let line = format!("[{}] [{}] [{}] {}\r\n", timestamp_now(), level, module, msg);
    if let Some(lock) = LOG_FILE.get() {
        if let Ok(mut f) = lock.lock() {
            let _ = f.write_all(line.as_bytes());
            // 立即 flush：崩溃时缓冲区内容会丢，宁可慢一点也要保住现场
            let _ = f.flush();
        }
    }
}

/// 记录一条 INFO 日志。
pub fn info(module: &str, msg: &str) {
    write_line("INFO", module, msg);
}

/// 记录一条 WARN 日志（可恢复的异常，例如配置损坏后用默认值启动）。
pub fn warn(module: &str, msg: &str) {
    write_line("WARN", module, msg);
}

/// 记录一条 ERROR 日志（功能失败，但进程还能继续跑）。
pub fn error(module: &str, msg: &str) {
    write_line("ERROR", module, msg);
}
