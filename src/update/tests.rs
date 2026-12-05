//! # 自动更新模块的单元测试
//!
//! 本文件只测 `update` 模块里「与 UI 无关」的纯逻辑：版本比较、资产筛选、
//! PE 头 / 大小 / SHA-256 校验、WinHTTP 请求的取消语义、配置默认值与持久化。
//!
//! 架构位置：作为 `update::mod` 的子模块，用 `use super::*;` 直接访问被测的
//! 私有函数与常量，从而不必为了测试而放宽可见性。
//!
//! 关键设计：
//! - 尽量不依赖外网：需要 HTTP 的用例在本地起一个 `TcpListener` 假服务器，
//!   只回一个残缺响应体，用来验证「取消要立刻生效」；
//! - 真正访问 GitHub 的用例加了 `#[ignore]`，默认不跑，避免 CI 上被网络拖垮；
//! - 测试数据构造用 `serde_json::json!` 拼装，随后当成真实 API 返回处理，
//!   这样被测代码走的是和线上完全一致的解析路径。
//!
//! 坑：
//! - 假服务器的线程会阻塞等待客户端读完/断开，必须显式 `stop.send(())` 收尾，
//!   否则 `server.join()` 会一直挂着；
//! - 断言里用 `Duration::from_secs(2)` 这类宽松上限，只是证明「没有等满 10 秒」，
//!   不是精确计时，慢机器上也不该抖动。

use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::json;

use super::*;

/// 构造一份「GitHub Releases API」风格的 JSON，供 `compare_release` 消费。
///
/// 参数：
/// - `tag`：版本标签，正常形如 `v0.3.0`；
/// - `draft` / `prerelease`：是否为草稿 / 预发布，两者都应被实现忽略；
/// - 资产固定只有一个，名字取 `ASSET_NAME`，大小 1024，摘要用重复的 `"ab"` 伪造。
///
/// 返回：可直接 `serde_json::to_vec` 序列化后喂给被测函数的 `Value`。
///
/// 注意：`browser_download_url` 指向一个必然无效的域名，测试不会真的去下载。
fn metadata(tag: &str, draft: bool, prerelease: bool) -> serde_json::Value {
    json!({
        "tag_name": tag,
        "published_at": "2026-12-02T10:40:01Z",
        "draft": draft,
        "prerelease": prerelease,
        "body": "Ignored release notes",
        "assets": [{
            "name": ASSET_NAME,
            "state": "uploaded",
            "size": 1024,
            "digest": format!("sha256:{}", "ab".repeat(32)),
            "browser_download_url": "https://unused.invalid/other.exe"
        }]
    })
}

/// 验证「只接受更新、且是正式版、且带可校验 x64 资产」这一整套筛选规则。
///
/// 覆盖的正例：`v0.10.0` 应被识别为新版本，且版本号按数字而非字典序比较
/// （`0.10.0` > `0.2.0`）；sha256 应正确从 `digest` 解出。
///
/// 覆盖的反例：同名版本、旧版本、草稿、预发布一律返回 `None`；
/// 资产名不是 x64 安装包、缺少 digest、tag 里带路径分隔符等畸形输入返回 `Err`。
///
/// 注意：`published_local` 只接受合法 RFC3339 时间，`2026-13-02` 这种
/// 月份越界的字符串应返回 `None` 而不是 panic。
#[test]
fn considers_only_newer_stable_releases_with_a_verified_x64_asset() {
    let current = [0, 2, 0];
    // 闭包复用「序列化 → 比较」两步，避免每条用例重复写样板代码
    let read =
        |data: serde_json::Value| compare_release(&serde_json::to_vec(&data).unwrap(), current);
    for (tag, draft, prerelease) in [
        ("v0.1.0", false, false),
        ("v0.2.0", false, false),
        ("v0.3.0", true, false),
        ("v0.3.0-beta.1", false, true),
    ] {
        assert!(read(metadata(tag, draft, prerelease)).unwrap().is_none());
    }
    let release = read(metadata("v0.10.0", false, false)).unwrap().unwrap();
    assert_eq!(release.version, [0, 10, 0]);
    assert_eq!(release.sha256, [0xab; 32]);
    // 两种合法时间都应能格式化成本地时间文案，前缀固定为「发布于 」
    for date in ["2026-12-02T10:40:01Z", "2026-12-31T23:59:59Z"] {
        assert!(published_local(date).unwrap().starts_with("发布于 "));
    }
    assert!(published_local("2026-13-02T10:40:01Z").is_none());
    // tag 中带 '/' 属于畸形输入，应直接报错而不是拼出奇怪的下载地址
    assert!(read(metadata("v0.3.0/asset", false, false)).is_err());
    let mut draft_asset = metadata("v0.3.0", false, false);
    draft_asset["assets"][0]["name"] = json!("Wacisland-Windows-arm64.exe");
    assert!(read(draft_asset).is_err());
    let mut unhashed = metadata("v0.3.0", false, false);
    unhashed["assets"][0]["digest"] = json!(null);
    assert!(read(unhashed).is_err());
}

/// 验证下载完成后的三道校验：PE 头（架构）、字节大小、SHA-256。
///
/// 用手工拼出来的最小 PE 头做输入：`MZ` 魔数 + `0x3c` 处的 PE 偏移 +
/// `PE\0\0` 签名 + 机器类型 `0x8664`（x64），随后把真实哈希写回 `release`，
/// 保证第一次 `verify_asset` 必然通过，再逐项破坏来验证各自的报错。
///
/// 注意：`BCryptHash` 是 `unsafe` 的 Win32 调用，这里只为构造「正确哈希」；
/// 断言失败信息里应分别出现 `SHA-256` 与 `x64` 字样，便于用户看懂拒绝原因。
#[test]
fn verifies_executable_architecture_size_and_hash() {
    let mut data = vec![0; 1024];
    data[..2].copy_from_slice(b"MZ");
    data[0x3c] = 0x70;
    data[0x70..0x76].copy_from_slice(b"PE\0\0\x64\x86");
    data[0x86] = 0x02;
    data[0x88..0x8a].copy_from_slice(&[0x0b, 0x02]);
    let mut release = compare_release(
        &serde_json::to_vec(&metadata("v0.3.0", false, false)).unwrap(),
        [0, 2, 0],
    )
    .unwrap()
    .unwrap();
    unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, &data, &mut release.sha256)
            .ok()
            .unwrap();
    }
    assert!(verify_asset(&release, &data).is_ok());
    // 少一个字节：大小对不上，应在读 PE 头之前就被拒绝
    assert!(verify_asset(&release, &data[..data.len() - 1]).is_err());
    // 篡改机器类型字段为 0x014c（x86），哈希仍匹配，但架构校验必须失败
    data[0x74] = 0x4c;
    data[0x75] = 0x01;
    assert!(verify_asset(&release, &data)
        .unwrap_err()
        .to_string()
        .contains("SHA-256"));
    unsafe {
        BCryptHash(BCRYPT_SHA256_ALG_HANDLE, None, &data, &mut release.sha256)
            .ok()
            .unwrap();
    }
    assert!(verify_asset(&release, &data)
        .unwrap_err()
        .to_string()
        .contains("x64"));
}

/// 验证「取消信号」能立刻中断正在进行的 WinHTTP 读取，而不必等服务器发完。
///
/// 流程：本地起假服务器 → 只写出响应头 + 3 个字节就挂住 → 客户端以 32768 字节
/// 上限去读，必然阻塞 → 主线程置位 `cancelled` → 请求线程应在一个很短的
/// 时间内返回 `Error::Cancelled`，而不是苦等 `timeout`（10 秒）。
///
/// 参数说明：`http::Request.test_port` 是专为测试预留的口子，让请求打到
/// 随机端口而不是真实域名。
///
/// 注意：
/// - 两个 `mpsc` 通道分别用于「服务器已写入」和「可以收工了」的握手；
/// - 最后的 `stop.send(())` 必须执行，否则服务器线程会卡在 `recv_timeout`；
/// - 断言阈值 2 秒只是宽松上界，用于证明取消走的是「立即返回」路径。
#[test]
fn aborts_an_inflight_winhttp_read_without_waiting_for_the_server() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (chunk_sent, sent) = std::sync::mpsc::channel();
    let (stop, stopped) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut input = BufReader::new(&stream);
        let mut header = String::new();
        // 读到空行为止，即把请求头消费干净（不解析内容，测试不关心）
        while input.read_line(&mut header).unwrap() != 0 && header != "\r\n" {
            header.clear();
        }
        // 声明 32768 字节却只给 3 个，客户端读满前一定会阻塞
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 32768\r\nConnection: close\r\n\r\nabc")
            .unwrap();
        chunk_sent.send(()).unwrap();
        // 等主线程放行；即便超时也只是让线程自然结束
        let _ = stopped.recv_timeout(Duration::from_secs(10));
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    let request_cancel = cancelled.clone();
    let request = std::thread::spawn(move || {
        http::Request {
            host: "127.0.0.1",
            path: "/",
            headers: &[],
            limit: 32768,
            timeout: Duration::from_secs(10),
            test_port: Some(port),
        }
        .get(&request_cancel, |_| {})
    });
    sent.recv_timeout(Duration::from_secs(5)).unwrap();
    let started = Instant::now();
    cancelled.store(true, Ordering::Relaxed);
    assert!(matches!(request.join().unwrap(), Err(Error::Cancelled)));
    // 关键断言：取消后没有等到 timeout（10s），而是迅速返回
    assert!(started.elapsed() < Duration::from_secs(2));
    stop.send(()).unwrap();
    server.join().unwrap();
}

/// 验证「启动时自动检查更新」的默认值，以及用户关闭后能正确持久化。
///
/// 输入是一段缺字段的旧配置 JSON：`auto_check_updates` 缺失时应默认为 `true`
/// （老用户也能收到更新），同时未知字段 `future_setting` 必须原样保留，
/// 不能被 `serde` 的默认行为丢掉——这关系到向前兼容。
///
/// 注意：`to_value` 后再反序列化一次，是在模拟「写盘 → 下次启动读回」的往返。
#[test]
fn startup_check_defaults_to_on_and_respects_saved_opt_out() {
    let mut cfg: crate::config::AppConfig =
        serde_json::from_str(r#"{"top_offset":18.0,"future_setting":{"data":[1,2,3]}}"#).unwrap();
    assert!(cfg.auto_check_updates);
    cfg.auto_check_updates = false;
    let stored = serde_json::to_value(cfg).unwrap();
    assert_eq!(stored["top_offset"], json!(18.0));
    assert_eq!(stored["auto_check_updates"], json!(false));
    assert!(
        !serde_json::from_value::<crate::config::AppConfig>(stored.clone())
            .unwrap()
            .auto_check_updates
    );
    // 未知字段必须被透传保留，否则用户的实验性配置会被静默清空
    assert_eq!(stored["future_setting"]["data"], json!([1, 2, 3]));
}

/// 端到端冒烟测试：真的去访问 GitHub，拉最新 release 并下载安装包校验。
///
/// 默认被 `#[ignore]` 跳过：它会发出真实网络请求、消耗真实流量，
/// 只在人工排查「线上接口变了吗」时用 `cargo test -- --ignored` 手动运行。
///
/// 注意：两条 URL 都必须拼上 `REPO` / `ASSET_NAME` 常量，若常量与线上
/// 仓库不一致，这个用例会最先暴露问题。
#[test]
#[ignore = "requires access to the public GitHub Release"]
fn verifies_the_public_github_asset_over_winhttp() {
    let cancel = AtomicBool::new(false);
    let _ = latest(&cancel).unwrap();
    // 第一步：拉 releases/latest，确认能解析出比 0.0.0 新的正式版
    let (status, metadata) = http::Request {
        host: "api.github.com",
        path: &format!("/repos/{REPO}/releases/latest"),
        headers: &[],
        limit: 1024 * 1024,
        timeout: Duration::from_secs(30),
        test_port: None,
    }
    .get(&cancel, |_| {})
    .unwrap();
    assert_eq!(status, 200);
    let release = compare_release(&metadata, [0, 0, 0]).unwrap().unwrap();
    // 第二步：按 release 里给出的 tag 下载资产，再做完整校验
    let (status, data) = http::Request {
        host: "github.com",
        path: &format!("/{REPO}/releases/download/{}/{ASSET_NAME}", release.tag),
        headers: &[],
        limit: release.size as usize,
        timeout: Duration::from_secs(60),
        test_port: None,
    }
    .get(&cancel, |_| {})
    .unwrap();
    assert_eq!(status, 200);
    verify_asset(&release, &data).unwrap();
}
