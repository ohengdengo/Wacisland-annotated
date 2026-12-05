//! WinHTTP 异步 HTTPS 下载客户端。
//!
//! 职责：为自动更新流程提供「按 URL 拉取字节流」的能力，支持超时、取消、进度回调
//! 以及体积上限保护。
//!
//! 在整体架构中的位置：位于 `update` 模块内部（`pub(super)` 可见性），
//! 只被更新检查/下载流程调用；它不关心「下载什么」，只保证「拿到多少、有没有超时」。
//!
//! 关键设计：
//! 1. 全程异步：WinHTTP 的调用都带 `WINHTTP_FLAG_ASYNC`，结果通过状态回调投递到
//!    mpsc channel，主线程用 `recv_timeout` 轮询，从而既能响应取消标志又能按时超时。
//! 2. 回调上下文即所有权：`CallbackState`（channel 发送端 + 读缓冲区）在 `WinHttpSendRequest`
//!    时以裸指针形式交给 WinHTTP，直到收到 `HANDLE_CLOSING` 回调才由回调自己 `Box::from_raw` 释放。
//!    这是本文件最容易出错的地方——提前释放会导致 use-after-free，忘记释放则内存泄漏。
//! 3. 生产环境强制 HTTPS：`#[cfg(not(test))]` 分支固定 443 + `WINHTTP_FLAG_SECURE`，
//!    仅测试构建允许指定端口并走明文，便于本地起 mock server 验证。
//! 4. 只接受 HTTP 200：非 200 时返回 `(status, 空 body)`，由调用方决定如何报错。

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::ERROR_IO_PENDING;
use windows::Win32::Networking::WinHttp::*;

use super::{Error, Result};

/// 单次 `WinHttpReadData` 的接收缓冲区大小（32 KiB）。
///
/// 回调里会校验 `length <= BUFFER_SIZE`，因为 WinHTTP 只会写入我们提供的这块缓冲区，
/// 超出说明状态回调的参数异常，此时直接丢弃该通知。
const BUFFER_SIZE: usize = 32 * 1024;

/// WinHTTP 句柄的 RAII 包装。
///
/// 内部保存裸 `HANDLE`（此处以 `*mut c_void` 表示），`Drop` 时自动 `WinHttpCloseHandle`。
/// 注意：session / connect / request 三级句柄都用这个类型，关闭顺序由 Rust 的
/// drop 顺序保证（子句柄先于父句柄析构，因为它们在作用域中更晚创建）。
struct InternetHandle(*mut c_void);

impl InternetHandle {
    /// 包装一个新创建的 WinHTTP 句柄，空句柄视为失败。
    ///
    /// 返回：成功时得到可自动关闭的 [`InternetHandle`]；`handle` 为 null 时
    /// 用 `GetLastError` 转换成本模块的 [`Error`]。
    fn new(handle: *mut c_void) -> Result<Self> {
        if handle.is_null() {
            return Err(windows::core::Error::from_win32().into());
        }
        Ok(Self(handle))
    }
}

impl Drop for InternetHandle {
    fn drop(&mut self) {
        unsafe {
            // 句柄已确保非空；关闭失败也没有可补救的动作，因此忽略返回值。
            let _ = WinHttpCloseHandle(self.0);
        }
    }
}

/// 从 WinHTTP 状态回调传递给等待方的事件。
///
/// 只保留本模块真正需要的五类状态，其余状态在回调里直接忽略，
/// 以避免 channel 中堆积无用消息。
enum Notification {
    /// 请求已发送完成（`WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE`）。
    Sent,
    /// 响应头已到达（`WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE`），此时才能查询状态码。
    Headers,
    /// 读到了一段数据；空 `Vec` 表示读到 EOF，用于结束循环。
    Read(Vec<u8>),
    /// 请求出错，携带 Win32 错误码。
    Failed(u32),
}

/// 状态回调的上下文对象，由 WinHTTP 持有裸指针直到 `HANDLE_CLOSING`。
///
/// 生命周期约定（务必遵守）：
/// - 在 `WinHttpSetStatusCallback` 之前用 `Box::into_raw` 转成裸指针并注册；
/// - 回调收到 `HANDLE_CLOSING` 时由回调自己 `Box::from_raw` 回收；
/// - 在此之前任何路径都不得主动释放，否则回调会访问已释放内存。
struct CallbackState {
    /// 向等待线程投递通知的发送端；发送失败（接收端已 drop）时静默忽略。
    notify: Sender<Notification>,
    /// 读缓冲区，指向一块 `Box<[u8; BUFFER_SIZE]>`；以裸指针交给 WinHTTP 异步写入。
    /// 因为 WinHTTP 只认裸指针，这里不能用 `Vec` 或引用，Drop 时需要 `Box::from_raw` 还原。
    buffer: *mut [u8; BUFFER_SIZE],
}

impl Drop for CallbackState {
    fn drop(&mut self) {
        unsafe {
            // 还原成 Box 后立即释放；缓冲区指针必然来自此前的 Box::into_raw。
            drop(Box::from_raw(self.buffer));
        }
    }
}

/// WinHTTP 异步状态回调（由 WinHTTP 在工作线程上调用）。
///
/// 参数：
/// - `context`：`WinHttpSetOption(WINHTTP_OPTION_CONTEXT_VALUE)` 时写入的自定义值，
///   在本模块中即 `*mut CallbackState` 的地址；为 0 表示无上下文，直接返回；
/// - `status`：本次回调的状态码；
/// - `info`：状态相关数据，`READ_COMPLETE` 时是数据指针，`REQUEST_ERROR` 时是
///   `WINHTTP_ASYNC_RESULT` 指针；
/// - `length`：`READ_COMPLETE` 时是本次读到的字节数。
///
/// 注意：此函数运行在 WinHTTP 内部线程，不能 panic，也不能做耗时操作；
/// 这里只做「转成通知 + send」，把处理交回等待线程。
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
    // WinHTTP delivers HANDLE_CLOSING after the last callback for this request.
    // 中文注释：这是唯一合法的释放点。WinHTTP 保证 HANDLE_CLOSING 是该请求最后一个回调，
    // 因此在这里回收 Box 不会与其他回调竞争。
    if status == WINHTTP_CALLBACK_STATUS_HANDLE_CLOSING {
        drop(Box::from_raw(state));
        return;
    }
    let notification = match status {
        WINHTTP_CALLBACK_STATUS_SENDREQUEST_COMPLETE => Notification::Sent,
        WINHTTP_CALLBACK_STATUS_HEADERS_AVAILABLE => Notification::Headers,
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if length == 0 => Notification::Read(Vec::new()),
        WINHTTP_CALLBACK_STATUS_READ_COMPLETE if length as usize <= BUFFER_SIZE => {
            // 防御性检查：正常情况下 length 不会超过我们提供的缓冲区大小，
            // 一旦超出说明状态异常，直接丢弃，避免 from_raw_parts 越界读。
            Notification::Read(
                std::slice::from_raw_parts(info.cast::<u8>(), length as usize).to_vec(),
            )
        }
        WINHTTP_CALLBACK_STATUS_REQUEST_ERROR => {
            Notification::Failed((*info.cast::<WINHTTP_ASYNC_RESULT>()).dwError)
        }
        _ => return,
    };
    let _ = (*state).notify.send(notification);
}

/// 把 WinHTTP 的「异步已受理」返回值统一处理成 `Ok(())`。
///
/// WinHTTP 异步 API 成功时会返回 `ERROR_IO_PENDING`，在 windows-rs 中表现为 `Err`，
/// 因此不能简单用 `?`。判定规则是：错误码等于 `ERROR_IO_PENDING` 即为正常受理。
/// 返回：受理或成功时为 `Ok(())`，其他错误原样上抛。
fn pending(result: windows::core::Result<()>) -> Result<()> {
    match result {
        Err(err) if err.code() != windows::core::HRESULT::from_win32(ERROR_IO_PENDING.0) => {
            Err(err.into())
        }
        _ => Ok(()),
    }
}

/// 在等下一个通知的同时响应取消与总超时。
///
/// 实现要点：`recv_timeout(50ms)` 让循环以 50ms 为粒度苏醒，从而能及时检查
/// `cancel` 标志与 deadline；不能用阻塞式 `recv()`，否则取消要等到下一个网络事件才会生效。
///
/// 参数：
/// - `rx`：回调投递通知的接收端；
/// - `cancel`：外部取消标志，置位后立即返回 `Error::Cancelled`；
/// - `deadline`：整次请求的绝对截止时刻，超过则报「连接超时」。
///
/// 返回：收到的 [`Notification`]；`Failed` 会被转换成错误返回，不会透出给调用方。
fn wait(
    rx: &Receiver<Notification>,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Result<Notification> {
    loop {
        super::check_cancel(cancel)?;
        if Instant::now() >= deadline {
            return Err(Error::Message("连接超时，请重试。"));
        }
        match rx.recv_timeout(Duration::from_millis(50)) {
            Ok(Notification::Failed(code)) => {
                return Err(windows::core::Error::from_hresult(
                    windows::core::HRESULT::from_win32(code),
                )
                .into());
            }
            Ok(event) => return Ok(event),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Err(Error::Message("下载连接已断开。")),
        }
    }
}

/// 一次 GET 请求的参数描述。
///
/// 由更新流程构造，字段全部借用外部字符串以减少拷贝；
/// `get` 执行完毕后即可丢弃。
pub(super) struct Request<'a> {
    /// 目标主机名（不含协议与端口），例如 `example.com`。
    pub host: &'a str,
    /// 请求路径（含 query string，以 `/` 开头）。
    pub path: &'a str,
    /// 额外请求头，UTF-16 编码；为空表示不附加任何头。
    pub headers: &'a [u16],
    /// 允许接收的最大字节数，超出立即报错，防止被恶意大文件拖垮进程。
    pub limit: usize,
    /// 整次请求（连接 + 收包）的总超时时间。
    pub timeout: Duration,
    /// 仅测试构建使用：覆盖端口，以便对本地 mock server 发请求。
    #[cfg(test)]
    pub test_port: Option<u16>,
}

impl Request<'_> {
    /// 发起一次同步语义（内部异步）的 GET 并读完整个响应体。
    ///
    /// 参数：
    /// - `cancel`：取消标志，任意阶段置位都会尽快中断；
    /// - `progress`：进度回调，参数为当前累计字节数（`u32`，仅用于 UI 展示）。
    ///
    /// 返回：`(HTTP 状态码, 响应体)`；仅当状态码为 200 时才会填充响应体，
    /// 其他状态码返回空 `Vec`，由调用方根据状态码决定提示文案。
    ///
    /// 注意：整个函数体在一个 `unsafe` 块内，因为涉及大量 Win32 调用；
    /// 安全性由上述所有权约定与参数校验保证。
    pub fn get(
        &self,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u32),
    ) -> Result<(u32, Vec<u8>)> {
        let deadline = Instant::now() + self.timeout;
        super::check_cancel(cancel)?;
        #[cfg(not(test))]
        let (port, flags) = (443, WINHTTP_FLAG_SECURE);
        // 测试构建允许显式指定端口并关闭 SECURE 标志，以便对本机 mock server 请求。
        #[cfg(test)]
        let (port, flags) = self.test_port.map_or((443, WINHTTP_FLAG_SECURE), |port| {
            (port, WINHTTP_OPEN_REQUEST_FLAGS(0))
        });
        // Keep production requests on HTTPS. WinHTTP's default redirect policy blocks downgrades.
        // 中文注释：不额外设置重定向策略，依赖 WinHTTP 默认「不允许 HTTPS 降级到 HTTP」，
        // 这样即使服务端返回 302 也不会把流量明文暴露。
        unsafe {
            // session：进程级会话，`WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY` 表示沿用系统代理设置。
            let session = InternetHandle::new(WinHttpOpen(
                &HSTRING::from(concat!("Wacisland/", env!("CARGO_PKG_VERSION"))),
                WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
                PCWSTR::null(),
                PCWSTR::null(),
                WINHTTP_FLAG_ASYNC,
            ))?;
            // 四个参数依次是：解析超时、连接超时、发送超时、接收超时（毫秒）。
            WinHttpSetTimeouts(session.0, 10_000, 15_000, 15_000, 15_000)?;
            let server = InternetHandle::new(WinHttpConnect(
                session.0,
                &HSTRING::from(self.host),
                port,
                0,
            ))?;
            let request = InternetHandle::new(WinHttpOpenRequest(
                server.0,
                w!("GET"),
                &HSTRING::from(self.path),
                PCWSTR::null(),
                PCWSTR::null(),
                null(),
                flags,
            ))?;
            let (tx, rx) = mpsc::channel();
            // buffer 用 Box 单独分配后再转裸指针：地址稳定，可安全交给 WinHTTP 异步写入。
            let mut state = Box::new(CallbackState {
                notify: tx,
                buffer: Box::into_raw(Box::new([0; BUFFER_SIZE])),
            });
            let buffer = state.buffer.cast::<c_void>();
            let context = std::ptr::from_mut(&mut *state) as usize;
            // 把 CallbackState 地址写入请求句柄的上下文槽，回调触发时原样回传。
            WinHttpSetOption(
                Some(request.0),
                WINHTTP_OPTION_CONTEXT_VALUE,
                Some(&context.to_ne_bytes()),
            )?;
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
            // WinHTTP 用 (callback fn ptr)-1 表示「注册失败」，这里据此转换错误。
            if previous.is_some_and(|f| f as usize == usize::MAX) {
                return Err(windows::core::Error::from_win32().into());
            }
            // The request handle owns the context and read buffer from here through HANDLE_CLOSING.
            // 中文注释：至此所有权移交给 WinHTTP。若后续任何一步提前 return，
            // request 句柄会被 drop，WinHTTP 关闭句柄时仍会派发 HANDLE_CLOSING，
            // 保证 CallbackState 最终被释放，不会泄漏。
            let _ = Box::into_raw(state);
            let headers = (!self.headers.is_empty()).then_some(self.headers);
            pending(WinHttpSendRequest(request.0, headers, None, 0, 0, context))?;
            // 等待发送完成；若先收到其他通知（例如直接报错），说明流程异常。
            if !matches!(wait(&rx, cancel, deadline)?, Notification::Sent) {
                return Err(Error::Message("发送更新请求失败。"));
            }
            pending(WinHttpReceiveResponse(request.0, null_mut()))?;
            if !matches!(wait(&rx, cancel, deadline)?, Notification::Headers) {
                return Err(Error::Message("读取更新响应失败。"));
            }
            let mut status = 0u32;
            // 注意：状态码必须以 NUMBER 形式查询，`&mut 4` 传入的是「缓冲区字节数」，
            // 值 4 对应 u32 宽度，写死成 4 是为了避免再引入一个 let 绑定。
            WinHttpQueryHeaders(
                request.0,
                WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
                PCWSTR::null(),
                Some(std::ptr::from_mut(&mut status).cast()),
                &mut 4,
                null_mut(),
            )?;
            let mut bytes = Vec::new();
            if status == 200 {
                loop {
                    // 每一轮都重新投递一次异步读取；buffer 在两次回调之间不会被并发写入，
                    // 因为 WinHTTP 保证同一请求的完成回调是串行的。
                    pending(WinHttpReadData(
                        request.0,
                        buffer,
                        BUFFER_SIZE as u32,
                        null_mut(),
                    ))?;
                    let Notification::Read(chunk) = wait(&rx, cancel, deadline)? else {
                        return Err(Error::Message("读取更新数据失败。"));
                    };
                    // 读到 0 字节代表响应体结束（WinHTTP 用 length==0 表示 EOF）。
                    if chunk.is_empty() {
                        break;
                    }
                    // 体积保护：累计超过 limit 立即中止，避免磁盘/内存被撑爆。
                    if bytes.len() + chunk.len() > self.limit {
                        return Err(Error::Message("更新文件大小异常。"));
                    }
                    bytes.extend_from_slice(&chunk);
                    progress(bytes.len() as u32);
                }
            }
            Ok((status, bytes))
        }
    }
}
