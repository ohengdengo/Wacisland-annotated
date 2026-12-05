//! # LRC 歌词解析
//!
//! LRC 是最常见的同步歌词格式，长这样：
//! ```text
//! [ti:晴天]
//! [offset:+500]
//! [00:28.88][01:45.12]故事的小黄花
//! [00:32.5]从出生那年就飘着
//! ```
//! 本模块把它解析成按时间排序的 [`LyricLine`] 列表，并处理三类现实问题：
//!
//! 1. **格式混乱**：有的源用 `.` 分隔小数，有的用 `:`；有的是三位毫秒，有的两位。
//! 2. **HTML 实体**：QQ 音乐接口会返回 `&#39;` 这类转义。
//! 3. **占位歌词**：「纯音乐，请欣赏」「作词: xxx」这类行要识别出来并剔除，
//!    否则会被当成真正的歌词显示，评分也会失真。

/// 一行已经解析好的歌词。
#[derive(Debug, Clone, PartialEq)]
pub struct LyricLine {
    /// 该行开始的时间（秒，从歌曲开头算起）
    pub time_secs: f64,
    /// 歌词正文（已去掉时间标签、已压缩空白）
    pub text: String,
    /// True when the LRC explicitly marked an empty instrumental gap (>=4.5s) before the next line.
    /// 原文在「本行之后」出现了 ≥4.5 秒的空歌词区间（即间奏），渲染时可以插入过渡动画。
    pub explicit_interlude_after: bool,
}

/// Unescapes HTML numeric/named entities commonly returned by QQ Music LRC endpoints.
///
/// 先做一次快速判断：不含 `&` 就直接返回，避免对绝大多数正常歌词做 12 次 `replace`
/// （每次 `replace` 都会分配新 String，这是个很实际的性能细节）。
pub fn unescape_lrc_entities(raw: &str) -> String {
    if !raw.contains('&') {
        return raw.to_string();
    }
    raw.replace("&#10;", "\n")
        .replace("&#13;", "\r")
        .replace("&#32;", " ")
        .replace("&#38;", "&")
        .replace("&#39;", "'")
        .replace("&#40;", "(")
        .replace("&#41;", ")")
        .replace("&#45;", "-")
        .replace("&#58;", ":")
        .replace("&apos;", "'")
        .replace("&quot;", "\"")
        .replace("&amp;", "&")
}

/// Parses standard synced LRC text into sorted `(time_secs, text)` lines.
/// Supports `[mm:ss.ff]`, `[mm:ss.fff]`, `[mm:ss.f]`, `[mm:ss:ff]`, `[mm:ss]`,
/// multi-timestamp lines (`[00:10.00][01:20.00]Chorus`), and `[offset:±ms]`.
///
/// 解析分三步：① 逐行提取时间标签与正文；② 统一应用 global offset 并排序；
/// ③ 合并空行、标记间奏、去重。
pub fn parse_lrc(raw: &str) -> Vec<LyricLine> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    let text = unescape_lrc_entities(raw);
    let mut global_offset_secs = 0.0_f64;
    // 先用 (时间, 正文) 的原始二元组收集，最后再转成 LyricLine
    let mut raw_entries: Vec<(f64, String)> = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        // 空行、以及 [ti:] [ar:] [by:] 这类元数据行直接跳过
        if line.is_empty() || !line.starts_with('[') {
            continue;
        }

        // Check [offset:±ms] metadata tag
        // 处理 [offset:±ms]：正值表示歌词偏早，需要把时间戳整体减掉
        if let Some(rest) = line.strip_prefix("[offset:").and_then(|s| s.strip_suffix(']')) {
            if let Ok(ms) = rest.trim().parse::<i64>() {
                // Standard LRC offset: positive means lyrics are ahead (subtract from timestamps)
                global_offset_secs = -(ms as f64) / 1000.0;
            }
            continue;
        }

        // 一行可能带多个时间标签，例如 [00:10.00][01:20.00]副歌
        // 用 cursor 不断吃掉开头的 [..]，直到遇到非时间标签
        let mut timestamps: Vec<f64> = Vec::new();
        let mut cursor = line;
        while cursor.starts_with('[') {
            let Some(close) = cursor.find(']') else { break };
            let tag = &cursor[1..close];
            if let Some(secs) = parse_timestamp(tag) {
                timestamps.push(secs);
                cursor = &cursor[close + 1..];
            } else {
                // 不是合法时间戳（例如 [ti:...]），停止解析标签
                break;
            }
        }

        if timestamps.is_empty() {
            continue;
        }

        let body = clean_lyric_body(cursor);
        // 同一句歌词复制到每个时间点
        for ts in timestamps {
            raw_entries.push((ts, body.clone()));
        }
    }

    // 应用全局偏移，并保证不出现负数时间
    if global_offset_secs.abs() > 0.0001 {
        for (ts, _) in &mut raw_entries {
            *ts = (*ts + global_offset_secs).max(0.0);
        }
    }

    // 按时间稳定排序；total_cmp 能正确处理 NaN，比 partial_cmp().unwrap() 安全
    raw_entries.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut lines: Vec<LyricLine> = Vec::with_capacity(raw_entries.len());
    // 记录「上一段空歌词的起始时间」，用于判断是否构成间奏
    let mut pending_empty_ts: Option<f64> = None;

    for (ts, body) in raw_entries {
        if body.is_empty() {
            // 第一行之前或连续空行不记录
            if pending_empty_ts.is_none() && !lines.is_empty() {
                pending_empty_ts = Some(ts);
            }
            continue;
        }
        // 空档 ≥ 4.5 秒才认定为「间奏」，给上一行打标记
        if let Some(empty_ts) = pending_empty_ts.take() {
            if ts - empty_ts >= 4.5 {
                if let Some(prev) = lines.last_mut() {
                    prev.explicit_interlude_after = true;
                }
            }
        }
        lines.push(LyricLine {
            time_secs: ts,
            text: body,
            explicit_interlude_after: false,
        });
    }

    // Deduplicate identical consecutive timestamps keeping the first non-empty text
    // 去重：时间差 <5ms 且文本相同的重复行只保留一条
    lines.dedup_by(|b, a| (a.time_secs - b.time_secs).abs() < 0.005 && a.text == b.text);
    lines
}

/// Evaluates whether parsed LRC represents real synced vocal lyrics (rejects pure instrumental
/// notices or single-line placeholders). Returns a quality bonus in `0..=10`, or `None` if unusable.
///
/// 这个分数会参与「多个歌词源谁更可信」的排序，所以宁可保守：
/// 只有 1 行的歌词几乎都是占位文本，直接判废。
pub fn evaluate_lyric_quality(lines: &[LyricLine]) -> Option<i32> {
    if lines.is_empty() {
        return None;
    }
    // 统计「真正的歌词行」：既不是纯音乐提示，也不是版权/制作信息
    let substantive = lines
        .iter()
        .filter(|l| !is_instrumental_notice(&l.text) && !is_credit_line(&l.text))
        .count();

    if substantive == 0 {
        return None;
    }
    // Single-line synced lyrics are almost always metadata/placeholder notices
    if lines.len() == 1 && substantive < 2 {
        return None;
    }

    let mut bonus = 0;
    if substantive >= 12 {
        bonus += 8;
    } else if substantive >= 5 {
        bonus += 5;
    } else if substantive >= 2 {
        bonus += 2;
    }
    // Bonus if timestamps span a reasonable song duration (>= 30s)
    if let (Some(first), Some(last)) = (lines.first(), lines.last()) {
        if last.time_secs - first.time_secs >= 30.0 {
            bonus += 2;
        }
    }
    Some(bonus)
}

/// 解析单个时间标签（不含方括号），例如 `00:28.88` / `00:36:25`。
///
/// 秒的小数部分按位数推断分母：1 位=十分之一，2 位=百分之一，3 位=毫秒，
/// 更多位则按 10^n 处理（最多 6 位，避免异常输入算出离谱数值）。
fn parse_timestamp(tag: &str) -> Option<f64> {
    let tag = tag.trim();
    let colon = tag.find(':')?;
    let mins: f64 = tag[..colon].trim().parse().ok()?;
    // 一首歌不可能超过 10 小时，超范围直接判非法
    if mins < 0.0 || mins > 600.0 {
        return None;
    }
    let rest = &tag[colon + 1..];
    let secs: f64 = if let Some(sep) = rest.find(['.', ':']) {
        let whole: f64 = rest[..sep].parse().ok()?;
        let frac_str = &rest[sep + 1..];
        if frac_str.is_empty() || !frac_str.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let frac_val: f64 = frac_str.parse().ok()?;
        // 根据小数位数决定分母，兼容 .5 / .50 / .500 三种写法
        let denom = match frac_str.len() {
            1 => 10.0,
            2 => 100.0,
            3 => 1000.0,
            n => 10_f64.powi(n.min(6) as i32),
        };
        whole + frac_val / denom
    } else {
        rest.parse().ok()?
    };
    // 秒数必须在 [0, 60]，允许恰好 60（某些源会写 00:60.00）
    if !(0.0..60.0).contains(&secs) && secs != 60.0 {
        return None;
    }
    Some(mins * 60.0 + secs)
}

/// 清理歌词正文：去掉首尾空白，并把换行/制表符压成单个空格。
///
/// 因为胶囊只能单行显示，正文里绝对不能出现真实换行。
fn clean_lyric_body(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    // Collapse embedded newlines/tabs into single spaces so compact pill stays strictly single-line
    if !trimmed.contains(['\r', '\n', '\t']) {
        return trimmed.to_string();
    }
    let mut out = String::with_capacity(trimmed.len());
    // last_space 用来避免连续空白产生多个空格
    let mut last_space = false;
    for ch in trimmed.chars() {
        if matches!(ch, '\r' | '\n' | '\t') {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = ch == ' ';
        }
    }
    out.trim().to_string()
}

/// 判断是否是「纯音乐 / 无歌词」这类占位提示。
fn is_instrumental_notice(text: &str) -> bool {
    let t = text.trim();
    t.contains("纯音乐")
        || t.contains("无歌词")
        || t.contains("暂无歌词")
        || t.eq_ignore_ascii_case("instrumental")
}

/// 判断是否是版权声明、制作人员名单等「非歌词」行。
///
/// 两个启发式规则：含版权关键词；或以「短前缀: 内容」形式出现（如「作词: 方文山」）。
pub fn is_credit_line(text: &str) -> bool {
    let t = text.trim();
    if t.contains("未经") || t.contains("著作权") || t.contains("不得翻唱") || t.contains("版权所有") {
        return true;
    }
    // 冒号前不超过 8 个字、整行不超过 40 字 → 很像「角色: 名字」
    if let Some(idx) = t.find([':', '：']) {
        if t[..idx].chars().count() <= 8 && t.chars().count() <= 40 {
            return true;
        }
    }
    // 「歌手 - 歌名」形式的标题行
    t.chars().count() <= 32 && t.contains(" - ")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 覆盖：标准时间戳、多时间戳、两位/三位毫秒、冒号分隔毫秒、纯秒。
    #[test]
    fn parses_standard_and_multi_timestamp_lrc() {
        let raw = "[ti:晴天]\n[ar:周杰伦]\n[00:00.00]晴天 - 周杰伦\n[00:28.88][01:45.12]故事的小黄花\n[00:32.5]从出生那年就飘着\n[00:36:25]童年的荡秋千\n[00:40]随记忆一直晃到现在\n";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 6);
        assert!((lines[1].time_secs - 28.88).abs() < 0.001);
        assert_eq!(lines[1].text, "故事的小黄花");
        assert!((lines[2].time_secs - 32.5).abs() < 0.001);
        assert!((lines[3].time_secs - 36.25).abs() < 0.001);
        assert!((lines[4].time_secs - 40.0).abs() < 0.001);
        assert!((lines[5].time_secs - 105.12).abs() < 0.001);
        assert!(evaluate_lyric_quality(&lines).is_some());
    }

    /// 覆盖：全局 offset 与 HTML 实体解码。
    #[test]
    fn honors_lrc_offset_and_html_entities() {
        let raw = "[offset:500]\n[00:10.50]Don&#39;t&#32;stop\n[00:15.50]Believing&#32;&amp;&#32;flying";
        let lines = parse_lrc(raw);
        assert_eq!(lines.len(), 2);
        assert!((lines[0].time_secs - 10.0).abs() < 0.001);
        assert_eq!(lines[0].text, "Don't stop");
        assert_eq!(lines[1].text, "Believing & flying");
    }

    /// 覆盖：纯音乐占位歌词应被判为无效。
    #[test]
    fn rejects_instrumental_placeholder() {
        let lines = parse_lrc("[00:00.00]纯音乐，请欣赏");
        assert!(evaluate_lyric_quality(&lines).is_none());
    }
}
