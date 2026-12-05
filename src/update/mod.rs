//! # 自动更新（检查 → 下载 → 校验 → 安装 → 回滚）
//!
//! 整体流程：
//! 1. 请求 GitHub Releases API，拿到最新正式版（跳过 draft / prerelease）；
//! 2. 比较版本号，决定是否需要更新；
//! 3. 下载 exe，边下边报进度（通过原子计数）；
//! 4. **两道校验**：文件大小 + SHA-256，再检查 PE 头确认是 x64 可执行文件；
//! 5. 交给 `install` 子模块暂存、替换、启动 helper 并支持失败回滚。
//!
//! 本文件只放「与 UI 无关」的纯逻辑，方便单元测试（见 `tests.rs`）。
//! 对话框与交互在 `dialog`，文件替换在 `install`，HTTP 在 `http`。
//!
//! 安全考量：更新包来自网络，任何一步校验失败都必须中止，绝不能执行来路不明的 exe。

mod dialog;
mod http;
mod install;
#[cfg(test)]
mod tests;

use std::fmt;
use std::fs;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use serde::Deserialize;
use windows::Win32::Security::Cryptography::{BCryptHash, BCRYPT_SHA256_ALG_HANDLE};

use crate::logger;

pub use dialog::{check, close, translate_dialog_message};

/// 当前程序版本，编译期从 Cargo.toml 注入。
const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Release 里预期的资产文件名。
const ASSET_NAME: &str = "Wacisland-Windows-amd64.exe";
/// GitHub 仓库坐标。
const REPO: &str = "GEORGEWWWU/Wacisland";
/// 允许的最大更新包体积（32 MiB），防止被恶意大文件撑爆内存。
const MAX_ASSET_BYTES: usize = 32 * 1024 * 1024;

/// 本模块统一的错误别名，省去到处写 `Result<T, Error>`。
type Result<T> = std::result::Result<T, Error>;

/// 更新流程可能出现的所有错误。
///
/// 用枚举而不是 `String`：调用方可以 `match` 具体分支做不同处理，
/// 并且 `&'static str` 变体不分配堆内存。
#[derive(Debug)]
enum Error {
    /// 用户取消（下载中点了取消）
    Cancelled,
    /// 可直接展示给用户的静态文案
    Message(&'static str),
    /// HTTP 状态码非预期
    Http(u32),
    /// 文件系统错误
    Io(io::Error),
    /// Windows API 错误
    Windows(windows::core::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("更新已取消。"),
            Self::Message(text) => f.write_str(text),
            // 模式匹配里直接匹配具体状态码，403/429 是 GitHub 限流
            Self::Http(403 | 429) => f.write_str("GitHub 暂时限制了请求，请稍后重试。"),
            Self::Http(status) => write!(f, "GitHub 请求失败（HTTP {status}）。"),
            Self::Io(err) => write!(f, "无法写入更新文件，请检查程序目录权限。\n{err}"),
            Self::Windows(err) => write!(f, "Windows 无法完成更新（{}）。", err.code()),
        }
    }
}

// 下面两个 From 实现让 `?` 能自动把底层错误转换成 `Error`，
// 这是 Rust 错误处理「零样板」的关键：不需要在每个调用点手写 map_err。

impl From<io::Error> for Error {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<windows::core::Error> for Error {
    fn from(value: windows::core::Error) -> Self {
        Self::Windows(value)
    }
}

/// 一个已通过校验、可以安装的版本信息。
#[derive(Debug, Clone)]
struct Release {
    /// git tag，例如 `v0.5.0`
    tag: String,
    /// 解析后的 [major, minor, patch]
    version: [u32; 3],
    /// 本地时区的发布时间文案
    published: String,
    /// 资产大小（字节）
    size: u32,
    /// 期望的 SHA-256
    sha256: [u8; 32],
}

/// GitHub API 的 JSON 结构（只声明用得到的字段，serde 会忽略其余）。
#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    published_at: Option<String>,
    draft: bool,
    prerelease: bool,
    assets: Vec<GitHubAsset>,
}

/// GitHub Release 里的单个资产。
#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    size: u32,
    state: String,
    /// 形如 `sha256:abc...`；老版本 API 可能没有
    digest: Option<String>,
}

/// 下载进度共享状态：由 UI 线程读取、下载线程写入。
/// 全部用原子变量，避免为了一个进度数字去加锁。
#[derive(Default)]
struct Transfer {
    cancel: AtomicBool,
    downloaded: AtomicU32,
}

/// 检查取消标志；已取消就返回 `Err(Cancelled)`，配合 `?` 提前退出。
fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

/// 把 `v1.2.3` 解析成 `[1,2,3]`。
///
/// 刻意写得严格：拒绝空段、非数字、前导零（`01`）和多余段，
/// 因为版本号直接参与比较，宽松解析会让 `v1.2.3.4` 被当成 `1.2.3`。
fn parse_version(tag: &str) -> Option<[u32; 3]> {
    let value = tag.strip_prefix('v').unwrap_or(tag);
    let mut parts = value.split('.');
    let mut version = [0; 3];
    for part in &mut version {
        let raw = parts.next()?;
        if raw.is_empty()
            || !raw.bytes().all(|c| c.is_ascii_digit())
            || (raw.starts_with('0') && raw.len() > 1)
        {
            return None;
        }
        *part = raw.parse().ok()?;
    }
    // 必须正好三段，多出来的段视为非法
    parts.next().is_none().then_some(version)
}

/// 解析 `sha256:<64 位十六进制>`，转成 32 字节数组。
fn digest(raw: &str) -> Option<[u8; 32]> {
    let hex = raw.strip_prefix("sha256:")?;
    if hex.len() != 64 || !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        // 每两个十六进制字符转一个字节
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(bytes)
}

/// 把 GitHub 返回的 JSON 与当前版本比较，判断是否需要更新。
///
/// 返回 `Ok(None)` 表示「不需要更新」，`Ok(Some(release))` 表示有新版本。
fn compare_release(body: &[u8], current: [u32; 3]) -> Result<Option<Release>> {
    let raw: GitHubRelease = serde_json::from_slice(body)
        .map_err(|_| Error::Message("GitHub 返回了无效的发布信息。"))?;
    // 草稿和预发布一律忽略
    if raw.draft || raw.prerelease {
        return Ok(None);
    }
    let version = parse_version(&raw.tag_name).ok_or(Error::Message("发布版本号格式无效。"))?;
    // 内测版比线上新时也不提示「降级更新」
    if version <= current {
        return Ok(None);
    }
    let published = raw
        .published_at
        .as_deref()
        .and_then(published_local)
        .ok_or(Error::Message("发布时间格式无效。"))?;
    // 必须是「已上传」状态、文件名匹配、大小在合理区间内的资产
    let asset = raw
        .assets
        .iter()
        .find(|asset| asset.name == ASSET_NAME && asset.state == "uploaded")
        .filter(|asset| (1..=MAX_ASSET_BYTES as u32).contains(&asset.size))
        .ok_or(Error::Message("此版本的 Windows x64 安装文件尚不可用。"))?;
    let sha256 = asset
        .digest
        .as_deref()
        .and_then(digest)
        .ok_or(Error::Message("此版本缺少有效的 SHA-256 校验信息。"))?;
    Ok(Some(Release {
        tag: raw.tag_name,
        version,
        published,
        size: asset.size,
        sha256,
    }))
}

/// 把 ISO-8601 UTC 时间（`2024-01-02T03:04:05Z`）转成本地时区的展示文案。
///
/// 手动按字节位置切分而不是引入日期库：格式固定为 20 个字符，
/// 位置不对就直接返回 `None`，安全性由长度和分隔符检查保证。
fn published_local(iso: &str) -> Option<String> {
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    let bytes = iso.as_bytes();
    if bytes.len() != 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
        || bytes[19] != b'Z'
    {
        return None;
    }
    // 闭包复用：按起止下标取子串并 parse
    let number = |start, end| std::str::from_utf8(&bytes[start..end]).ok()?.parse().ok();
    let utc = SYSTEMTIME {
        wYear: number(0, 4)?,
        wMonth: number(5, 7)?,
        wDay: number(8, 10)?,
        wHour: number(11, 13)?,
        wMinute: number(14, 16)?,
        wSecond: number(17, 19)?,
        ..Default::default()
    };
    let mut local = SYSTEMTIME::default();
    unsafe {
        SystemTimeToTzSpecificLocalTime(None, &utc, &mut local).ok()?;
    }
    Some(format!(
        "发布于 {:04}-{:02}-{:02} {:02}:{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute
    ))
}

/// 请求 GitHub API 获取最新 Release 并比较版本。
fn latest(cancel: &AtomicBool) -> Result<Option<Release>> {
    // WinHTTP 需要 UTF-16 的请求头
    let headers: Vec<u16> = "Accept: application/vnd.github+json\r\n"
        .encode_utf16()
        .collect();
    let (status, body) = http::Request {
        host: "api.github.com",
        path: &format!("/repos/{REPO}/releases/latest"),
        headers: &headers,
        limit: 1024 * 1024,
        timeout: Duration::from_secs(30),
        #[cfg(test)]
        test_port: None,
    }
    .get(cancel, |_| {})?;
    match status {
        200 => compare_release(
            &body,
            parse_version(VERSION).expect("valid application version"),
        ),
        // 404 表示仓库还没有发布任何 Release，不是错误
        404 => Ok(None),
        status => Err(Error::Http(status)),
    }
}

/// 下载更新包并交给 `install` 暂存。
fn download(release: &Release, transfer: &Transfer) -> Result<install::Prepared> {
    let (status, data) = http::Request {
        host: "github.com",
        path: &format!("/{REPO}/releases/download/{}/{ASSET_NAME}", release.tag),
        headers: &[],
        limit: release.size as usize,
        timeout: Duration::from_secs(600),
        #[cfg(test)]
        test_port: None,
    }
    // 进度回调：每次读到新数据就更新原子计数，UI 线程轮询显示
    .get(&transfer.cancel, |done| {
        transfer.downloaded.store(done, Ordering::Relaxed)
    })?;
    if status != 200 {
        return Err(Error::Http(status));
    }
    check_cancel(&transfer.cancel)?;
    verify_asset(release, &data)?;
    let [major, minor, patch] = release.version;
    install::prepare(&data, &format!("{major}.{minor}.{patch}"), &transfer.cancel)
}

/// 校验下载到的字节流：大小 → SHA-256 → PE 头。
///
/// PE 检查是最后一道防线：即使哈希对得上，也要确认它真的是 x64 Windows 程序，
/// 防止把错误架构或非可执行文件写进磁盘。
fn verify_asset(release: &Release, data: &[u8]) -> Result<()> {
    if data.len() != release.size as usize {
        return Err(Error::Message("下载不完整，请重试。"));
    }
    let mut hash = [0u8; 32];
    unsafe {
        // 用 Windows CNG 的 BCrypt 做 SHA-256，免去引入哈希库
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, data, &mut hash).ok()?;
    }
    if hash != release.sha256 {
        return Err(Error::Message("更新文件的 SHA-256 校验失败，请重试。"));
    }
    // 读取 PE 头：0x3C 处是 e_lfanew（PE 头偏移），只取前 26 字节够判断机器类型
    let pe = data
        .get(0x3c..0x40)
        .and_then(|offset| u32::from_le_bytes(offset.try_into().ok()?).try_into().ok())
        .and_then(|offset: usize| data.get(offset..offset.checked_add(26)?));
    let x64_executable = pe.is_some_and(|header| {
        // 文件头 Characteristics 在偏移 22，检查「可执行」位
        let flags = u16::from_le_bytes([header[22], header[23]]);
        // "PE\0\0" + 0x8664(AMD64) ；0x2002 & 0x0002 = 可执行
        header.starts_with(b"PE\0\0\x64\x86")
            && flags & 0x2002 == 0x0002
            // OptionalHeader Magic = PE32+
            && header[24..26] == [0x0b, 0x02]
    });
    if !data.starts_with(b"MZ") || !x64_executable {
        return Err(Error::Message(
            "更新文件不是有效的 Windows x64 可执行程序。",
        ));
    }
    Ok(())
}

/// 读取「忽略此版本」标记文件。
fn ignored_version() -> Option<[u32; 3]> {
    let path = std::env::current_exe()
        .ok()?
        .with_file_name("wacisland.update-ignore");
    parse_version(fs::read_to_string(path).ok()?.trim())
}

/// 写入「忽略此版本」标记。
///
/// 用「先写临时文件再 rename」的原子替换，避免写到一半崩溃留下半个文件。
fn ignore(release: &Release) -> Result<()> {
    let path = std::env::current_exe()?.with_file_name("wacisland.update-ignore");
    let staged = path.with_extension(format!("update-ignore-{}.tmp", std::process::id()));
    fs::write(&staged, &release.tag)?;
    if let Err(error) = fs::rename(&staged, &path) {
        let _ = fs::remove_file(&staged);
        return Err(error.into());
    }
    Ok(())
}

/// 启动阶段的更新相关状态。
///
/// 程序被 helper 进程重启后，会带上 `--update-ready` / `--update-rollback` 参数，
/// 这里解析出来，等 UI 起来后再确认或回滚。
pub struct Startup {
    /// 新版本启动成功，待确认的令牌
    ready: Option<String>,
    /// 需要回滚的版本令牌
    rollback: Option<String>,
    /// 回滚原因（展示给用户）
    failure: Option<String>,
}

impl Startup {
    /// Handle installer-only invocations before opening the configuration or taking the app mutex.
    ///
    /// 注意这段必须在「读取配置」和「获取单实例互斥量」之前执行：
    /// `--apply-update` 是 helper 进程的职责，它不应该创建窗口或抢主实例锁。
    pub fn from_args() -> Option<Self> {
        let args: Vec<_> = std::env::args_os().skip(1).collect();
        let arg = |index: usize| args.get(index).and_then(|arg| arg.to_str());
        // helper 模式：替换文件后立即退出
        if arg(0) == Some("--apply-update") {
            let result = arg(1)
                .and_then(|pid| pid.parse().ok())
                .zip(arg(2))
                .map(|(pid, version)| install::apply(pid, version));
            if !matches!(result, Some(Ok(()))) {
                std::process::exit(1);
            }
            return None;
        }
        let token = arg(1).map(str::to_owned);
        let (ready, rollback) = match arg(0) {
            // 版本号必须与当前版本一致，否则视为无效启动参数
            Some("--update-ready") if arg(2) == Some(VERSION) => (token, None),
            Some("--update-ready") => return None,
            Some("--update-rollback") => (None, token),
            // 有更新正在进行时，普通启动也要记录状态
            _ if install::busy() => return None,
            _ => (None, None),
        };
        let failure = rollback.as_ref().and_then(|_| arg(2)).map(str::to_owned);
        Some(Self {
            ready,
            rollback,
            failure,
        })
    }

    /// 主窗口已启动：确认新版本、安排清理、必要时提示回滚原因。
    pub fn started(&self, theme: crate::config::ThemeMode) {
        if let Some(token) = &self.ready {
            install::acknowledge_start(token);
        }
        if let Some(token) = self.ready.as_deref().or(self.rollback.as_deref()) {
            install::cleanup_later(token);
        }
        if let Some(failure) = self.failure.clone() {
            logger::warn("UPDATE", &failure);
            // 提示框放到独立线程：不能阻塞主消息循环
            let _ = std::thread::Builder::new()
                .name("update-rollback-notice".into())
                .spawn(move || dialog::show_failure(&failure, theme));
        }
    }

    /// 是否处于「回滚后启动」状态。
    pub fn recovered(&self) -> bool {
        self.rollback.is_some()
    }

    /// 是否处于「新版本待验证」状态。
    pub fn validating(&self) -> bool {
        self.ready.is_some()
    }
}
