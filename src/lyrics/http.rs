//! 基于 WinHTTP 的极简异步 HTTP 客户端（零外部 crate 依赖）。
//!
//! 架构位置：`lyrics` 模块的网络底座，供歌词搜索/下载等上层调用；与 `update::http`
//! 是两条独立实现，避免一个模块的网络问题影响另一个。
//!
//! 关键设计与坑：
//! - 使用 `WINHTTP_FLAG_ASYNC` + 状态回调。WinHTTP 的回调在**线程池线程**上触发，
//!   不能直接操作 UI 状态，因此回调只把事件塞进 `mpsc` 通道，由调用线程同步等待。
//! - `CallbackState` 的所有权协议非常微妙：它先以裸指针形式交给 WinHTTP 作为
//!   `CONTEXT_VALUE`，随后立即 `Box::into_raw` 泄漏所有权；最终由
//!   `WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING` 回调负责 `Box::from_raw` 回收。
//!   任何提前返回的路径都必须确保句柄被关闭，否则会泄漏（`InternetHandle` 的 `Drop` 负责此事）。
//! - 所有等待都有「取消标志 + 绝对截止时间」双重约束，且 `recv_timeout` 使用小步长轮询，
//!   保证上层退出时能在一个步长内响应，不会被阻塞在网络 IO 上。
//! - `unsafe` 密集：回调参数是指针，缓冲区生命周期由 `CallbackState` 统一管理。
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_IO_PENDING;
use windows::Win32::Networking::WinHttp::*;

/// 单次 `WinHttpReadData` 的接收缓冲区大小（16 KiB），足以容纳常见的 JSON 分片。
const BUFFER_SIZE: usize = 16 * 1024;
/// 响应体硬上限（512 KiB）：超过即视为异常响应直接放弃，避免恶意/故障服务耗尽内存。
const MAX_RESPONSE_BYTES: usize = 512 * 1024;

/// 统一的 User-Agent。部分歌词站点会按 UA 返回不同内容甚至拒绝默认的 WinHTTP UA。
pub const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/125.0.0.0 Safari/537.36";

/// WinHTTP 句柄的 RAII 包装：`Drop` 时自动 `WinHttpCloseHandle`。
///
/// 用裸指针而非具体句柄类型，是为了让 session / connect / request 三种句柄共用同一包装。
/// 约定：内部指针必须非空且由 WinHTTP 分配，`new` 会拒绝空指针。
struct InternetHandle(*mut c_void);

impl InternetHandle {
    /// 包装一个 WinHTTP 句柄；空指针返回 `None`（对应 API 调用失败的情况）。
    fn new(handle: *mut c_void) -> Option<Self> {
        if handle.is_null() {
            None
        } else {
            Some(Self(handle))
        }
    }
}

impl Drop for InternetHandle {
    /// 关闭句柄。关闭动作会同步触发 `HANDLE_CLOSING` 回调，从而回收 `CallbackState`。
    fn drop(&mut self) {
        unsafe {
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// 回调线程向前台线程投递的事件。
enum Notification {
    /// `SendRequest` 完成（请求已发出，可以开始收响应）。
    Sent,
    /// 响应头可用（此时才能查询状态码）。
    Headers,
    /// 读到一段响应体；`Vec::new()` 表示长度为 0，即流结束。
    Read(Vec<u8>),
    /// 请求出错（连接失败、超时等）。
    Failed,
}

/// 回调上下文：跨越 C 回调边界传递的事件发送端与读缓冲区。
///
/// 生命周期由「泄漏 -> `HANDLE_CLOSING` 回调回收」的协议管理，见模块头说明。
struct CallbackState {
    /// 事件发送端；回调线程通过它把通知送回调用线程。
    notify: Sender<Notification>,
    /// WinHTTP 直接写入的读缓冲区（堆分配并泄漏，随 `CallbackState` 一起释放）。
    buffer: *mut [u8; BUFFER_SIZE],
}

impl Drop for CallbackState {
    /// 回收 `buffer` 的堆内存；`Box::from_raw` 必须与创建时的 `Box::into_raw` 严格配对。
    fn drop(&mut self) {
        unsafe {
            drop(Box::from_raw(self.buffer));
        }
    }
}

/// WinHTTP 状态回调：在 WinHTTP 的线程池线程上被调用，**必须**尽快返回。
///
/// - `context`：`CallbackState` 的裸指针（由 `WINHTTP_OPTION_CONTEXT_VALUE` 设置），0 表示无效。
/// - `status`：WinHTTP 回调状态码。
/// - `info` / `length`：仅 `READ_COMPLETE` 时有效，指向刚刚读入的数据。
///
/// 注意：这里不做任何业务处理，只做「状态码 -> 事件」的翻译并发送；
/// 真正的解析与取消判断都在调用线程完成，避免跨线程共享可变状态。
unsafe extern "system" fn callback(
    _: *mut c_void,
    context: usize,
    status: u32,
    info: *mut c_void,
    length: u32,
) {
    if context == 0 {
        return;
    }
    let state = context as *mut CallbackState;
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        // 句柄关闭是最后一次回调：在这里回收 CallbackState，此后 context 失效。
        drop(Box::from_raw(state));
        return;
    }
    let notification = match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Notification::Sent,
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Notification::Headers,
        // length == 0 是「响应结束」的信号，用空 Vec 表示，而不是真的读到了空数据。
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if length == 0 => Notification::Read(Vec::new()),
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if length as usize <= BUFFER_SIZE => {
            // 长度不可能超过我们提供的缓冲区，做一次防御性判断后再切片拷贝。
            Notification::Read(
                std::slice::from_raw_parts(info.cast::<u8>(), length as usize).to_vec(),
            )
        }
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => Notification::Failed,
        // 其它状态（重定向、认证等）与我们无关，直接忽略。
        _ => return,
    };
    let _ = (*state).notify.send(notification);
}

/// 判断异步 WinHTTP 调用的返回值是否表示「已排队、稍后完成」。
///
/// - `Ok(())`：同步成功（同样视为可继续）。
/// - `Err` 且为 `ERROR_IO_PENDING`：异步挂起，正常流程。
/// - 其它错误：调用方会让本次请求失败。
fn pending(result: windows::core::Result<()>) -> bool {
    match result {
        Ok(()) => true,
        Err(err) => err.code() == windows::core::HRESULT::from_win32(ERROR_IO_PENDING.0),
    }
}

/// 在截止时间前等待下一个通知事件。
///
/// - `cancel`：取消标志，由上层（如窗口拖动/退出）异步置位。
/// - `deadline`：绝对截止时间，到点即放弃，保证请求不会无限挂起。
///
/// 返回 `None` 表示取消、超时、连接断开或请求出错；`Some(Notification::Failed)`
/// 会被内部直接转换为 `None`，因此调用方只需关注 `Sent` / `Headers` / `Read`。
///
/// 实现要点：用 35ms 的小步长轮询而不是一次等满，是为了让取消/超时能快速响应。
fn wait_event(
    rx: &Receiver<Notification>,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<Notification> {
    loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return None;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        let step = remain.min(Duration::from_millis(35));
        match rx.recv_timeout(step) {
            Ok(Notification::Failed) => return None,
            Ok(event) => return Some(event),
            // 超时只是本轮没事件，继续下一轮直到截止；断开说明回调线程已退出，直接失败。
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// 发起 HTTPS GET 请求。
///
/// - `host`：主机名（不带协议与端口，端口固定 443）。
/// - `path`：请求路径（含查询串）。
/// - `headers`：额外的原始头部文本，例如 `"Accept: ...\r\nReferer: ...\r\n"`。
/// - `cancel` / `deadline`：取消标志与绝对截止时间。
///
/// 返回 `(HTTP 状态码, 响应体)`；网络失败、被取消或超时返回 `None`。
/// 注意：非 200 状态也会返回，但响应体为空，是否当作错误由调用方自行判断。
pub fn http_get(
    host: &str,
    path: &str,
    headers: &str,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<(u32, Vec<u8>)> {
    http_request("GET", host, path, headers, None, cancel, deadline)
}

/// 发起 HTTPS POST 请求。
///
/// - `body`：请求体原始字节（长度作为 `dwTotalLength` 一次性发送）。
/// - 其余参数与返回值语义同 [`http_get`]。
pub fn http_post(
    host: &str,
    path: &str,
    headers: &str,
    body: &[u8],
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<(u32, Vec<u8>)> {
    http_request("POST", host, path, headers, Some(body), cancel, deadline)
}

/// GET/POST 共用的核心实现：建立会话 -> 发请求 -> 收头 -> 收体。
///
/// 返回 `(状态码, 响应体)`。整条链路上任何一步失败都会提前 `return None`，
/// 但所有 WinHTTP 句柄都由 `InternetHandle` 持有，提前返回时会按 request -> server -> session
/// 的声明顺序逆序释放（Rust 局部变量析构顺序），不会泄漏底层句柄。
fn http_request(
    method: &str,
    host: &str,
    path: &str,
    headers: &str,
    body: Option<&[u8]>,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<(u32, Vec<u8>)> {
    // 进入时先做一次快速失败，避免已经取消/超时还去开网络会话。
    if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return None;
    }
    // 把剩余时间换算成 WinHTTP 超时（毫秒）；下限 250ms 防止立即超时，上限 2900ms 留出上层余量。
    let remain_ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis()
        .clamp(250, 2900) as i32;

    unsafe {
        // 使用系统代理配置（AUTOMATIC_PROXY）以便在企业/代理环境下也能访问。
        let session = InternetHandle::new(WinHttpOpen(
            &HSTRING::from(USER_AGENT),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            PCWSTR::null(),
            PCWSTR::null(),
            WINHTTP_FLAG_ASYNC,
        ))?;
        // 四个超时（解析/连接/发送/接收）统一设为剩余时间，任一阶段卡住都会被 WinHTTP 掐断。
        let _ = WinHttpSetTimeouts(session.0, remain_ms, remain_ms, remain_ms, remain_ms);
        let server = InternetHandle::new(WinHttpConnect(
            session.0,
            &HSTRING::from(host),
            443,
            0,
        ))?;
        // 只用 GET/POST 两种方法，其余一律按 GET 处理。
        let verb = if method == "POST" { w!("POST") } else { w!("GET") };
        let request = InternetHandle::new(WinHttpOpenRequest(
            server.0,
            verb,
            &HSTRING::from(path),
            PCWSTR::null(),
            PCWSTR::null(),
            null(),
            // 固定走 TLS；443 端口 + SECURE 标志。
            WINHTTP_FLAG_SECURE,
        ))?;

        let (tx, rx) = mpsc::channel();
        let mut state = Box::new(CallbackState {
            notify: tx,
            buffer: Box::into_raw(Box::new([0u8; BUFFER_SIZE])),
        });
        let buffer = state.buffer.cast::<c_void>();
        // context 用「指向 Box 内容的裸指针」的数值形式传递；Box 本身随后被泄漏，指针保持有效。
        let context = std::ptr::from_mut(&mut *state) as usize;
        if WinHttpSetOption(
            Some(request.0),
            WINHTTP_OPTION_CONTEXT_VALUE,
            Some(&context.to_ne_bytes()),
        )
        .is_err()
        {
            return None;
        }
        let previous = WinHttpSetStatusCallback(
            request.0,
            Some(callback),
            WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE
                | WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE
                | WINHTTP_CALLBACK_STATUS_READ_COMPLETE
                | WINHTTP_CALLBACK_STATUS_REQUEST_ERROR
                | WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING,
            0,
        );
        // 返回 INVALID_HANDLE_VALUE 表示安装回调失败（此时 request 仍会被正常关闭）。
        if previous.is_some_and(|f| f as usize == usize::MAX) {
            return None;
        }
        // Ownership of CallbackState transfers to HANDLE_CLOSING callback.
        // 中文：从这里开始，CallbackState 的所有权归 WinHTTP 回调所有；
        // 无论后续哪一步提前返回，request 句柄析构时都会触发 HANDLE_CLOSING 并完成回收。
        let _ = Box::into_raw(state);

        let header_wide: Vec<u16> = headers.encode_utf16().collect();
        // 空头部传 None，而不是长度 0 的切片，避免个别服务端把空头当成畸形请求。
        let header_slice = (!header_wide.is_empty()).then_some(header_wide.as_slice());
        let (body_ptr, body_len) = match body {
            Some(b) if !b.is_empty() => (Some(b.as_ptr().cast::<c_void>()), b.len() as u32),
            _ => (None, 0),
        };
        // 第 5 个参数是总长度，这里与本次发送长度相同（不做分块上传）。
        if !pending(WinHttpSendRequest(
            request.0,
            header_slice,
            body_ptr,
            body_len,
            body_len,
            context,
        )) {
            return None;
        }
        if !matches!(wait_event(&rx, cancel, deadline)?, Notification::Sent) {
            return None;
        }
        if !pending(WinHttpReceiveResponse(request.0, null_mut())) {
            return None;
        }
        if !matches!(wait_event(&rx, cancel, deadline)?, Notification::Headers) {
            return None;
        }
        let mut status = 0u32;
        // 用 QUERY_FLAG_NUMBER 直接把状态码读成 u32，无需解析字符串。
        if WinHttpQueryHeaders(
            request.0,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            PCWSTR::null(),
            Some(std::ptr::from_mut(&mut status).cast()),
            &mut 4,
            null_mut(),
        )
        .is_err()
        {
            return None;
        }
        let mut bytes = Vec::new();
        // 只有 200 才读响应体；其它状态（302/404 等）保留状态码但返回空体。
        if status == 200 {
            loop {
                if !pending(WinHttpReadData(
                    request.0,
                    buffer,
                    BUFFER_SIZE as u32,
                    null_mut(),
                )) {
                    return None;
                }
                // 每次读请求完成后回调会投递一段数据；非 Read 事件说明流程异常。
                let Notification::Read(chunk) = wait_event(&rx, cancel, deadline)? else {
                    return None;
                };
                // 空块代表服务端关闭了响应流，正常结束。
                if chunk.is_empty() {
                    break;
                }
                // 先检查上限再追加，避免瞬间把内存撑爆。
                if bytes.len() + chunk.len() > MAX_RESPONSE_BYTES {
                    return None;
                }
                bytes.extend_from_slice(&chunk);
            }
        }
        Some((status, bytes))
    }
}

/// RFC 3986 percent-encoding for URL query parameters (zero external crates).
/// 中文：对查询参数做 percent 编码。仅保留非保留字符（字母数字与 `- _ . ~`），
/// 其余字节（包括 UTF-8 多字节序列的每个字节）都编码成 `%XX` 大写十六进制。
pub fn url_encode(input: &str) -> String {
    // 预分配 2 倍长度：最坏情况每个字节变成 3 个字符，2 倍是常见中文场景的合理折中。
    let mut out = String::with_capacity(input.len() * 2);
    for &b in input.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            const HEX: &[u8; 16] = b"0123456789ABCDEF";
            out.push('%');
            // 高 4 位与低 4 位分别查表，拼成大写十六进制。
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::url_encode;

    /// 校验中文（UTF-8 多字节）、空格与保留字符的编码结果，以及非保留字符原样保留。
    #[test]
    fn url_encodes_utf8_and_reserved_chars() {
        assert_eq!(url_encode("晴天"), "%E6%99%B4%E5%A4%A9");
        assert_eq!(url_encode("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(url_encode("Hello_World-1.0~"), "Hello_World-1.0~");
    }
}
