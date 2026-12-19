//! 轻量联网搜索：Bing RSS 检索 + OpenKodo 模型整理（失败逐个换下一个），
//! 结果作为文本附件内嵌到本地 Qwen4 请求。

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const DEFAULT_MODELS: &[&str] = &[
    "deepseek-v4.1-flash-1214",
    "deepseek-v4.1-flash-1017",
    "glm-5.3-flash",
];
const BING_URL: &str = "https://www.bing.com/search?format=rss&count=8&setlang=zh-Hans&q=";
const SYS_PROMPT: &str = "你是联网搜索整理助手。根据下面提供的搜索结果回答用户问题，使用中文，简洁准确；关键信息后用 [编号] 标注来源；如果搜索结果不足以回答，请直接说明缺少什么信息，不要编造。";
const CANCELLED: &str = "__cancelled__";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WebResult {
    pub(crate) title: String,
    pub(crate) link: String,
    pub(crate) desc: String,
}

/// 联网搜索主流程：返回要内嵌到用户消息的附件正文。
pub fn search(query: &str, cancel: &AtomicBool) -> Result<String, String> {
    search_observed(query, cancel).0
}

/// Count only fully parsed RSS entries. None means parsing was not reached.
pub(crate) fn search_observed(query: &str, cancel: &AtomicBool) -> (Result<String, String>, Option<u8>) {
    // 隔离候选不联网：网页搜索在这里整体关闭
    if crate::isolated_enabled() {
        let _ = (query, cancel);
        return (Err("隔离候选已禁用联网搜索".to_string()), None);
    }
    let mut result_count = None;
    let res = search_with_observed(query, cancel, |url, flag| curl_text(url, 20, flag), ask_model, &mut result_count);
    (res, result_count)
}

#[cfg(test)]
fn search_with<F, S>(query: &str, cancel: &AtomicBool, fetch: F, synthesize: S) -> Result<String, String>
where
    F: FnOnce(&str, &AtomicBool) -> Result<String, String>,
    S: FnMut(&str, &str, &str) -> Option<String>,
{
    search_with_observed(query, cancel, fetch, synthesize, &mut None)
}

fn search_with_observed<F, S>(query: &str, cancel: &AtomicBool, fetch: F, mut synthesize: S, result_count: &mut Option<u8>) -> Result<String, String>
where
    F: FnOnce(&str, &AtomicBool) -> Result<String, String>,
    S: FnMut(&str, &str, &str) -> Option<String>,
{
    let q = query.trim();
    if q.is_empty() {
        return Err("query_empty".into());
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    let search_q: String = q.chars().take(200).collect();
    let url = format!("{BING_URL}{}", url_encode(&search_q));
    let xml = fetch(&url, cancel)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    let lower = xml.to_ascii_lowercase();
    if !lower.contains("<rss") || !lower.contains("</rss>") {
        return Err("rss_parse_error".into());
    }
    let results = parse_rss(&xml, 8);
    *result_count = Some(results.len() as u8);
    if results.is_empty() {
        return Err("rss_no_results".into());
    }
    let sources = format_sources(&results);
    for model in models() {
        if cancel.load(Ordering::Relaxed) {
            return Err(CANCELLED.into());
        }
        if let Some(answer) = synthesize(&model, q, &sources) {
            if cancel.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            return Ok(build_attach(Some(&model), &answer, &results));
        }
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    Ok(build_attach(None, "", &results))
}

fn models() -> Vec<String> {
    if let Ok(v) = std::env::var("QWEN4CTL_WEB_MODELS") {
        let list: Vec<String> = v
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if !list.is_empty() {
            return list;
        }
    }
    DEFAULT_MODELS.iter().map(|s| s.to_string()).collect()
}

fn curl_cmd() -> std::process::Command {
    let mut c = std::process::Command::new("curl.exe");
    #[cfg(windows)]
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

const HTTP_MARKER: &str = "\nQ4HTTP:";

fn rss_transport(code: Option<i32>, wire: &[u8]) -> Result<String, String> {
    if code == Some(28) {
        return Err("rss_timeout".into());
    }
    let wire = String::from_utf8_lossy(wire);
    let (body, tail) = wire.rsplit_once(HTTP_MARKER).unwrap_or(("", ""));
    let http = tail.trim().parse::<u16>().ok();
    if http == Some(429) {
        return Err("rss_rate_limited".into());
    }
    if let Some(status @ 300..=599) = http {
        return Err(format!("rss_http_{status}"));
    }
    if code != Some(0) {
        return Err("rss_transport_error".into());
    }
    if !matches!(http, Some(200..=299)) {
        return Err("rss_missing_http_status".into());
    }
    if body.trim().is_empty() {
        return Err("rss_empty_body".into());
    }
    Ok(body.to_string())
}

fn curl_text(url: &str, timeout_s: u32, cancel: &AtomicBool) -> Result<String, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    let out = curl_cmd()
        .args([
            "-sS",
            "-L",
            "--max-time",
            &timeout_s.to_string(),
            "--write-out",
            "\nQ4HTTP:%{http_code}",
            "-A",
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/126.0 Safari/537.36",
            url,
        ])
        .output()
        .map_err(|_| "rss_launch_error".to_string())?;
    if cancel.load(Ordering::Relaxed) {
        return Err(CANCELLED.into());
    }
    rss_transport(out.status.code(), &out.stdout)
}

fn ask_model(model: &str, query: &str, sources: &str) -> Option<String> {
    let url = std::env::var("QWEN4CTL_WEB_URL")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| crate::shot::VLM_OPENKODO_URL.to_string());
    let key = std::env::var("QWEN4CTL_WEB_KEY")
        .or_else(|_| std::env::var("QWEN4CTL_OCR_OPENKODO_KEY"))
        .unwrap_or_else(|_| crate::shot::VLM_OPENKODO_KEY.to_string());
    if url.trim().is_empty() || key.trim().is_empty() {
        return None;
    }
    let user_msg = format!("问题：{query}\n\n搜索结果：\n{sources}");
    let reasoning = if model.starts_with("deepseek-") {
        ",\"reasoning_effort\":\"none\""
    } else {
        ""
    };
    let body = format!(
        "{{\"model\":\"{}\",\"messages\":[{{\"role\":\"system\",\"content\":\"{}\"}},{{\"role\":\"user\",\"content\":\"{}\"}}],\"max_tokens\":1500,\"temperature\":0.2{},\"stream\":false}}",
        json_escape(model),
        json_escape(SYS_PROMPT),
        json_escape(&user_msg),
        reasoning
    );
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!("qwen4_web_{}_{seq}.json", std::process::id()));
    std::fs::write(&tmp, &body).ok()?;
    let out = curl_cmd()
        .args([
            "-sS",
            "--max-time",
            "30",
            "-H",
            &format!("Authorization: Bearer {key}"),
            "-H",
            "Content-Type: application/json",
            "--data-binary",
            &format!("@{}", tmp.to_string_lossy()),
            &url,
        ])
        .output();
    let _ = std::fs::remove_file(&tmp);
    let out = out.ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let content = crate::shot::extract_message_content(&text)?
        .trim()
        .to_string();
    if content.is_empty() {
        None
    } else {
        Some(content)
    }
}

fn format_sources(results: &[WebResult]) -> String {
    let mut s = String::new();
    for (i, r) in results.iter().enumerate() {
        s.push_str(&format!(
            "[{}] {}\n链接：{}\n摘要：{}\n\n",
            i + 1,
            r.title,
            r.link,
            r.desc
        ));
    }
    s.trim_end().to_string()
}

fn build_attach(model: Option<&str>, answer: &str, results: &[WebResult]) -> String {
    let mut s = String::from("（联网搜索结果）\n");
    match model {
        Some(m) if !answer.trim().is_empty() => {
            s.push_str(&format!("整理模型：{m}\n\n回答：\n{}\n\n", answer.trim()));
        }
        _ => s.push_str("模型整理不可用，以下为原始搜索摘要。\n\n"),
    }
    s.push_str("来源：\n");
    for (i, r) in results.iter().enumerate() {
        s.push_str(&format!("[{}] {}\n{}\n", i + 1, r.title, r.link));
        if !r.desc.is_empty() {
            s.push_str(&format!("{}\n", r.desc));
        }
        s.push('\n');
    }
    s.trim_end().to_string()
}

pub(crate) fn url_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(*b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

pub(crate) fn parse_rss(xml: &str, limit: usize) -> Vec<WebResult> {
    let mut out = Vec::new();
    let mut rest = xml;
    while out.len() < limit {
        let Some(a) = rest.find("<item>") else { break };
        let after = &rest[a + 6..];
        let Some(b) = after.find("</item>") else { break };
        let item = &after[..b];
        rest = &after[b + 7..];
        let title = clean_text(tag_raw(item, "title").unwrap_or(""));
        let link = clean_text(tag_raw(item, "link").unwrap_or(""));
        let desc = clean_text(tag_raw(item, "description").unwrap_or(""));
        if title.is_empty() || link.is_empty() {
            continue;
        }
        out.push(WebResult {
            title: truncate_chars(&title, 160),
            link: truncate_chars(&link, 500),
            desc: truncate_chars(&desc, 400),
        });
    }
    out
}

fn tag_raw<'a>(item: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let a = item.find(&open)? + open.len();
    let b = item[a..].find(&close)? + a;
    Some(&item[a..b])
}

fn clean_text(s: &str) -> String {
    let t = s.trim();
    let inner = t
        .strip_prefix("<![CDATA[")
        .and_then(|x| x.strip_suffix("]]>"))
        .unwrap_or(t);
    let unescaped = unescape_xml(inner);
    let stripped = strip_tags(&unescaped);
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut depth = 0u32;
    for c in s.chars() {
        match c {
            '<' => depth = depth.saturating_add(1),
            '>' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(c),
            _ => {}
        }
    }
    out
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(j) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let ent = &tail[1..j];
        let ch = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => {
                if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                    u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                } else if let Some(dec) = ent.strip_prefix('#') {
                    dec.parse::<u32>().ok().and_then(char::from_u32)
                } else {
                    None
                }
            }
        };
        if let Some(c) = ch {
            out.push(c);
        } else {
            out.push('&');
            out.push_str(ent);
            out.push(';');
        }
        rest = &tail[j + 1..];
    }
    out.push_str(rest);
    out
}

fn truncate_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        s.chars().take(n).collect()
    }
}

/// 离线自检用例（不发网络请求）
pub fn selftest() -> Vec<(&'static str, bool)> {
    let enc = url_encode("上海 Rust");
    let sample = r#"<?xml version="1.0"?><rss><channel>
<item><title>上海 &amp; 天气 &lt;b&gt;预报&lt;/b&gt;</title><link>https://example.com/a?x=1&amp;y=2</link><description><![CDATA[今天 <b>晴</b> 转多云]]></description></item>
<item><title>Rust 1.85</title><link>https://example.com/rust</link><description>release &quot;notes&quot; &#39;ok&#39;</description></item>
<item><title></title><link>https://example.com/skip</link></item>
</channel></rss>"#;
    let items = parse_rss(sample, 8);
    let rss_ok = items.len() == 2
        && items[0].title == "上海 & 天气 预报"
        && items[0].link == "https://example.com/a?x=1&y=2"
        && items[0].desc == "今天 晴 转多云"
        && items[1].desc == "release \"notes\" 'ok'";
    let attach = build_attach(Some("deepseek-v4.1-flash-1214"), "答案 [1]", &items);
    let attach_ok = attach.contains("（联网搜索结果）")
        && attach.contains("整理模型：deepseek-v4.1-flash-1214")
        && attach.contains("答案 [1]")
        && attach.contains("[1] 上海 & 天气 预报")
        && attach.contains("https://example.com/rust");
    let raw_attach = build_attach(None, "", &items);
    let raw_ok = raw_attach.contains("原始搜索摘要") && raw_attach.contains("https://example.com/rust");
    let json = json_escape("a\"b\\c\nd\te");
    let json_ok = json == "a\\\"b\\\\c\\nd\\te";
    vec![
        ("web url_encode handles CJK and spaces", enc == "%E4%B8%8A%E6%B5%B7%20Rust"),
        ("web parse_rss strips tags, unescapes, skips empty title", rss_ok),
        ("web build_attach embeds answer and sources", attach_ok),
        ("web build_attach fallback includes raw sources", raw_ok),
        ("web json_escape escapes quotes and controls", json_ok),
    ]
}

#[cfg(test)]
mod dot_web_evidence {
    use super::*;
    const RSS: &str = "<rss><channel><item><title>fixture</title><link>https://example.invalid/f</link><description>fixture only</description></item></channel></rss>";

    #[test]
    fn legacy_selftest() {
        for (name, ok) in selftest() {
            assert!(ok, "{name}");
        }
    }

    #[test]
    fn separate_transport_classes() {
        assert_eq!(rss_transport(Some(28), b"").unwrap_err(), "rss_timeout");
        assert_eq!(rss_transport(Some(0), b"fixture\nQ4HTTP:429").unwrap_err(), "rss_rate_limited");
        assert_eq!(rss_transport(Some(0), b"fixture\nQ4HTTP:503").unwrap_err(), "rss_http_503");
        assert_eq!(rss_transport(Some(0), b"\nQ4HTTP:200").unwrap_err(), "rss_empty_body");
        assert_eq!(rss_transport(Some(7), b"\nQ4HTTP:000").unwrap_err(), "rss_transport_error");
        assert_eq!(rss_transport(Some(0), b"fixture").unwrap_err(), "rss_missing_http_status");
    }

    #[test]
    fn search_success_and_fallback() {
        let c = AtomicBool::new(false);
        let got = search_with("fixture", &c, |_,_| Ok(RSS.into()), |_,_,_| Some("summary".into())).unwrap();
        assert!(got.contains("summary"));
        let got = search_with("fixture", &c, |_,_| Ok(RSS.into()), |_,_,_| None).unwrap();
        assert!(got.contains("https://example.invalid/f"));
    }

    #[test]
    fn empty_malformed_and_fetch_failure_do_not_synthesize() {
        let c = AtomicBool::new(false);
        for (xml, expected) in [("<html/>","rss_parse_error"),("<rss><channel/></rss>","rss_no_results")] {
            let got = search_with("fixture", &c, |_,_| Ok(xml.into()), |_,_,_| panic!("not called"));
            assert_eq!(got.unwrap_err(),expected);
        }
        let got = search_with("fixture", &c, |_,_| Err("rss_timeout".into()), |_,_,_| panic!("not called"));
        assert_eq!(got.unwrap_err(),"rss_timeout");
    }

    #[test]
    fn cancellation_discards_late_results() {
        let c = AtomicBool::new(true);
        let got = search_with("fixture", &c, |_,_| panic!("not called"), |_,_,_| panic!("not called"));
        assert_eq!(got.unwrap_err(),CANCELLED);
        c.store(false,Ordering::Relaxed);
        let got = search_with("fixture", &c, |_, flag| {
            flag.store(true,Ordering::Relaxed);
            Ok(RSS.into())
        }, |_,_,_| panic!("not called"));
        assert_eq!(got.unwrap_err(),CANCELLED);
    }
}
