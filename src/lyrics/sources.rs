//! 在线歌词源适配层：把各音乐平台的搜索/歌词接口统一成 `Option<SourceMatch>`。
//!
//! 架构位置：`lyrics::mod` 负责调度与并发（多源竞速、取消、超时），本模块只负责
//! 「单个源」的 HTTP 交互与解析；打分由 `lyrics::scoring` 完成，LRC 解析与质量评估
//! 由 `lyrics::lrc` 完成。因此这里不判断「谁的歌词更好」，只做客观采集。
//!
//! 五个源：
//! - QQ 音乐、网易云：默认启用，走官方接口，vkeys 聚合 API 作为兜底。
//! - LRCLIB：一次请求即返回带时间轴的歌词，最快。
//! - 酷狗、酷我：仅手动选择（接口为非官方页面接口，稳定性差，见各自注释）。
//!
//! 关键设计与坑：
//! - 所有函数都接受 `cancel` 与 `deadline`，并在每个可能发起网络请求的节点前检查，
//!   保证多源竞速时能及时放弃，不拖慢整体响应。检查是「协作式」的，不打断正在进行的请求。
//! - 解析一律用 `serde_json::Value` 宽松取值（`get(...)` + `unwrap_or("")`），
//!   因为各平台字段命名不一致且随时可能变；宁可少取字段也不 panic。
//! - 时间字段有的返回毫秒、有的返回秒、有的返回 `"03:25"` 这类中文时长字符串，
//!   统一在这里归一为 `Option<f64>` 秒，且一律过滤 `> 1.0`（排除 0 与脏数据）。
//! - 质量门槛放在 `finish_match`：解析不出合格歌词就返回 `None`，
//!   调用方据此继续尝试下一个候选歌曲或下一个源。
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::config::LyricSource;
use crate::lyrics::http::{http_get, http_post, url_encode};
use crate::lyrics::lrc::{evaluate_lyric_quality, parse_lrc, LyricLine};
use crate::lyrics::scoring::{parse_cn_interval_secs, score_candidate, CandidateMeta, TrackQuery};

/// 单个歌词源的匹配结果。
///
/// 只有当歌词成功解析且通过质量评估时才会被构造出来，因此拿到本结构体
/// 就意味着「可用」。上层按 `score` 排序择优。
#[derive(Debug, Clone)]
pub struct SourceMatch {
    /// 数据来自哪个源，用于日志与 UI 展示。
    pub source: LyricSource,
    /// 综合分 = 元数据匹配分（`score_candidate`）+ 歌词质量分（`evaluate_lyric_quality`）。
    pub score: i32,
    /// 解析后的逐行歌词（已按时间排序）。
    pub lines: Vec<LyricLine>,
    /// 歌曲时长（秒）。优先用接口给的时长；缺失时退化为「最后一行时间 + 5 秒」。
    pub duration_secs: Option<f64>,
    /// 接口返回的标题，用于日志核对是否真的匹配上了目标歌曲。
    pub matched_title: String,
    /// 接口返回的歌手，同上。
    pub matched_artist: String,
}

/// 从指定歌词源抓取一次，返回最佳匹配（失败/超时/取消均为 `None`）。
///
/// 参数：
/// - `source`：要查询的平台。
/// - `query`：已清洗的曲目查询条件（标题/歌手/专辑/时长）。
/// - `cancel`：全局取消标志，由调度方置位（例如用户切歌）。
/// - `deadline`：本次查询的截止时刻，超时后不再发起新请求。
///
/// 这是本模块唯一的对外入口，各 `fetch_*` 函数签名保持一致以便统一分发。
pub fn fetch_from_source(
    source: LyricSource,
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    // 入口先做一次廉价检查：已被取消或已超时则根本不建连接。
    if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
        return None;
    }
    match source {
        LyricSource::QqMusic => fetch_qq_music(query, cancel, deadline),
        LyricSource::Netease => fetch_netease(query, cancel, deadline),
        LyricSource::LrcLib => fetch_lrclib(query, cancel, deadline),
        LyricSource::Kugou => fetch_kugou(query, cancel, deadline),
        LyricSource::Kuwo => fetch_kuwo(query, cancel, deadline),
    }
}

/// 拼接搜索关键词：`标题 歌手`，歌手为空时只用标题。
///
/// 注意：这里假设 `clean_title` / `clean_artist` 已由 `scoring::build_track_query`
/// 去掉「feat.」「(Live)」等噪声，本函数不再做清洗。
fn search_keyword(query: &TrackQuery) -> String {
    if query.clean_artist.is_empty() {
        query.clean_title.clone()
    } else {
        format!("{} {}", query.clean_title, query.clean_artist)
    }
}

/// 把「原始 LRC 文本 + 元数据分」组装成最终结果，并做质量兜底。
///
/// 参数：
/// - `meta_score`：搜索阶段算出的元数据匹配分。
/// - `raw_lrc`：接口返回的原始歌词文本（可能带 BOM、可能是纯文本无时间轴）。
/// - `duration_secs`：接口给出的时长，`<= 1.0` 视为无效。
///
/// 返回 `None` 的情况：LRC 解析后为空或质量不达标（`evaluate_lyric_quality`
/// 返回 `None`）。这样调用方可以静默继续尝试下一个候选，不必层层判断。
fn finish_match(
    source: LyricSource,
    meta_score: i32,
    raw_lrc: &str,
    duration_secs: Option<f64>,
    matched_title: String,
    matched_artist: String,
) -> Option<SourceMatch> {
    // 解析失败（无时间轴行）或质量过低时直接放弃这个候选。
    let lines = parse_lrc(raw_lrc);
    let quality = evaluate_lyric_quality(&lines)?;
    // 兜底时长：最后一行时间往后延 5 秒，近似「歌曲结束后歌词停留」。
    // 宁可用这个近似值，也不要让上层因为缺时长而误判为不匹配。
    let fallback_dur = lines.last().map(|l| l.time_secs + 5.0);
    Some(SourceMatch {
        source,
        score: meta_score + quality,
        lines,
        duration_secs: duration_secs.filter(|&d| d > 1.0).or(fallback_dur),
        matched_title,
        matched_artist,
    })
}

// ---------------------------------------------------------------------------
// Source 1: QQ Music (vkeys fast metadata search + c.y.qq.com official lyric
//           with automatic c.y.qq.com smartbox & vkeys lyric fallbacks)
// ---------------------------------------------------------------------------
/// QQ 音乐：两段式（先搜索拿 songmid/id，再单独取歌词），每段都有兜底。
///
/// 流程：
/// 1) vkeys 聚合搜索（快、带专辑与时长）→ 2) 官方 smartbox 搜索兜底
/// → 3) 官方歌词接口 → 4) vkeys 歌词接口兜底。
///
/// 为什么要两套歌词接口：官方 `fcg_query_lyric_new.fcg` 偶发返回空 `lyric`
/// 或触发风控，此时用 id 走 vkeys 通常还能拿到。
fn fetch_qq_music(
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    let word = url_encode(&search_keyword(query));

    // 搜索结果中挑选出的最佳候选。QQ 的取歌词接口有的要 `mid`（官方），
    // 有的要数字 `id`（vkeys），所以两者都留着，按需使用。
    struct QqPick {
        /// 数字歌曲 ID，vkeys 接口使用；可能缺失。
        id: Option<i64>,
        /// songmid 字符串，官方接口使用；可能缺失。
        mid: Option<String>,
        /// 元数据（标题/歌手/专辑/时长），后续用于回填结果与日志。
        meta: CandidateMeta,
        /// 元数据匹配分，最终得分在此基础上叠加歌词质量分。
        score: i32,
    }

    let mut pick: Option<QqPick> = None;

    // 1) Primary search: api.vkeys.cn QQ search (~100ms, includes album + interval duration)
    let vkeys_path = format!("/v2/music/tencent/search/song?word={word}");
    if let Some((200, body)) = http_get("api.vkeys.cn", &vkeys_path, "", cancel, deadline) {
        if let Ok(json) = serde_json::from_slice::<Value>(&body) {
            if let Some(list) = json.get("data").and_then(|v| v.as_array()) {
                // 只取前 12 条：热门结果通常在最前面，多取只会徒增打分开销。
                for item in list.iter().take(12) {
                    let title = item.get("song").and_then(|v| v.as_str()).unwrap_or("");
                    let artist = item.get("singer").and_then(|v| v.as_str()).unwrap_or("");
                    let album = item.get("album").and_then(|v| v.as_str()).unwrap_or("");
                    // 时长字段既可能是 "03:25" 这样的中文时长，也可能是秒数浮点，
                    // 先按字符串解析，失败再当数字，最后统一过滤掉不合理值。
                    let duration_secs = item
                        .get("interval")
                        .and_then(|v| {
                            v.as_str()
                                .and_then(parse_cn_interval_secs)
                                .or_else(|| v.as_f64())
                        })
                        .filter(|&d| d > 1.0);
                    let meta = CandidateMeta {
                        title: title.to_string(),
                        artist: artist.to_string(),
                        album: album.to_string(),
                        duration_secs,
                    };
                    let Some(score) = score_candidate(query, &meta) else {
                        continue;
                    };
                    let id = item.get("id").and_then(|v| v.as_i64());
                    let mid = item
                        .get("mid")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string);
                    if id.is_none() && mid.is_none() {
                        continue;
                    }
                    // 只要严格更高分才替换，避免同分时被后面的低质结果顶掉（先到先得）。
                    if pick.as_ref().is_none_or(|p| score > p.score) {
                        pick = Some(QqPick { id, mid, meta, score });
                    }
                }
            }
        }
    }

    // 2) Fallback search: official c.y.qq.com smartbox (~150ms)
    // 仅在主搜索完全没结果时才走兜底，并再次检查取消/超时，避免无谓连接。
    if pick.is_none() && !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        let smart_path = format!("/splcloud/fcgi-bin/smartbox_new.fcg?key={word}&format=json&utf8=1");
        if let Some((200, body)) = http_get(
            "c.y.qq.com",
            &smart_path,
            "Referer: https://y.qq.com/\r\n",
            cancel,
            deadline,
        ) {
            if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                if let Some(items) = json
                    .pointer("/data/song/itemlist")
                    .and_then(|v| v.as_array())
                {
                    for item in items {
                        let title = item.get("name").and_then(|v| v.as_str()).unwrap_or("");
                        let artist = item.get("singer").and_then(|v| v.as_str()).unwrap_or("");
                        let meta = CandidateMeta {
                            title: title.to_string(),
                            artist: artist.to_string(),
                            album: String::new(),
                            duration_secs: None,
                        };
                        let Some(score) = score_candidate(query, &meta) else {
                            continue;
                        };
                        let mid = item
                            .get("mid")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string);
                        // smartbox 的 `id` 类型不稳定：可能给字符串也可能给数字，
                        // 所以先按字符串解析，失败再退回数值分支。
                        let id = item
                            .get("id")
                            .and_then(|v| v.as_str().and_then(|s| s.parse::<i64>().ok()).or_else(|| v.as_i64()));
                        if mid.is_none() && id.is_none() {
                            continue;
                        }
                        if pick.as_ref().is_none_or(|p| score > p.score) {
                            pick = Some(QqPick { id, mid, meta, score });
                        }
                    }
                }
            }
        }
    }

    // 到这里若仍无候选，说明搜索接口全部失败或没有一条合格结果，直接放弃本源。
    let picked = pick?;

    // 3) Fetch lyric from official c.y.qq.com first (~140ms)
    // 官方接口必须带 Referer，否则会被重定向到错误页；`nobase64=1` 让它直接返回明文
    // LRC，省掉一次 Base64 解码。
    if let Some(ref mid) = picked.mid {
        let lrc_path = format!(
            "/lyric/fcgi-bin/fcg_query_lyric_new.fcg?songmid={}&format=json&nobase64=1",
            url_encode(mid)
        );
        if let Some((200, body)) = http_get(
            "c.y.qq.com",
            &lrc_path,
            "Referer: https://y.qq.com/\r\n",
            cancel,
            deadline,
        ) {
            if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                if let Some(raw_lrc) = json.get("lyric").and_then(|v| v.as_str()) {
                    if let Some(res) = finish_match(
                        LyricSource::QqMusic,
                        picked.score,
                        raw_lrc,
                        picked.meta.duration_secs,
                        picked.meta.title.clone(),
                        picked.meta.artist.clone(),
                    ) {
                        return Some(res);
                    }
                }
            }
        }
    }

    // 4) Fallback lyric fetch via vkeys QQ lyric API
    // 官方歌词接口只对部分歌曲（尤其无版权曲目）返回内容，此时用数字 id 换路子再试一次。
    if let Some(id) = picked.id {
        if !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
            let path = format!("/v2/music/tencent/lyric?id={id}");
            if let Some((200, body)) = http_get("api.vkeys.cn", &path, "", cancel, deadline) {
                if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                    if let Some(raw_lrc) = json.pointer("/data/lrc").and_then(|v| v.as_str()) {
                        return finish_match(
                            LyricSource::QqMusic,
                            picked.score,
                            raw_lrc,
                            picked.meta.duration_secs,
                            picked.meta.title,
                            picked.meta.artist,
                        );
                    }
                }
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// Source 2: NetEase Cloud Music (official search + official lyric, with vkeys fallback)
// ---------------------------------------------------------------------------
/// 网易云音乐：官方 web 搜索 + 官方歌词接口，vkeys 作为兜底。
///
/// 请求头里塞了一个伪造的国内 IP（`X-Real-IP`）：网易云对海外/未知 IP 的搜索
/// 结果会明显变少。这是社区通行做法，仅提高命中率，不做任何鉴权绕过。
fn fetch_netease(
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    let word = url_encode(&search_keyword(query));
    let fake_ip = pseudo_cn_ip();
    let headers = format!(
        "Content-Type: application/x-www-form-urlencoded\r\nReferer: https://music.163.com/\r\nX-Real-IP: {fake_ip}\r\n"
    );
    let form = format!("s={word}&type=1&limit=15&offset=0");

    // 网易云搜索结果只靠歌曲 id 就能取歌词，比 QQ 简单，不需要额外标识。
    struct NePick {
        /// 歌曲数字 ID，歌词接口的唯一参数。
        id: i64,
        /// 元数据，用于回填结果与日志。
        meta: CandidateMeta,
        /// 元数据匹配分。
        score: i32,
    }

    let mut pick: Option<NePick> = None;

    // 1) Official NetEase web search (~200-250ms, includes duration ms + album)
    if let Some((200, body)) = http_post(
        "music.163.com",
        "/api/search/get/web",
        &headers,
        form.as_bytes(),
        cancel,
        deadline,
    ) {
        if let Ok(json) = serde_json::from_slice::<Value>(&body) {
            if let Some(songs) = json.pointer("/result/songs").and_then(|v| v.as_array()) {
                for song in songs {
                    let Some(id) = song.get("id").and_then(|v| v.as_i64()) else {
                        continue;
                    };
                    let title = song.get("name").and_then(|v| v.as_str()).unwrap_or("");
                    let artist = extract_netease_artists(song);
                    let album = song
                        .pointer("/album/name")
                        .or_else(|| song.pointer("/al/name"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    // 时长字段可能是 `duration`（毫秒）或 `dt`（毫秒），统一除以 1000 变秒。
                    let duration_secs = song
                        .get("duration")
                        .or_else(|| song.get("dt"))
                        .and_then(|v| v.as_f64())
                        .map(|ms| ms / 1000.0)
                        .filter(|&d| d > 1.0);
                    let meta = CandidateMeta {
                        title: title.to_string(),
                        artist,
                        album: album.to_string(),
                        duration_secs,
                    };
                    let Some(score) = score_candidate(query, &meta) else {
                        continue;
                    };
                    if pick.as_ref().is_none_or(|p| score > p.score) {
                        pick = Some(NePick { id, meta, score });
                    }
                }
            }
        }
    }

    // 2) Fallback search via vkeys NetEase (in case official search returns anti-bot encrypted payload)
    if pick.is_none() && !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        let path = format!("/v2/music/netease?word={word}");
        if let Some((200, body)) = http_get("api.vkeys.cn", &path, "", cancel, deadline) {
            if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                if let Some(list) = json.get("data").and_then(|v| v.as_array()) {
                    for item in list.iter().take(12) {
                        let Some(id) = item.get("id").and_then(|v| v.as_i64()) else {
                            continue;
                        };
                        let title = item.get("song").and_then(|v| v.as_str()).unwrap_or("");
                        let artist = item.get("singer").and_then(|v| v.as_str()).unwrap_or("");
                        let album = item.get("album").and_then(|v| v.as_str()).unwrap_or("");
                        let meta = CandidateMeta {
                            title: title.to_string(),
                            artist: artist.to_string(),
                            album: album.to_string(),
                            duration_secs: None,
                        };
                        let Some(score) = score_candidate(query, &meta) else {
                            continue;
                        };
                        if pick.as_ref().is_none_or(|p| score > p.score) {
                            pick = Some(NePick { id, meta, score });
                        }
                    }
                }
            }
        }
    }

    let picked = pick?;

    // 3) Fetch lyric via official NetEase lyric API (~60ms)
    // `lv/kv/tv=-1` 表示不要逐字歌词（klyric）与翻译，只要标准 LRC，减少解析分支。
    let lyric_headers = format!("Referer: https://music.163.com/\r\nX-Real-IP: {fake_ip}\r\n");
    let lyric_path = format!("/api/song/lyric?id={}&lv=-1&kv=-1&tv=-1", picked.id);
    if let Some((200, body)) = http_get("music.163.com", &lyric_path, &lyric_headers, cancel, deadline) {
        if let Ok(json) = serde_json::from_slice::<Value>(&body) {
            if let Some(raw_lrc) = json.pointer("/lrc/lyric").and_then(|v| v.as_str()) {
                if let Some(res) = finish_match(
                    LyricSource::Netease,
                    picked.score,
                    raw_lrc,
                    picked.meta.duration_secs,
                    picked.meta.title.clone(),
                    picked.meta.artist.clone(),
                ) {
                    return Some(res);
                }
            }
        }
    }

    // 4) Fallback lyric fetch via vkeys NetEase lyric API
    // 官方接口对无版权/收费曲目常返回空 `lrc`，兜底接口有时还能给出纯文本歌词；
    // 这里不判空就交给 `finish_match` 会浪费一次解析，所以先用 `is_empty` 挡一道。
    if !cancel.load(Ordering::Relaxed) && Instant::now() < deadline {
        let path = format!("/v2/music/netease/lyric?id={}", picked.id);
        if let Some((200, body)) = http_get("api.vkeys.cn", &path, "", cancel, deadline) {
            if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                let raw_lrc = json
                    .pointer("/data/lrc")
                    .or_else(|| json.pointer("/data/rc"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                if !raw_lrc.is_empty() {
                    return finish_match(
                        LyricSource::Netease,
                        picked.score,
                        raw_lrc,
                        picked.meta.duration_secs,
                        picked.meta.title,
                        picked.meta.artist,
                    );
                }
            }
        }
    }

    None
}

/// 从网易云歌曲对象中提取全部歌手名，用 `" / "` 拼接。
///
/// 需要兼容两套字段：旧版搜索接口是 `artists[].name`，新版（`/api/song/...`）
/// 是 `ar[].name`。字段缺失时返回空串而不是 `None`，让打分逻辑自行处理。
fn extract_netease_artists(song: &Value) -> String {
    let arr = song
        .get("artists")
        .or_else(|| song.get("ar"))
        .and_then(|v| v.as_array());
    let Some(arr) = arr else {
        return String::new();
    };
    let names: Vec<&str> = arr
        .iter()
        .filter_map(|a| a.get("name").and_then(|v| v.as_str()))
        .collect();
    names.join(" / ")
}

/// 生成一个伪中国 IP（`114.x.x.x`），用作网易云请求的 `X-Real-IP`。
///
/// 只用当前时间的纳秒低位做散列：同一秒内的重复调用可能得到相同结果，但这无所谓，
/// 目的只是让服务端看到「像国内地址」而非固定指纹。各段限制在 20..220 之间，
/// 避开 0/1/255 这类明显非法的网段。
fn pseudo_cn_ip() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(12345);
    let b = ((nanos >> 4) % 200) + 20;
    let c = ((nanos >> 12) % 200) + 20;
    let d = ((nanos >> 20) % 200) + 20;
    format!("114.{b}.{c}.{d}")
}

// ---------------------------------------------------------------------------
// Source 3: LRCLIB (single round-trip search with syncedLyrics inline!)
// ---------------------------------------------------------------------------
/// LRCLIB：一次请求就把带时间轴的歌词拿到手，是本项目最快的源。
///
/// 接口有两种查询形式：只有标题时用 `q=` 模糊搜；有歌手时用
/// `track_name=` + `artist_name=` 精确查（后者命中率明显更高）。
///
/// 与其它源不同，这里对前 20 条结果都完整评估并取最优，而不是「取第一个够格的」，
/// 因为 LRCLIB 是社区库，同名歌曲可能有多个版本（现场/翻唱），必须靠打分区分。
fn fetch_lrclib(
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    let path = if query.clean_artist.is_empty() {
        format!("/api/search?q={}", url_encode(&query.clean_title))
    } else {
        format!(
            "/api/search?track_name={}&artist_name={}",
            url_encode(&query.clean_title),
            url_encode(&query.clean_artist)
        )
    };

    let (200, body) = http_get("lrclib.net", &path, "", cancel, deadline)? else {
        return None;
    };
    let list = serde_json::from_slice::<Value>(&body).ok()?;
    let items = list.as_array()?;

    let mut best: Option<SourceMatch> = None;
    for item in items.iter().take(20) {
        // 只认带时间轴的 `syncedLyrics`；纯文本 `plainLyrics` 对卡拉OK式滚动显示无用。
        let synced = item
            .get("syncedLyrics")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if synced.trim().is_empty() {
            continue;
        }
        let title = item.get("trackName").and_then(|v| v.as_str()).unwrap_or("");
        let artist = item.get("artistName").and_then(|v| v.as_str()).unwrap_or("");
        let album = item.get("albumName").and_then(|v| v.as_str()).unwrap_or("");
        let duration_secs = item
            .get("duration")
            .and_then(|v| v.as_f64())
            .filter(|&d| d > 1.0);
        let meta = CandidateMeta {
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            duration_secs,
        };
        let Some(meta_score) = score_candidate(query, &meta) else {
            continue;
        };
        // 这里比的是「元数据分 + 质量分」的总分，而不是单独的歌词质量，
        // 避免一首高质量但根本不是同一首歌的歌词胜出。
        if let Some(candidate) = finish_match(
            LyricSource::LrcLib,
            meta_score,
            synced,
            duration_secs,
            meta.title,
            meta.artist,
        ) {
            if best.as_ref().is_none_or(|b| candidate.score > b.score) {
                best = Some(candidate);
            }
        }
    }

    best
}

// ---------------------------------------------------------------------------
// Source 4 (Manual-only): KuGou Music (songsearch.kugou.com + lyrics.kugou.com)
// ---------------------------------------------------------------------------
/// 酷狗音乐（仅手动选择）：搜索 → 候选歌词 → 下载，共三次请求。
///
/// 为什么不走官方开放平台：那需要 AppKey 与签名，静态客户端放密钥不可接受，
/// 因此这里用网页版接口，稳定性完全不受我们控制，故只在用户手动指定时使用。
///
/// 流程要点：搜索结果先按分数排序，再对前 3 名逐个尝试取歌词，
/// 任一成功即返回（同名不同版本时，第一名取不到歌词还能退到第二、三名）。
fn fetch_kugou(
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    let word = url_encode(&search_keyword(query));
    let search_path = format!(
        "/song_search_v2?keyword={word}&page=1&pagesize=10&platform=WebFilter"
    );
    let (200, body) = http_get("songsearch.kugou.com", &search_path, "", cancel, deadline)? else {
        return None;
    };
    let json = serde_json::from_slice::<Value>(&body).ok()?;
    let list = json.pointer("/data/lists").and_then(|v| v.as_array())?;

    // 元素含义：(元数据分, FileHash, 时长秒, 标题, 歌手)。
    // FileHash 是酷狗歌词接口的唯一凭据，没有它后面全是空转，因此先过滤掉空 hash。
    let mut ranked: Vec<(i32, String, Option<f64>, String, String)> = Vec::new();
    for item in list.iter().take(10) {
        let hash = item
            .get("FileHash")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        if hash.is_empty() {
            continue;
        }
        // 搜索结果里的歌名/歌手会被 `<em>` 高亮标签包裹（如 `<em>十年</em>`），
        // 必须先剥掉再打分，否则标题永远匹配不上。
        let title = strip_em_tags(item.get("SongName").and_then(|v| v.as_str()).unwrap_or(""));
        let artist = strip_em_tags(item.get("SingerName").and_then(|v| v.as_str()).unwrap_or(""));
        let album = strip_em_tags(item.get("AlbumName").and_then(|v| v.as_str()).unwrap_or(""));
        let duration_secs = item
            .get("Duration")
            .and_then(|v| v.as_f64())
            .filter(|&d| d > 1.0);
        let meta = CandidateMeta {
            title: title.clone(),
            artist: artist.clone(),
            album,
            duration_secs,
        };
        let Some(score) = score_candidate(query, &meta) else {
            continue;
        };
        ranked.push((score, hash.to_string(), duration_secs, title, artist));
    }
    // 降序排序，取分最高的前 3 个候选继续尝试。
    ranked.sort_by(|a, b| b.0.cmp(&a.0));

    for (meta_score, hash, duration_secs, title, artist) in ranked.into_iter().take(3) {
        // 三次请求的循环内部也要检查：一次候选就可能耗掉几百毫秒。
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return None;
        }
        // duration 参数要求毫秒；未知时长时传 0，接口仍会返回候选（可能不准）。
        let dur_ms = duration_secs.map(|d| (d * 1000.0).round() as u64).unwrap_or(0);
        let cand_path = format!(
            "/search?ver=1&man=yes&client=pc&hash={}&duration={}",
            url_encode(&hash),
            dur_ms
        );
        let Some((200, cand_body)) =
            http_get("lyrics.kugou.com", &cand_path, "", cancel, deadline)
        else {
            continue;
        };
        let Ok(cand_json) = serde_json::from_slice::<Value>(&cand_body) else {
            continue;
        };
        let Some(first_cand) = cand_json
            .get("candidates")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
        else {
            continue;
        };
        let id = first_cand
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let accesskey = first_cand
            .get("accesskey")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if id.is_empty() || accesskey.is_empty() {
            continue;
        }
        // 下载接口的 `id` + `accesskey` 必须成对使用，二者都来自上一步候选列表；
        // 直接拼在 query 里而不做二次签名，是这个网页接口的既有行为。
        let dl_path = format!(
            "/download?ver=1&client=pc&id={}&accesskey={}&fmt=lrc&charset=utf8",
            url_encode(id),
            url_encode(accesskey)
        );
        let Some((200, dl_body)) = http_get("lyrics.kugou.com", &dl_path, "", cancel, deadline)
        else {
            continue;
        };
        let Ok(dl_json) = serde_json::from_slice::<Value>(&dl_body) else {
            continue;
        };
        let Some(b64) = dl_json.get("content").and_then(|v| v.as_str()) else {
            continue;
        };
        // 酷狗这里返回的是 Base64 编码的 LRC 文本（不是明文），必须解码后才交给解析器。
        let Some(raw_lrc) = decode_base64_utf8(b64) else {
            continue;
        };
        if let Some(matched) = finish_match(
            LyricSource::Kugou,
            meta_score,
            &raw_lrc,
            duration_secs,
            title,
            artist,
        ) {
            return Some(matched);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Source 5 (Manual-only): KuWo Music (search.kuwo.cn + m.kuwo.cn)
// ---------------------------------------------------------------------------
/// 酷我音乐（仅手动选择）：搜索 → 取歌词，共两次请求。
///
/// 与其它源最大的不同：酷我返回的是**单引号包裹的类 JS 对象**，不是合法 JSON，
/// 必须先经 `normalize_single_quoted_json` 转换，再 `serde_json::from_str`。
/// 另一个不同点：歌词是结构化的 `lrclist`（已带时间戳），不需要 `parse_lrc`，
/// 因此这里就地构建 `LyricLine`，并把「大段空白」推断为间奏标记。
fn fetch_kuwo(
    query: &TrackQuery,
    cancel: &AtomicBool,
    deadline: Instant,
) -> Option<SourceMatch> {
    let word = url_encode(&search_keyword(query));
    let search_path = format!(
        "/r.s?all={word}&ft=music&client=kt&pn=0&rn=10&rformat=json&encoding=utf8&vipver=1&show_copyright_off=1&mobi=1"
    );
    let (200, body) = http_get("search.kuwo.cn", &search_path, "", cancel, deadline)? else {
        return None;
    };
    // 响应体可能不是合法 UTF-8，用 `from_utf8_lossy` 容错；随后必须做引号归一化才能反序列化。
    let normalized = normalize_single_quoted_json(&String::from_utf8_lossy(&body));
    let json = serde_json::from_str::<Value>(&normalized).ok()?;
    let list = json.get("abslist").and_then(|v| v.as_array())?;

    // 元素含义：(分数, 纯数字 rid, 时长秒, 标题, 歌手)。
    let mut ranked: Vec<(i32, String, Option<f64>, String, String)> = Vec::new();
    for item in list.iter().take(10) {
        let raw_rid = item
            .get("MUSICRID")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        // MUSICRID 形如 `MUSIC_228908`，歌词接口只要数字部分；
        // 同时校验必须全为 ASCII 数字，防止把畸形值拼进 URL。
        let rid = raw_rid.strip_prefix("MUSIC_").unwrap_or(raw_rid).trim();
        if rid.is_empty() || !rid.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let title = decode_basic_entities(
            item.get("SONGNAME")
                .or_else(|| item.get("NAME"))
                .and_then(|v| v.as_str())
                .unwrap_or(""),
        );
        // 酷我用 `&` 分隔多位歌手（如 "周杰伦&费玉清"），这里换成 " / " 以与其它源统一，
        // 便于打分时按歌手逐个比对。注意 replace 产生的临时 String 立刻被 `.as_str()`
        // 借用，必须写在同一个表达式内（临时值存活到语句结束）。
        let artist = decode_basic_entities(
            item.get("ARTIST")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .replace('&', " / ")
                .as_str(),
        );
        let album = decode_basic_entities(
            item.get("ALBUM").and_then(|v| v.as_str()).unwrap_or(""),
        );
        let duration_secs = item
            .get("DURATION")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            })
            .filter(|&d| d > 1.0);
        let meta = CandidateMeta {
            title: title.clone(),
            artist: artist.clone(),
            album,
            duration_secs,
        };
        let Some(score) = score_candidate(query, &meta) else {
            continue;
        };
        ranked.push((score, rid.to_string(), duration_secs, title, artist));
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0));

    // 依次尝试前 3 名，取第一个歌词可用的。
    for (meta_score, rid, duration_secs, title, artist) in ranked.into_iter().take(3) {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return None;
        }
        let lrc_path = format!("/newh5/singles/songinfoandlrc?musicId={rid}&httpsStatus=1");
        let Some((200, lrc_body)) = http_get("m.kuwo.cn", &lrc_path, "", cancel, deadline) else {
            continue;
        };
        let Ok(lrc_json) = serde_json::from_slice::<Value>(&lrc_body) else {
            continue;
        };
        let Some(lrclist) = lrc_json.pointer("/data/lrclist").and_then(|v| v.as_array()) else {
            continue;
        };
        let mut lines: Vec<LyricLine> = Vec::with_capacity(lrclist.len());
        // `pending_empty_gap`：上一行是空行（纯音乐段），需要等下一行非空歌词出现时，
        // 才能判断这段空白是否够长、是否要标记为间奏。
        let mut pending_empty_gap = false;
        for row in lrclist {
            // time 可能是数字也可能被序列化成字符串；同时排除 NaN/负数等异常值。
            let Some(t_secs) = row
                .get("time")
                .and_then(|v| {
                    v.as_f64()
                        .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
                })
                .filter(|t| t.is_finite() && *t >= 0.0)
            else {
                continue;
            };
            let text = decode_basic_entities(
                row.get("lineLyric")
                    .and_then(|v| v.as_str())
                    .unwrap_or(""),
            );
            let trimmed = text.trim();
            if trimmed.is_empty() {
                // 空行本身不入库，只用来标记「这一段间隔」；间隔阈值 4.5 秒
                // 是与 lrc 解析器一致的约定，低于此值通常只是排版换行。
                if let Some(prev) = lines.last_mut() {
                    if t_secs - prev.time_secs >= 4.5 {
                        prev.explicit_interlude_after = true;
                    }
                }
                pending_empty_gap = true;
                continue;
            }
            // 上一个时间点是空行，且距前一实词行足够久 → 同样是一次间奏。
            if pending_empty_gap {
                if let Some(prev) = lines.last_mut() {
                    if t_secs - prev.time_secs >= 4.5 {
                        prev.explicit_interlude_after = true;
                    }
                }
                pending_empty_gap = false;
            }
            lines.push(LyricLine {
                time_secs: t_secs,
                text: trimmed.to_string(),
                explicit_interlude_after: false,
            });
        }
        // 接口顺序不保证，按时间再排一次；用 `total_cmp` 而非 `partial_cmp`
        // 以规避 NaN 导致的 `unwrap` 问题（虽然上面已过滤，仍保守处理）。
        lines.sort_by(|a, b| a.time_secs.total_cmp(&b.time_secs));
        let Some(quality) = evaluate_lyric_quality(&lines) else {
            continue;
        };
        let api_dur = lrc_json
            .pointer("/data/songinfo/duration")
            .and_then(|v| {
                v.as_f64()
                    .or_else(|| v.as_str().and_then(|s| s.trim().parse::<f64>().ok()))
            })
            .filter(|&d| d > 1.0);
        // 三方时长来源的优先级：搜索结果的 DURATION → 歌曲信息的 duration →
        // 最后一行时间 + 5 秒。前两者可能缺失或为 0，`> 1.0` 过滤已经把明显错误的值挡掉。
        let fallback_dur = lines.last().map(|l| l.time_secs + 5.0);
        return Some(SourceMatch {
            source: LyricSource::Kuwo,
            score: meta_score + quality,
            lines,
            duration_secs: duration_secs.or(api_dur).or(fallback_dur),
            matched_title: title,
            matched_artist: artist,
        });
    }
    None
}

/// 去掉酷狗搜索结果里的 `<em>` / `<EM>` 高亮标签并裁剪首尾空白。
///
/// 只处理这一种标签：酷狗只会用它标红命中的关键词，不必引入完整 HTML 解析器。
fn strip_em_tags(s: &str) -> String {
    s.replace("<em>", "")
        .replace("</em>", "")
        .replace("<EM>", "")
        .replace("</EM>", "")
        .trim()
        .to_string()
}

/// 解码酷我返回的常见 HTML 实体并裁剪首尾空白。
///
/// 顺序有讲究：`&amp;` 必须最后替换成 `&`（此实现里它在 `&nbsp;` 之后、其余之前），
/// 否则 `&amp;lt;` 这类双重转义会被二次还原成 `<`。这里只覆盖标题/歌手会用到的几种，
/// 不追求完整性，够用即可。
fn decode_basic_entities(s: &str) -> String {
    s.replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .trim()
        .to_string()
}

/// Converts KuWo's single-quoted JS-object response into valid RFC 8259 JSON.
///
/// 把酷我的「单引号 JS 对象」响应转换成合法 JSON。
///
/// 转换规则（状态机）：
/// - 单引号字符串的开/闭引号 → 双引号；
/// - 字符串内部的原生双引号 → 转义为 `\"`，否则会提前结束 JSON 字符串；
/// - 已有的反斜杠转义：`\'` 降级为裸单引号，`\"` 升级为 `\\\"`，
///   其余合法转义（`\\ \/ \b \f \n \r \t \u`）原样保留；
/// - 控制字符（< 0x20，如裸换行）在 JSON 字符串里非法，直接替换为空格；
/// - 单引号字符串之外的内容（对象结构、数字、布尔、双引号字符串）原样透传。
///
/// 注意：不做完整词法校验，遇到未闭合引号时只保证输出不会 panic（尾部会静默丢弃语义）。
fn normalize_single_quoted_json(raw: &str) -> String {
    // 预留一点余量，避免转义过程中反复扩容。
    let mut out = String::with_capacity(raw.len() + 64);
    // 是否处于单引号字符串内部。
    let mut in_single = false;
    // 上一步是否读到了反斜杠（决定下一个字符按「转义字符」还是「普通字符」处理）。
    let mut escaped = false;
    for ch in raw.chars() {
        if in_single {
            if escaped {
                // 已消费掉反斜杠，这里只负责产出「等价于原意」的字符。
                match ch {
                    '\'' => out.push('\''),
                    '"' => out.push_str("\\\""),
                    '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u' => {
                        out.push('\\');
                        out.push(ch);
                    }
                    // 未知转义：丢掉反斜杠保留字符，避免产出非法 JSON。
                    other => out.push(other),
                }
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '\'' {
                in_single = false;
                out.push('"');
            } else if ch == '"' {
                // 字符串里的裸双引号必须转义，例如歌名 `Rock "N" Roll`。
                out.push_str("\\\"");
            } else if (ch as u32) < 0x20 {
                // JSON 规范禁止字符串内出现未转义控制字符。
                out.push(' ');
            } else {
                out.push(ch);
            }
        } else if ch == '\'' {
            in_single = true;
            out.push('"');
        } else {
            out.push(ch);
        }
    }
    out
}

/// Minimal zero-dependency Base64 -> UTF-8 decoder (for KuGou LRC payloads).
///
/// 最小实现的 Base64 → UTF-8 解码器（用于酷狗歌词载荷）。
///
/// 为什么不用 base64 crate：整个项目只在这一处需要解码，自己写 20 行可以省一个依赖。
/// 特性：
/// - 接受 `=` 填充与 CR/LF/空格/制表符等空白（酷狗返回的载荷可能带换行）；
/// - 遇到非法字符返回 `None`，而不是猜测或丢弃；
/// - 非法 UTF-8 用 `from_utf8_lossy` 替换而非报错（歌词偶尔有坏字节，不该整首丢弃）；
/// - 末尾可能带 UTF-8 BOM，必须剥掉，否则首行时间戳标签会解析失败。
fn decode_base64_utf8(input: &str) -> Option<String> {
    // 每 4 个字符产出 3 字节，按此预估容量避免多次扩容。
    let mut buf = Vec::with_capacity(input.len() * 3 / 4);
    // 位累加器：不断把 6 位塞进来，攒满 8 位就吐出一个字节。
    let mut acc: u32 = 0;
    // 当前累加器里还有多少位有效数据（0..8）。
    let mut bits: u8 = 0;
    for b in input.bytes() {
        // 映射到 6 位值：A-Z(0..25)、a-z(26..51)、0-9(52..61)、+ 和 /。
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\r' | b'\n' | b' ' | b'\t' => continue,
            _ => return None,
        };
        acc = (acc << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            // 取高 8 位作为输出字节，低位继续留在累加器里。
            buf.push((acc >> bits) as u8);
        }
    }
    let text = String::from_utf8_lossy(&buf);
    Some(text.trim_start_matches('\u{feff}').to_string())
}

#[cfg(test)]
/// 单元测试：只覆盖两个纯函数（Base64 解码、单引号 JSON 归一化）；
/// 其余逻辑依赖真实网络，放在下面的 `#[ignore]` 测试里手动跑。
mod tests {
    use super::*;

    #[test]
    /// 验证 Base64 中文解码，以及单引号 JSON 里「内嵌双引号」这一最易错的转义路径。
    fn decodes_base64_utf8_and_normalizes_kuwo_json() {
        assert_eq!(decode_base64_utf8("5Y2B5bm0").as_deref(), Some("十年"));
        let raw = "{'abslist':[{'MUSICRID':'MUSIC_123','NAME':'Rock \"N\" Roll','ARTIST':'A'}]}";
        let v: Value = serde_json::from_str(&normalize_single_quoted_json(raw)).unwrap();
        assert_eq!(v["abslist"][0]["MUSICRID"], "MUSIC_123");
        assert_eq!(v["abslist"][0]["NAME"], "Rock \"N\" Roll");
    }

    #[test]
    #[ignore = "live network check for manual-only KuGou and KuWo sources"]
    /// 真实联网冒烟测试（默认 `#[ignore]`）：确认酷狗、酷我两个手动源可用且够快。
    ///
    /// 断言两条硬指标：歌词行数 ≥ 10，单源耗时 < 3 秒（超时预算给到 2800ms）。
    /// 网络抖动时可能误报，因此不纳入 CI，只在改动这两个源后手动执行。
    fn live_kugou_and_kuwo_manual_sources() {
        use std::time::Duration;
        let cancel = AtomicBool::new(false);
        let q = crate::lyrics::scoring::build_track_query("十年", "陈奕迅", "黑白灰", 205.0);
        for src in [LyricSource::Kugou, LyricSource::Kuwo] {
            let t0 = Instant::now();
            let res = fetch_from_source(src, &q, &cancel, t0 + Duration::from_millis(2800));
            let ms = t0.elapsed().as_millis();
            let m = res.unwrap_or_else(|| panic!("{src:?} returned no synced lyrics ({ms}ms)"));
            eprintln!(
                "[LIVE] {} -> score={} lines={} dur={:?} elapsed={}ms matched='{} - {}' first='{}'",
                src.label_zh(),
                m.score,
                m.lines.len(),
                m.duration_secs,
                ms,
                m.matched_title,
                m.matched_artist,
                m.lines[0].text
            );
            assert!(m.lines.len() >= 10, "{src:?} too few lines");
            assert!(ms < 3000, "{src:?} too slow: {ms}ms");
        }
    }
}
