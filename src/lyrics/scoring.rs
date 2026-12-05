//! 歌词匹配打分模块。
//!
//! 职责：把系统媒体会话（SMTC）给出的原始元数据（标题/艺术家/专辑/时长）清洗成检索词，
//! 再对各个歌词源返回的候选曲目逐项打分，最终挑出「确实是同一首歌」的那一条。
//!
//! 在整体架构中的位置：本模块位于 `lyrics` 目录下，只负责纯计算，不发起任何网络请求，
//! 也不访问注册表或 Win32；调用方（歌词抓取流程）拿到候选列表后逐条调用 [`score_candidate`]，
//! 因此这里是可单元测试的策略核心，改动风险集中在阈值与权重上。
//!
//! 关键设计：
//! 1. 打分维度是「标题 + 艺术家 + 时长 + 专辑 + 版本纯净度」，时长是最精确的信号，
//!    但并非所有源都返回时长，所以各维度都是可缺省的加分项，缺省时给中性分而非 0。
//! 2. 采用「硬拒绝」而非「扣分」处理明显不同的歌：艺术家完全不重合、标题毫不相干时直接
//!    返回 `None`，避免靠其他维度把错误候选拉回及格线。
//! 3. 版权/版本陷阱（Live、翻唱、伴奏、0.8x 变速、DJ 版）单独做惩罚，防止把现场版歌词
//!    配到录音室版本上。
//! 4. 浏览器与视频播放器一律不参与歌词匹配，避免「看视频时弹出歌词」这种误报。

use std::collections::HashSet;

use crate::config::LyricSource;

/// 一次检索所使用的规范化查询条件。
///
/// 由 [`build_track_query`] 从 SMTC 原始元数据清洗而来，字段均已去掉首尾空白，
/// 空字符串表示该维度不可用（例如某些播放器不上报专辑）。
#[derive(Debug, Clone)]
pub struct TrackQuery {
    /// 清洗后的曲名，已剥离「正在播放:」前缀与浏览器视频标题后缀。
    pub clean_title: String,
    /// 清洗后的艺术家；若原始元数据是占位值（如 "网易云"）会被清空。
    pub clean_artist: String,
    /// 清洗后的专辑名，仅去首尾空白，不做更多变形。
    pub clean_album: String,
    /// 曲目时长（秒）。非有限值或小于等于 1 秒时统一归零，表示「时长不可用」。
    pub duration_secs: f64,
}

/// 歌词源返回的一条候选曲目元数据。
///
/// 各源字段完整度不一：`duration_secs` 为 `None` 表示该源没有提供时长，
/// 此时打分逻辑会跳过时长维度而不是按 0 分处理。
#[derive(Debug, Clone)]
pub struct CandidateMeta {
    /// 候选曲名，可能带有 "(Live)"、"(feat. XXX)" 之类的版本/合作标记。
    pub title: String,
    /// 候选艺术家，可能是 "A/B/C" 这类多艺术家拼接串。
    pub artist: String,
    /// 候选专辑名，可能为空。
    pub album: String,
    /// 候选时长（秒）；`None` 表示源未提供。
    pub duration_secs: Option<f64>,
}

/// 被各播放器当作「艺术家」上报的占位字符串（通常是应用名或平台名）。
///
/// 这些值出现在 SMTC 的 artist 字段里并不代表真实歌手，必须当作空值处理，
/// 否则会把「网易云」当成歌手去和候选做匹配，造成奇怪的命中。
const PLACEHOLDER_ARTISTS: &[&str] = &[
    "edge",
    "chrome",
    "firefox",
    "potplayer",
    "bilibili",
    "哔哩哔哩",
    "网易云",
    "云音乐",
    "qq音乐",
    "qq 音乐",
    "qqmusic",
    "酷狗",
    "kugou",
    "酷我",
    "kuwo",
    "虾米",
    "咪咕",
    "汽水音乐",
    "spotify",
    "apple music",
    "itunes",
    "youtube music",
    "soundcloud",
    "系统媒体",
];

/// 浏览器/视频网站自动拼进标签页标题的后缀。
///
/// 这类后缀出现在曲名里会污染检索词，导致搜不到歌，所以清洗时直接剥掉。
/// 注意顺序：先匹配到的先剥离，然后 `break`，避免把完整曲名越剥越短。
const BROWSER_VIDEO_SUFFIXES: &[&str] = &[
    "_哔哩哔哩_bilibili",
    "- 哔哩哔哩",
    "- YouTube",
    "-电视剧-高清完整正版视频在线观看-优酷",
    "-电影-高清完整正版视频在线观看-优酷",
    "-综艺-高清完整正版视频在线观看-优酷",
    "-动漫-高清完整正版视频在线观看-优酷",
];

/// 表示「这是另一种版本」的标记词。
///
/// 候选标题里出现而查询标题里没有时，视为版本不一致并施加重罚。
/// ASCII 标记（如 "live"、"dj"）按单词边界匹配，避免 "Alive"/"Deliver" 被误判。
const VERSION_MARKERS: &[&str] = &[
    "live",
    "现场",
    "演唱会",
    "音乐会",
    "remix",
    "混音",
    "伴奏",
    "纯音乐",
    "instrumental",
    "karaoke",
    "钢琴曲",
    "吉他曲",
    "弹唱",
    "翻唱",
    "cover",
    "原唱",
    "独唱",
    "合唱",
    "片段",
    "慢摇",
    "0.8x",
    "1.2x",
    "dj",
];

/// Dedicated music player AUMID / executable fragments allowed to fetch & display lyrics.
/// Browsers (Edge/Chrome/Firefox/etc.) and video players (Bilibili/PotPlayer/VLC/mpv/etc.)
/// are strictly excluded so watching videos never triggers false lyric matches.
///
/// 只有「专业音乐播放器」的标识片段才允许触发歌词。
/// 判定方式是子串包含：`app_id` 通常是可执行文件名或 AUMID，写法不统一，
/// 用包含匹配比精确相等更稳，代价是必须保证列表里没有过短的通用词。
const MUSIC_PLAYER_ALLOWLIST: &[&str] = &[
    "cloudmusic",
    "netease",
    "163music",
    "qqmusic",
    "kugou",
    "kuwo",
    "soda",
    "qishui",
    "汽水",
    "migu",
    "spotify",
    "applemusic",
    "apple.music",
    "itunes",
    "cider",
    "youtubemusic",
    "youtube music",
    "ytmusic",
    "lx-music",
    "lxmusic",
    "yesplaymusic",
    "saltplayer",
    "musicfree",
    "listen1",
    "alger",
    "moekoe",
    "foobar",
    "musicbee",
    "aimp",
    "winamp",
    "dopamine",
    "mediamonkey",
    "tidal",
    "deezer",
    "qobuz",
    "amazonmusic",
    "soundcloud",
    "groove",
    "zunemusic",
    "roon",
];

/// Returns true ONLY for recognized dedicated music players with a valid track title.
/// All browsers and video apps are rejected so watching videos never shows lyrics.
///
/// 参数：
/// - `app_id`：SMTC 上报的应用标识（AUMID 或进程可执行文件名）；
/// - `title`：当前播放标题，用于排除空标题与「正在播放」这类占位；
/// - `_artist`：保留参数，当前不参与判断（艺术家由后续打分环节负责）。
///
/// 返回：`true` 表示允许为此应用拉取并展示歌词。
/// 注意：这里只做「应用白名单 + 标题非空」的粗筛，真正的曲目匹配交给 [`score_candidate`]。
pub fn is_eligible_for_lyrics(app_id: &str, title: &str, _artist: &str) -> bool {
    let t = title.trim();
    if t.is_empty() || t == "正在播放" {
        return false;
    }
    let app_lower = app_id.to_ascii_lowercase();
    if app_lower.is_empty() {
        return false;
    }
    MUSIC_PLAYER_ALLOWLIST.iter().any(|k| app_lower.contains(k))
}

/// Cleans raw SMTC metadata into a normalized search query (Title + Artist + Album + Duration).
///
/// 清洗步骤：
/// 1. 去标题首尾空白，并剥离「正在播放: / Now Playing:」之类的前缀；
/// 2. 剥离浏览器/视频网站拼进来的标题后缀；
/// 3. 清洗艺术家中的平台占位值；
/// 4. 若艺术家为空但标题形如 "Title - Artist"，则按第一个 " - " 拆分，
///    并把右侧作为艺术家、左侧作为标题（这是部分播放器上报元数据的坏习惯）；
/// 5. 时长非法（非有限值或 <= 1 秒）时归零，表示不可用。
///
/// 返回：可直接用于构造检索请求的 [`TrackQuery`]。
pub fn build_track_query(title: &str, artist: &str, album: &str, duration_secs: f64) -> TrackQuery {
    let mut clean_title = title.trim().to_string();
    for prefix in ["正在播放: ", "正在播放：", "Now Playing: ", "Playing: "] {
        if let Some(stripped) = clean_title.strip_prefix(prefix) {
            clean_title = stripped.trim().to_string();
            break;
        }
    }
    for suffix in BROWSER_VIDEO_SUFFIXES {
        if let Some(stripped) = clean_title.strip_suffix(suffix) {
            clean_title = stripped.trim().to_string();
            break;
        }
    }

    let mut clean_artist = clean_artist(artist);
    // If SMTC puts "Title - Artist" in title and leaves artist blank, split carefully.
    // 中文注释：仅在艺术家为空时才拆分，避免把正常的「A - B」曲名误当成「曲名 - 歌手」。
    if clean_artist.is_empty() {
        if let Some((left, right)) = clean_title.split_once(" - ") {
            let l = left.trim();
            let r = right.trim();
            if !l.is_empty() && !r.is_empty() {
                let next_title = l.to_string();
                clean_artist = super::scoring::clean_artist(r);
                clean_title = next_title;
            }
        }
    }

    let clean_album = album.trim().to_string();
    // 时长小于 1 秒或为 NaN/Inf 时视为「未提供」，统一归零，后续打分据此跳过时长维度。
    let dur = if duration_secs.is_finite() && duration_secs > 1.0 {
        duration_secs
    } else {
        0.0
    };

    TrackQuery {
        clean_title,
        clean_artist,
        clean_album,
        duration_secs: dur,
    }
}

/// 清洗艺术家字段：去掉首尾空白，并把平台占位值判定为空。
///
/// 占位判定规则：整串等于占位词（不区分大小写），或串长度不超过 16 且包含占位词。
/// 加长度限制是为了避免把 "Chrome Sparks" 这类真实乐队名当成浏览器误杀。
///
/// 返回：清洗后的艺术家；占位时返回空 [`String`]（而非原始值）。
pub fn clean_artist(artist: &str) -> String {
    let trimmed = artist.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    if PLACEHOLDER_ARTISTS
        .iter()
        .any(|p| lower == *p || (lower.len() <= 16 && lower.contains(*p)))
    {
        return String::new();
    }
    trimmed.to_string()
}

/// Scores a candidate track against SMTC query metadata (Title + Artist + Duration + Album + Version Purity).
/// Returns `None` if the candidate is clearly a different song or wrong artist.
///
/// 权重总览（及格线 20 分）：
/// - 标题：完全相同 +35 / 去括号后相同 +30 / 互相包含 +24 / 非中文标题的模糊匹配 +16，全不命中直接拒绝；
/// - 艺术家：任一方缺失 +10 / 集合有交集 +28 / 有部分重名 +20，完全不重合直接拒绝；
/// - 时长：误差 <=1s +30，<=2.5s +25，<=4.5s +16，<=8s +4，>8s -28；任一方无时长记 0；
/// - 专辑：相同 +14 / 互相包含 +8 / 都不含 -4；缺任一方记 0；
/// - 版本：候选多出 Live/翻唱/伴奏等标记时 -45。
///
/// 注意：时长误差过大时给的是负分而不是 0，因为「时长差 10 秒以上」几乎可以断定是
/// 另一条录音（现场版、剪辑版、串烧），必须把它压到及格线以下。
pub fn score_candidate(query: &TrackQuery, cand: &CandidateMeta) -> Option<i32> {
    let want_title = normalize_token(&query.clean_title);
    let cand_title = normalize_token(&cand.title);
    if want_title.is_empty() || cand_title.is_empty() {
        return None;
    }

    // 1. Title score (up to +35)
    // 中文注释：去括号后再比一次，是为了兼容「晴天」对上「晴天（Live）」这类同曲不同标注的情况。
    let want_stripped = normalize_token(&strip_parenthetical(&query.clean_title));
    let cand_stripped = normalize_token(&strip_parenthetical(&cand.title));

    let title_score = if cand_title == want_title {
        35
    } else if !want_stripped.is_empty() && cand_stripped == want_stripped {
        30
    } else if cand_title.contains(&want_title) || want_title.contains(&cand_title) {
        24
    } else if !is_chinese_title(&query.clean_title) && is_loose_title_match(&cand_title, &want_title) {
        16
    } else {
        return None;
    };

    // 2. Artist score (up to +28, rejects totally mismatched non-empty artists)
    // 中文注释：多艺术家串先拆成集合再求交集，任一单方缺失都只给中性分，不因此拒绝候选。
    let want_artists = split_artists(&query.clean_artist);
    let cand_artists = split_artists(&cand.artist);
    let artist_score = if want_artists.is_empty() || cand_artists.is_empty() {
        10
    } else if !want_artists.is_disjoint(&cand_artists) {
        28
    } else if has_partial_artist_overlap(&want_artists, &cand_artists) {
        20
    } else {
        return None;
    };

    // 3. Duration score (most precise signal when SMTC provides duration! up to +30)
    // 中文注释：只有双方都有有效时长时才计分，否则记 0（中性），避免惩罚信息缺失的源。
    let duration_score = match (query.duration_secs > 1.0, cand.duration_secs) {
        (true, Some(cd)) if cd > 1.0 => {
            let diff = (cd - query.duration_secs).abs();
            if diff <= 1.0 {
                30
            } else if diff <= 2.5 {
                25
            } else if diff <= 4.5 {
                16
            } else if diff <= 8.0 {
                4
            } else {
                -28
            }
        }
        _ => 0,
    };

    // 4. Album score (up to +14)
    // 中文注释：专辑只是辅助信号，权重低；不匹配只小扣 -4，不足以单独否决一条正确候选。
    let want_album = normalize_token(&query.clean_album);
    let cand_album = normalize_token(&cand.album);
    let album_score = if !want_album.is_empty() && !cand_album.is_empty() {
        if cand_album == want_album {
            14
        } else if cand_album.contains(&want_album) || want_album.contains(&cand_album) {
            8
        } else {
            -4
        }
    } else {
        0
    };

    // 5. Version purity (blocks Live / Cover / Remix / Instrumental / 原唱 when not requested)
    // 中文注释：-45 足以抵消标题+艺术家+时长的正常加分，确保版本不符时不会误配。
    let version_penalty = if has_extra_version_marker(&query.clean_title, &cand.title) {
        -45
    } else {
        0
    };

    let total = title_score + artist_score + duration_score + album_score + version_penalty;
    // 及格线 20：低于此分视为「不是同一首歌」，宁可不显示歌词也不要显示错歌词。
    if total < 20 {
        None
    } else {
        Some(total)
    }
}

/// Source priority bonus used in Auto mode: QQ Music is highest priority by default,
/// while a clearly higher-scoring match from NetEase or LRCLIB still wins cleanly.
///
/// 返回：自动模式下给该源的加分（QQ 音乐 4 分，网易 1 分，其余 0 分）。
/// 注意：加分刻意做得很小，只用于「分数接近时的偏好」，不允许翻盘明显更优的候选。
pub fn auto_source_priority_bonus(source: LyricSource) -> i32 {
    match source {
        LyricSource::QqMusic => 4,
        LyricSource::Netease => 1,
        LyricSource::LrcLib | LyricSource::Kugou | LyricSource::Kuwo => 0,
    }
}

/// 总分完全相同时的最终排序依据（数值越大越优先）。
///
/// 与 [`auto_source_priority_bonus`] 的区别：这里是确定性的兜底顺序，
/// 用于 `max_by_key` 这类需要稳定结果的场景，保证同一份数据每次选出同一条。
pub fn source_tiebreak_rank(source: LyricSource) -> u8 {
    match source {
        LyricSource::QqMusic => 3,
        LyricSource::Netease => 2,
        LyricSource::LrcLib => 1,
        LyricSource::Kugou | LyricSource::Kuwo => 0,
    }
}

/// 解析「4分29秒」这种中文时长表示，返回总秒数。
///
/// 返回：`Some(秒)` 表示解析成功；缺少「分」「秒」关键字、顺序颠倒（秒在分之前）、
/// 或数字部分无法解析时返回 `None`。
/// 注意：这里用字节下标切片，`fen + '分'.len_utf8()` 是不可省略的——
/// '分' 是 3 字节 UTF-8 字符，直接 `fen + 1` 会切在字符中间导致 panic。
pub fn parse_cn_interval_secs(interval: &str) -> Option<f64> {
    let fen = interval.find('分')?;
    let miao = interval.find('秒')?;
    if miao <= fen {
        return None;
    }
    let mins: f64 = interval[..fen].trim().parse().ok()?;
    let secs: f64 = interval[fen + '分'.len_utf8()..miao].trim().parse().ok()?;
    Some(mins * 60.0 + secs)
}

/// 把字符串归一化成只含小写字母与数字的比较用 token。
///
/// 丢弃所有标点、空白、emoji，并逐字符做小写展开（`to_lowercase` 可能返回多个字符，
/// 例如 'İ'），因此不能用简单的 `s.to_lowercase()` 后过滤。
/// 返回：归一化结果；原文全是标点时返回空串。
pub fn normalize_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
        }
    }
    out
}

/// 把多艺术家字符串拆成归一化 token 集合。
///
/// 分隔符覆盖中英文常见写法：`/`、`、`、`,`、`，`、`&`、`×`、`;`、`；`、`|`、`+`。
/// 返回：去重后的集合；空片段会被忽略。
fn split_artists(s: &str) -> HashSet<String> {
    let mut set = HashSet::new();
    for part in s.split(['/', '、', ',', '，', '&', '×', ';', '；', '|', '+']) {
        let n = normalize_token(part);
        if !n.is_empty() {
            set.insert(n);
        }
    }
    set
}

/// 判断两个艺术家集合是否存在「部分包含」关系（如 "周杰伦" 与 "周杰伦Jay"）。
///
/// 只对长度 >= 2 的 token 做包含判断：单个字符（如 "A"）参与包含匹配几乎必然误判。
/// 返回：存在一对互相包含的 token 时为 `true`。
fn has_partial_artist_overlap(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    for x in a {
        if x.chars().count() < 2 {
            continue;
        }
        for y in b {
            if y.chars().count() >= 2 && (x.contains(y.as_str()) || y.contains(x.as_str())) {
                return true;
            }
        }
    }
    false
}

/// 去掉字符串中所有成对括号包裹的内容，支持中英文圆括号与方括号/【】。
///
/// 实现为一个深度计数器：左括号 depth+1，右括号 depth-1（用 `saturating_sub` 防止
/// 右括号多于左括号时下溢），只有 depth 为 0 的字符才会被保留。
/// 注意：这是「按字符流」而非「按配对区间」的扫描，嵌套括号也能正确处理。
/// 返回：去掉括号内容后的字符串。
fn strip_parenthetical(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0usize;
    for ch in s.chars() {
        match ch {
            '(' | '（' | '[' | '【' => depth += 1,
            ')' | '）' | ']' | '】' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

/// 去掉标题里标记「合作/客串」的括号片段，如 "(feat. XXX)"、"(with YYY)"。
///
/// 与 [`strip_parenthetical`] 不同，这里只删除内容含 feat/ft./with 的括号，
/// 保留 "(Live)"、"(伴奏)" 等版本标记，交给后续版本判定处理。
/// 返回：处理后的字符串。
fn strip_collaboration_tags(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        let close = match c {
            '(' => Some(')'),
            '（' => Some('）'),
            '[' => Some(']'),
            '【' => Some('】'),
            _ => None,
        };
        if let Some(close_ch) = close {
            // 在当前括号之后找最近的一个配对右括号；找不到就当作普通字符处理。
            if let Some(rel) = chars[i + 1..].iter().position(|&x| x == close_ch) {
                let end = i + 1 + rel;
                let inner: String = chars[i + 1..end].iter().collect::<String>().to_lowercase();
                if inner.contains("feat") || inner.contains("ft.") || inner.contains("with ") {
                    i = end + 1;
                    continue;
                }
            }
        }
        out.push(c);
        i += 1;
    }
    out
}

/// 判断候选标题是否带有查询标题所没有的「版本标记」。
///
/// 两类判定：一是候选含 "版" 而查询不含（如 "钢琴版"）；二是候选命中了
/// [`VERSION_MARKERS`] 中某个词而查询没命中。
/// 比较前会先用 [`strip_collaboration_tags`] 剥掉 feat./with 片段，避免把合作曲
/// 误判成版本差异。
/// 返回：`true` 表示候选是另一个版本，应当在打分时重罚。
pub fn has_extra_version_marker(want_title: &str, cand_title: &str) -> bool {
    let cand = strip_collaboration_tags(cand_title).to_lowercase();
    let want = strip_collaboration_tags(want_title).to_lowercase();

    if cand.contains('版') && !want.contains('版') {
        return true;
    }
    for marker in VERSION_MARKERS {
        if contains_marker(&cand, marker) && !contains_marker(&want, marker) {
            return true;
        }
    }
    false
}

/// 在文本中查找标记词，ASCII 标记要求两侧不与其他 ASCII 字母相邻。
///
/// 这样 "live" 能命中 "Song (Live)"，但不会命中 "Alive" 或 "Deliver"；
/// 中文标记直接按子串命中（中文没有单词边界概念）。
/// 注意：`text.as_bytes()[start - 1]` 只在 `start > 0` 时执行，且 ASCII 标记的
/// 前一个字节若属于多字节字符，其高位为 1，`is_ascii_alphabetic()` 返回 false，
/// 因而不会越界或误判。
fn contains_marker(text: &str, marker: &str) -> bool {
    let is_ascii = marker.is_ascii();
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(marker) {
        let start = offset + pos;
        let end = start + marker.len();
        if !is_ascii {
            return true;
        }
        let left_ok = start == 0 || !text.as_bytes()[start - 1].is_ascii_alphabetic();
        let right_ok = end >= text.len() || !text.as_bytes()[end].is_ascii_alphabetic();
        if left_ok && right_ok {
            return true;
        }
        // 当前位置不满足边界条件，往后挪一个字节继续找下一个出现位置。
        offset = start + 1;
    }
    false
}

/// 判断标题是否「以中文为主」：含汉字，且不含日文假名或韩文。
///
/// 用途：中文标题不能走模糊匹配（[`is_loose_title_match`]），因为中文短标题
/// 字面差异大、模糊匹配误判率极高。
/// 返回：含汉字且无假名/韩文时为 `true`。
fn is_chinese_title(title: &str) -> bool {
    let mut has_han = false;
    for c in title.chars() {
        if ('\u{3040}'..='\u{30FF}').contains(&c) || ('\u{AC00}'..='\u{D7AF}').contains(&c) {
            return false;
        }
        if ('\u{4E00}'..='\u{9FFF}').contains(&c) {
            has_han = true;
        }
    }
    has_han
}

/// 非中文标题的宽松匹配：用最长公共子串判断两条标题是否足够相似。
///
/// 阈值：最长公共子串长度 >= max(3, ceil(较短串长度 * 0.6))。
/// 只用于纯 ASCII/其他语言标题（中文标题不调用此函数）。
/// 实现说明：这是滚动数组版 LCS 子串 DP，`prev` 保存上一行、`cur` 保存当前行，
/// 每行结束用 `mem::swap` 交换并 `fill(0)` 复位，复杂度 O(m*n)、空间 O(n)。
/// 返回：达标则为 `true`；任一串短于 3 个字符直接拒绝。
fn is_loose_title_match(cand: &str, want: &str) -> bool {
    let ca: Vec<char> = cand.chars().collect();
    let wb: Vec<char> = want.chars().collect();
    if ca.len() < 3 || wb.len() < 3 {
        return false;
    }
    let shorter = ca.len().min(wb.len());
    let need = 3usize.max(((shorter as f64) * 0.6).ceil() as usize);
    let mut prev = vec![0usize; wb.len() + 1];
    let mut cur = vec![0usize; wb.len() + 1];
    let mut best = 0usize;
    for &a in &ca {
        for (j, &b) in wb.iter().enumerate() {
            cur[j + 1] = if a == b { prev[j] + 1 } else { 0 };
            best = best.max(cur[j + 1]);
        }
        std::mem::swap(&mut prev, &mut cur);
        cur.fill(0);
    }
    best >= need
}

/// 打分策略的单元测试。
///
/// 覆盖四类回归场景：版本纯净度优先、时长决胜、版本标记不误伤英文单词、
/// 以及浏览器/视频播放器必须被拒绝。
#[cfg(test)]
mod tests {
    use super::*;

    /// 验证录音室原版得分明显高于 Live 版，且翻唱候选直接被拒绝。
    #[test]
    fn prefers_original_studio_track_over_cover_or_live() {
        let q = build_track_query("晴天", "周杰伦", "叶惠美", 269.0);

        let studio = CandidateMeta {
            title: "晴天".into(),
            artist: "周杰伦".into(),
            album: "叶惠美".into(),
            duration_secs: Some(269.0),
        };
        let live = CandidateMeta {
            title: "晴天 (Live)".into(),
            artist: "周杰伦".into(),
            album: "魔天伦演唱会".into(),
            duration_secs: Some(270.0),
        };
        let cover = CandidateMeta {
            title: "晴天 (原唱 周杰伦)".into(),
            artist: "RyaVocal".into(),
            album: "晴天".into(),
            duration_secs: Some(270.0),
        };

        let s_studio = score_candidate(&q, &studio).expect("studio matches");
        let s_live = score_candidate(&q, &live).unwrap_or(0);
        let s_cover = score_candidate(&q, &cover);

        // 差距必须大于 30，确保 Live 版不会因为专辑/时长接近而被选中。
        assert!(s_studio > s_live + 30);
        assert!(s_cover.is_none());
    }

    /// 验证时长是决胜信号：时长接近的候选必须优于剪辑版候选。
    #[test]
    fn duration_breaks_ties_accurately() {
        let q = build_track_query("Midnight City", "M83", "", 243.0);
        let exact = CandidateMeta {
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Hurry Up, We're Dreaming".into(),
            duration_secs: Some(243.5),
        };
        let short_edit = CandidateMeta {
            title: "Midnight City".into(),
            artist: "M83".into(),
            album: "Single".into(),
            duration_secs: Some(195.0),
        };
        assert!(score_candidate(&q, &exact).unwrap() > score_candidate(&q, &short_edit).unwrap_or(0));
    }

    /// 验证 ASCII 版本标记按单词边界匹配：Alive/Deliver 不算 live，feat 不算版本差异。
    #[test]
    fn does_not_misclassify_alive_or_feat_dj() {
        assert!(!has_extra_version_marker("Alive", "Alive"));
        assert!(!has_extra_version_marker("Deliver", "Deliver"));
        assert!(!has_extra_version_marker("Shape of You", "Shape of You (feat. DJ Snake)"));
        assert!(has_extra_version_marker("晴天", "晴天 (钢琴版)"));
        assert!(has_extra_version_marker("晴天", "晴天 (Live)"));
    }

    /// 验证中文「X分Y秒」时长解析，包括 0 分的情况。
    #[test]
    fn parses_chinese_interval_format() {
        assert_eq!(parse_cn_interval_secs("4分29秒"), Some(269.0));
        assert_eq!(parse_cn_interval_secs("0分45秒"), Some(45.0));
    }

    /// 验证应用白名单：浏览器/视频播放器必须拒绝，专业音乐播放器必须放行。
    #[test]
    fn rejects_browsers_and_video_players_for_lyrics() {
        // Browsers watching videos (even when UP/Channel is populated as artist!) -> MUST reject
        assert!(!is_eligible_for_lyrics("msedge.exe", "晴天", "某UP主"));
        assert!(!is_eligible_for_lyrics("chrome.exe", "十年", "YouTube Channel"));
        assert!(!is_eligible_for_lyrics("firefox.exe", "稻香", "B站UP"));
        assert!(!is_eligible_for_lyrics("bilibili.exe", "晴天", "周杰伦"));
        assert!(!is_eligible_for_lyrics("PotPlayerMini64.exe", "Movie.mkv", ""));
        assert!(!is_eligible_for_lyrics("vlc.exe", "Video", ""));

        // Dedicated music players -> allowed
        assert!(is_eligible_for_lyrics("cloudmusic.exe", "十年", "陈奕迅"));
        assert!(is_eligible_for_lyrics("QQMusic.exe", "晴天", "周杰伦"));
        assert!(is_eligible_for_lyrics("KuGou.exe", "稻香", "周杰伦"));
        assert!(is_eligible_for_lyrics("Spotify.exe", "Blinding Lights", "The Weeknd"));
        assert!(is_eligible_for_lyrics("SodaMusic.exe", "晴天", "周杰伦"));
        assert!(is_eligible_for_lyrics("AppleInc.AppleMusicWin_nzyj5cx40ttqa!App", "晴天", "周杰伦"));
    }
}
