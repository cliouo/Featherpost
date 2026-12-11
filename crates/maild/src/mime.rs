//! MIME 解析辅助（ADR-0025）：HTML → 纯文本、正文/附件分离、头部与时间钳制。
//!
//! 这里刻意**不引入 HTML 解析依赖**。本模块要的是「取纯文本」，不是构建 DOM；
//! 真正需要 DOM 语义的是正文渲染，由系统 webview 承担（ADR-0024）。内核侧再养一份
//! HTML 解析器是重复的、且是新的攻击面。

#![deny(clippy::string_slice, clippy::indexing_slicing)]

use mailparse::{DispositionType, MailHeaderMap, ParsedMail};

use crate::events::MailAttachment;

/// 纯文本正文存储上限（字节，UTF-8 边界截断）。
pub const MAX_STORED_TEXT_BYTES: usize = 128 * 1024;
/// HTML 原文存储上限（字节）。与上一项之和留足 `MAX_FRAME_BYTES` 余量。
pub const MAX_STORED_HTML_BYTES: usize = 256 * 1024;
/// HTML 被截断时追加的标记，使前端可如实告知用户。
pub const HTML_TRUNCATION_MARKER: &str = "<!-- maild: truncated -->";
/// 单个附件 part 内联落库上限。
pub const ATTACHMENT_INLINE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// 单封邮件内联附件累计上限。
pub const ATTACHMENT_INLINE_TOTAL_MAX_BYTES: usize = 8 * 1024 * 1024;
/// 列表预览字符数。
pub const SNIPPET_CHARS: usize = 200;
/// multipart 嵌套深度硬上限：既用于调用 `mailparse::parse_mail` 前的线性无递归预扫描
/// （阻断 `mailparse 0.16` 递归解析与 `ParsedMail::drop` 在 2 MiB 线程栈上的栈溢出 abort），
/// 也用于 `collect_parts` 的纵深防御。
pub const MAX_MULTIPART_DEPTH: usize = 64;

/// `Date` 头可信区间（决策 3）：早于 `received_at` 十年或晚于 24 小时即不可信。
const DATE_PAST_TOLERANCE_SECS: u64 = 10 * 365 * 24 * 60 * 60;
pub const DATE_FUTURE_TOLERANCE_SECS: u64 = 24 * 60 * 60;

/// 头部长度上限（字节）。`recipient` 沿用 ADR-0022 的 512，不在此改动。
pub const MAX_ADDRESS_LIST_BYTES: usize = 2048;
pub const MAX_MESSAGE_ID_BYTES: usize = 998;
pub const MAX_REFERENCES_BYTES: usize = 8192;

/// RFC 2369 / 8058 / 6068 `List-Unsubscribe` 单个 URI 字节上限。
pub const MAX_UNSUBSCRIBE_URI_BYTES: usize = 2048;
/// RFC 6068 `mailto:` 允许保留的 `subject` 参数字节上限。
pub const MAX_MAILTO_SUBJECT_BYTES: usize = 256;
/// RFC 6068 `mailto:` 允许保留的 `body` 参数字节上限。
pub const MAX_MAILTO_BODY_BYTES: usize = 1024;

/// RFC 2369 / RFC 8058 / RFC 6068 `List-Unsubscribe` 解析结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnsubscribeMeta {
    pub https_url: String,
    pub mailto_uri: String,
    pub one_click: bool,
}

impl UnsubscribeMeta {
    pub fn is_empty(&self) -> bool {
        self.https_url.is_empty() && self.mailto_uri.is_empty()
    }
}

const MAILTO_ADDR_ENCODE_SET: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC
        .remove(b'@')
        .remove(b'.')
        .remove(b'-')
        .remove(b'_')
        .remove(b'+');

const MAILTO_PARAM_ENCODE_SET: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'.')
        .remove(b'_')
        .remove(b'~');

/// 线性零正则解析 RFC 2369 `List-Unsubscribe` 与 RFC 8058 `List-Unsubscribe-Post` 头部。
///
/// 安全约束：
/// - 多个 `List-Unsubscribe` 头部时仅采纳首个含合法 URI 的头部，且强制 `one_click = false`；
/// - 仅白名单允许 `https://`（经 [`maild_proxy::ssrf::validate_public_host_syntax`] 阻断内网/本机）
///   与最小安全子集 `mailto:`（仅保留 `subject` ≤ 256B 与 `body` ≤ 1024B，强丢弃 `cc`/`bcc`/`to`/`from`/`in-reply-to`/`X-*`）；
/// - 跳过 RFC 5322 括号注释 `(...)`（含嵌套与反斜杠转义）、逗号及折行空白；拒绝控制字符及超过 2048B 的 URI。
pub fn parse_unsubscribe_headers(headers: &[mailparse::MailHeader<'_>]) -> Option<UnsubscribeMeta> {
    let mut unsub_headers: Vec<&mailparse::MailHeader<'_>> = Vec::new();
    let mut post_headers: Vec<&mailparse::MailHeader<'_>> = Vec::new();
    for header in headers {
        let key = header.get_key_ref();
        if key.eq_ignore_ascii_case("List-Unsubscribe") {
            unsub_headers.push(header);
        } else if key.eq_ignore_ascii_case("List-Unsubscribe-Post") {
            post_headers.push(header);
        }
    }
    if unsub_headers.is_empty() {
        return None;
    }

    let multi_header_ambiguity = unsub_headers.len() > 1;
    let mut chosen: Option<(String, String)> = None;
    for header in &unsub_headers {
        let raw = String::from_utf8_lossy(header.get_value_raw());
        let (https_url, mailto_uri) = parse_single_list_unsubscribe_value(&raw);
        if !https_url.is_empty() || !mailto_uri.is_empty() {
            chosen = Some((https_url, mailto_uri));
            break;
        }
    }
    let (https_url, mailto_uri) = chosen?;

    let one_click = !multi_header_ambiguity
        && !https_url.is_empty()
        && post_headers.len() == 1
        && post_headers.first().is_some_and(|header| {
            let raw = String::from_utf8_lossy(header.get_value_raw());
            is_valid_one_click_post_value(&raw)
        });

    Some(UnsubscribeMeta {
        https_url,
        mailto_uri,
        one_click,
    })
}

fn parse_single_list_unsubscribe_value(raw: &str) -> (String, String) {
    let mut https_url = String::new();
    let mut mailto_uri = String::new();
    for candidate in extract_angle_bracket_uris(raw) {
        let uri = candidate.trim();
        if uri.is_empty()
            || uri.len() > MAX_UNSUBSCRIBE_URI_BYTES
            || uri.chars().any(char::is_control)
        {
            continue;
        }
        if uri
            .get(..8)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("https://"))
        {
            if https_url.is_empty() {
                if let Some(valid) = validate_https_unsubscribe_url(uri) {
                    https_url = valid;
                }
            }
        } else if uri
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mailto:"))
            && mailto_uri.is_empty()
        {
            if let Some(valid) = parse_mailto_unsubscribe_uri(uri) {
                mailto_uri = valid;
            }
        }
    }
    (https_url, mailto_uri)
}

fn extract_angle_bracket_uris(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut comment_depth: usize = 0;
    let mut escaped = false;
    let mut in_angle = false;
    let mut current = String::new();
    let mut overflowed = false;
    let max_buffered = MAX_UNSUBSCRIBE_URI_BYTES.saturating_add(512);

    for ch in raw.chars() {
        if in_angle {
            if ch == '>' {
                in_angle = false;
                if !overflowed {
                    out.push(std::mem::take(&mut current));
                } else {
                    current.clear();
                    overflowed = false;
                }
            } else if ch != '\r' && ch != '\n' && !overflowed {
                if current.len().saturating_add(ch.len_utf8()) <= max_buffered {
                    current.push(ch);
                } else {
                    current.clear();
                    overflowed = true;
                }
            }
            continue;
        }

        if comment_depth > 0 {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '(' {
                comment_depth = comment_depth.saturating_add(1);
            } else if ch == ')' {
                comment_depth -= 1;
            }
            continue;
        }

        if ch == '(' {
            comment_depth = 1;
            escaped = false;
        } else if ch == '<' {
            in_angle = true;
            current.clear();
            overflowed = false;
        }
    }

    out
}

fn validate_https_unsubscribe_url(uri: &str) -> Option<String> {
    if uri.len() > MAX_UNSUBSCRIBE_URI_BYTES || !uri.is_ascii() {
        return None;
    }
    if uri
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'<' | b'>' | b'"' | b'\\'))
    {
        return None;
    }
    let scheme = uri.get(..8)?;
    if !scheme.eq_ignore_ascii_case("https://") {
        return None;
    }
    let rest = uri.get(8..)?;
    let auth_end = rest
        .bytes()
        .position(|b| matches!(b, b'/' | b'?' | b'#'))
        .unwrap_or(rest.len());
    let authority = rest.get(..auth_end)?;
    let suffix = rest.get(auth_end..).unwrap_or("");
    if authority.is_empty() || authority.contains('@') {
        return None;
    }

    let normalized_authority = if authority.starts_with('[') {
        let close = authority.bytes().position(|b| b == b']')?;
        let host_bracketed = authority.get(..=close)?;
        let after_bracket = authority.get(close.saturating_add(1)..)?;
        let normalized_v6 = maild_proxy::ssrf::validate_public_host_syntax(host_bracketed).ok()?;
        if after_bracket.is_empty() {
            format!("[{normalized_v6}]")
        } else {
            let port_str = after_bracket.strip_prefix(':')?;
            let port = parse_valid_port(port_str)?;
            format!("[{normalized_v6}]:{port}")
        }
    } else {
        if authority.contains('[') || authority.contains(']') {
            return None;
        }
        let (host, port_opt) = match authority.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        };
        let normalized_host = maild_proxy::ssrf::validate_public_host_syntax(host).ok()?;
        match port_opt {
            Some(port_str) => {
                let port = parse_valid_port(port_str)?;
                format!("{normalized_host}:{port}")
            }
            None => normalized_host,
        }
    };

    let normalized = format!("https://{normalized_authority}{suffix}");
    if normalized.len() > MAX_UNSUBSCRIBE_URI_BYTES {
        return None;
    }
    Some(normalized)
}

fn parse_valid_port(port_str: &str) -> Option<u16> {
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port: u16 = port_str.parse().ok()?;
    (port > 0).then_some(port)
}

fn parse_mailto_unsubscribe_uri(uri: &str) -> Option<String> {
    if uri.len() > MAX_UNSUBSCRIBE_URI_BYTES {
        return None;
    }
    let scheme = uri.get(..7)?;
    if !scheme.eq_ignore_ascii_case("mailto:") {
        return None;
    }
    let rest = uri.get(7..)?;
    let (raw_addr, raw_query) = match rest.split_once('?') {
        Some((a, q)) => (a, Some(q)),
        None => (rest, None),
    };
    let decoded_addr = percent_encoding::percent_decode_str(raw_addr)
        .decode_utf8()
        .ok()?;
    let addr = decoded_addr.trim();
    maild_client::validate_send_field(maild_client::SendField::To, addr).ok()?;

    let mut subject: Option<String> = None;
    let mut body: Option<String> = None;
    if let Some(query) = raw_query {
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let Some((raw_k, raw_v)) = pair.split_once('=') else {
                continue;
            };
            let Ok(decoded_k) = percent_encoding::percent_decode_str(raw_k).decode_utf8() else {
                continue;
            };
            let key = decoded_k.trim();
            let (slot, max_bytes) = if key.eq_ignore_ascii_case("subject") {
                (&mut subject, MAX_MAILTO_SUBJECT_BYTES)
            } else if key.eq_ignore_ascii_case("body") {
                (&mut body, MAX_MAILTO_BODY_BYTES)
            } else {
                continue;
            };
            if slot.is_some() {
                continue;
            }
            let Ok(decoded_v) = percent_encoding::percent_decode_str(raw_v).decode_utf8() else {
                continue;
            };
            let mut cleaned: String = decoded_v.chars().filter(|ch| !ch.is_control()).collect();
            truncate_utf8_bytes(&mut cleaned, max_bytes);
            if !cleaned.is_empty() {
                *slot = Some(cleaned);
            }
        }
    }

    let mut out = format!(
        "mailto:{}",
        percent_encoding::utf8_percent_encode(addr, MAILTO_ADDR_ENCODE_SET)
    );
    let mut sep = '?';
    if let Some(subj) = subject {
        out.push(sep);
        out.push_str("subject=");
        out.push_str(
            &percent_encoding::utf8_percent_encode(&subj, MAILTO_PARAM_ENCODE_SET).to_string(),
        );
        sep = '&';
    }
    if let Some(b) = body {
        out.push(sep);
        out.push_str("body=");
        out.push_str(
            &percent_encoding::utf8_percent_encode(&b, MAILTO_PARAM_ENCODE_SET).to_string(),
        );
    }
    if out.len() > MAX_UNSUBSCRIBE_URI_BYTES {
        return None;
    }
    Some(out)
}

fn is_valid_one_click_post_value(raw: &str) -> bool {
    let stripped: String = raw.chars().filter(|&ch| ch != '\r' && ch != '\n').collect();
    let main = stripped.split(';').next().unwrap_or("").trim();
    let Some((key, val)) = main.split_once('=') else {
        return false;
    };
    key.trim().eq_ignore_ascii_case("List-Unsubscribe")
        && val.trim().eq_ignore_ascii_case("One-Click")
}

/// 剥离控制字符并按 UTF-8 字符边界截断。头部一律经此函数入库。
pub fn sanitize_header(value: &str, max_bytes: usize) -> String {
    let mut out: String = value.chars().filter(|ch| !ch.is_control()).collect();
    truncate_utf8_bytes(&mut out, max_bytes);
    out
}

/// 就地截断到 `max_bytes` 以内的最大 UTF-8 字符边界；返回是否发生截断。
pub fn truncate_utf8_bytes(value: &mut String, max_bytes: usize) -> bool {
    if value.len() <= max_bytes {
        return false;
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
    true
}

/// 剥离 `Message-ID` 类头部的尖括号。
pub fn strip_angle_brackets(value: &str) -> String {
    value
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>')
        .trim()
        .to_string()
}

/// 列表预览：正文前 [`SNIPPET_CHARS`] 个字符，换行折叠成空格。
pub fn snippet_of(text: &str) -> String {
    let mut out = String::new();
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
        if out.chars().count() >= SNIPPET_CHARS {
            break;
        }
    }
    out
}

/// RFC 822 早于 1971 年不存在。宽松的日期解析器对无法识别的输入会静默返回
/// 纪元附近的值而不是报错（例如非英文的自由文本），因此下界比「非负」更可靠。
pub const EARLIEST_PLAUSIBLE_DATE_SECS: u64 = 31_536_000;
/// 4 位年份上界 `9999-12-31T23:59:59Z`（防毫秒时间戳或伪造远未来年份溢出格式化）。
pub const LATEST_PLAUSIBLE_DATE_SECS: u64 = 253_402_300_799;

/// 解析 `Date` 头。不可解析、早于 [`EARLIEST_PLAUSIBLE_DATE_SECS`] 或晚于
/// [`LATEST_PLAUSIBLE_DATE_SECS`] 的结果一律返回 `None`——把垃圾当成 1970 年或万年后显示比不显示更糟。
pub fn parse_date_header(value: &str) -> Option<u64> {
    if value.trim().is_empty() {
        return None;
    }
    mailparse::dateparse(value)
        .ok()
        .and_then(|secs| u64::try_from(secs).ok())
        .filter(|secs| (EARLIEST_PLAUSIBLE_DATE_SECS..=LATEST_PLAUSIBLE_DATE_SECS).contains(secs))
}

/// 校验服务端到达时间（如 IMAP `INTERNALDATE` 或 provider `received_at`）：
/// 落在 `[EARLIEST_PLAUSIBLE_DATE_SECS, now_unix + 24h]` 内时采用，否则回退 `now_unix`。
pub fn sanitize_arrival_secs(candidate: u64, now_unix: u64) -> u64 {
    if candidate >= EARLIEST_PLAUSIBLE_DATE_SECS
        && candidate <= now_unix.saturating_add(DATE_FUTURE_TOLERANCE_SECS)
    {
        candidate
    } else {
        now_unix
    }
}

/// 排序键（决策 3）：可信的 `date_at`，否则回退投递观测时间。
///
/// 「可信」不等于「解析成功」：伪造远未来的 `Date` 是常见垃圾邮件手法，会永久
/// 占据列表顶部。`date_at` 本身原样保留——显示发信人声称的时间是诚实的，
/// 让它决定排序不是。
pub fn sort_key(date_at: Option<u64>, received_at: u64) -> u64 {
    match date_at {
        Some(date) if date <= received_at.saturating_add(DATE_FUTURE_TOLERANCE_SECS)
            && date >= received_at.saturating_sub(DATE_PAST_TOLERANCE_SECS) => date,
        _ => received_at,
    }
}

/// 从 MIME 树抽出的正文与附件。
#[derive(Debug, Default)]
pub struct MessageParts {
    pub text: String,
    pub html: String,
    pub attachments: Vec<MailAttachment>,
}

/// 在调用 `mailparse::parse_mail(raw)` 之前执行线性、零递归的 multipart 嵌套深度预扫描。
///
/// `mailparse 0.16` 的 `parse_mail_recursive` 与 `ParsedMail::drop` 均无深度上限，
/// 面对数千层嵌套 multipart 报文会在后台线程 2 MiB 默认栈上触发不可捕获的栈溢出 abort。
/// 本函数用显式堆栈复刻 `mailparse` 的 boundary 递归判定：一旦检测到嵌套层数超过
/// `max_depth`，立即返回 `true`，由调用方绕过 `parse_mail` 走安全降级路径。
pub fn exceeds_multipart_depth_limit(raw: &[u8], max_depth: usize) -> bool {
    let mut stack: Vec<(&[u8], usize)> = vec![(raw, 0)];
    while let Some((part, depth)) = stack.pop() {
        let Ok((headers, ix_body)) = mailparse::parse_headers(part) else {
            continue;
        };
        let Some(ct_header) = headers.get_first_value("Content-Type") else {
            continue;
        };
        let ctype = mailparse::parse_content_type(&ct_header);
        if !ctype.mimetype.starts_with("multipart/") || part.len() <= ix_body {
            continue;
        }
        let Some(boundary_param) = ctype.params.get("boundary") else {
            continue;
        };
        let mut boundary = Vec::with_capacity(2 + boundary_param.len());
        boundary.extend_from_slice(b"--");
        boundary.extend_from_slice(boundary_param.as_bytes());

        let Some(ix_boundary_start) = find_line_prefix(part, ix_body, &boundary) else {
            continue;
        };
        let mut ix_boundary_end = ix_boundary_start.saturating_add(boundary.len());
        while let Some(ix_nl) = find_byte_from(part, ix_boundary_end, b'\n') {
            if depth >= max_depth {
                return true;
            }
            let ix_part_start = ix_nl.saturating_add(1);
            let ix_part_boundary_start = find_line_prefix(part, ix_part_start, &boundary);
            let ix_part_end = ix_part_boundary_start
                .map(|ix| strip_trailing_crlf(part, ix_part_start, ix))
                .unwrap_or(part.len());
            if let Some(subpart) = part.get(ix_part_start..ix_part_end) {
                stack.push((subpart, depth.saturating_add(1)));
            }
            ix_boundary_end = ix_part_boundary_start
                .map(|ix| ix.saturating_add(boundary.len()))
                .unwrap_or(part.len());
            if ix_boundary_end.saturating_add(2) > part.len()
                || (part.get(ix_boundary_end) == Some(&b'-')
                    && part.get(ix_boundary_end.saturating_add(1)) == Some(&b'-'))
            {
                break;
            }
        }
    }
    false
}

fn find_byte_from(haystack: &[u8], from: usize, needle: u8) -> Option<usize> {
    let tail = haystack.get(from..)?;
    tail.iter()
        .position(|&byte| byte == needle)
        .map(|offset| from.saturating_add(offset))
}

fn find_line_prefix(haystack: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || from > haystack.len() {
        return None;
    }
    let mut pos = from;
    loop {
        if haystack
            .get(pos..)
            .is_some_and(|tail| tail.starts_with(needle))
        {
            return Some(pos);
        }
        let nl = find_byte_from(haystack, pos, b'\n')?;
        pos = nl.saturating_add(1);
        if pos > haystack.len() {
            return None;
        }
    }
}

fn strip_trailing_crlf(raw: &[u8], start: usize, mut end: usize) -> usize {
    if end > start && raw.get(end.saturating_sub(1)) == Some(&b'\n') {
        end = end.saturating_sub(1);
        if end > start && raw.get(end.saturating_sub(1)) == Some(&b'\r') {
            end = end.saturating_sub(1);
        }
    }
    end
}

/// 深度优先遍历 MIME 树，分离正文候选与附件。
///
/// `part_index` 对每个访问到的节点递增（含容器节点），因此在 `(account, uid)`
/// 内稳定，可作为附件的自然键。
pub fn collect_parts(mail: &ParsedMail) -> MessageParts {
    let mut parts = MessageParts::default();
    let mut texts: Vec<String> = Vec::new();
    let mut htmls: Vec<String> = Vec::new();
    let mut index: u32 = 0;
    let mut inlined_total: usize = 0;
    walk(
        mail,
        0,
        &mut index,
        &mut texts,
        &mut htmls,
        &mut parts.attachments,
        &mut inlined_total,
    );
    parts.text = texts.join("\n");
    parts.html = htmls.join("\n");
    parts
}

fn walk(
    node: &ParsedMail,
    depth: usize,
    index: &mut u32,
    texts: &mut Vec<String>,
    htmls: &mut Vec<String>,
    attachments: &mut Vec<MailAttachment>,
    inlined_total: &mut usize,
) {
    let part_index = *index;
    *index = index.saturating_add(1);

    if !node.subparts.is_empty() {
        if depth >= MAX_MULTIPART_DEPTH {
            return;
        }
        for sub in &node.subparts {
            walk(
                sub,
                depth.saturating_add(1),
                index,
                texts,
                htmls,
                attachments,
                inlined_total,
            );
        }
        return;
    }

    let disposition = node.get_content_disposition();
    let filename = disposition
        .params
        .get("filename")
        .or_else(|| node.ctype.params.get("name"))
        .map(|name| sanitize_header(name, 255))
        .unwrap_or_default();
    let content_id = node
        .get_headers()
        .get_first_value("Content-ID")
        .map(|value| sanitize_header(&strip_angle_brackets(&value), MAX_MESSAGE_ID_BYTES))
        .unwrap_or_default();
    let is_attachment_disposition = disposition.disposition == DispositionType::Attachment;
    let mime = node.ctype.mimetype.to_ascii_lowercase();
    let is_body_candidate = (mime == "text/plain" || mime == "text/html")
        && !is_attachment_disposition
        && filename.is_empty();

    if is_body_candidate {
        let body = node.get_body().unwrap_or_default();
        let body = body.trim_end().to_string();
        if body.is_empty() {
            return;
        }
        if mime == "text/plain" {
            texts.push(body);
        } else {
            htmls.push(body);
        }
        return;
    }

    let Ok(bytes) = node.get_body_raw() else {
        return;
    };
    let size = bytes.len();
    // 「内联」的判据是**正文引用了它**（有 Content-ID），不是发信方声明了
    // `Content-Disposition: inline`。缺省 disposition 就是 inline，若照它判断，
    // 只带 `name=` 参数的真附件会被误判成内联而不点亮回形针。
    let inline = !is_attachment_disposition && !content_id.is_empty();
    let content = if size <= ATTACHMENT_INLINE_MAX_BYTES
        && inlined_total.saturating_add(size) <= ATTACHMENT_INLINE_TOTAL_MAX_BYTES
    {
        *inlined_total = inlined_total.saturating_add(size);
        Some(bytes)
    } else {
        None
    };
    attachments.push(MailAttachment {
        part_index,
        filename,
        mime_type: sanitize_header(&mime, 255),
        content_id,
        inline,
        size: size as u64,
        stored: content.is_some(),
        content,
    });
}

// —— HTML → 纯文本 ——

/// 元素内容整体丢弃的标签。此前的 `<[^>]*>` 正则只删标签本身，
/// `<style>` / `<script>` 的**内容**会作为正文泄漏进摘要、规则匹配和通知。
const RAW_TEXT_TAGS: &[&str] = &["script", "style", "head", "title", "textarea", "noscript"];

/// 产生换行的块级标签。
const BLOCK_TAGS: &[&str] = &[
    "p", "div", "br", "tr", "li", "h1", "h2", "h3", "h4", "h5", "h6", "blockquote", "table",
    "ul", "ol", "dl", "dd", "dt", "section", "article", "header", "footer", "hr", "pre", "form",
    "figure", "figcaption", "address", "fieldset", "main", "nav", "aside",
];

/// 产生空格的单元格标签。
const CELL_TAGS: &[&str] = &["td", "th"];

/// HTML → 纯文本。单遍字节扫描，正确处理注释、CDATA、属性值内的 `>`
/// 与 raw-text 元素。
pub fn html_to_text(html: &str) -> String {
    let bytes = html.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len / 2);
    let mut cursor = 0usize;
    let mut text_start = 0usize;
    // 记忆化「至文末已不存在对应闭标签」的 raw-text 标签，消除大量未闭合 `<style>`/`<script>`
    // 触发的 O(K * N) 退化。
    let mut unclosed_raw_tags = [false; RAW_TEXT_TAGS.len()];

    while let Some(&byte) = bytes.get(cursor) {
        if byte != b'<' {
            cursor = cursor.saturating_add(1);
            continue;
        }
        if let Some(chunk) = html.get(text_start..cursor) {
            push_decoded(&mut out, chunk);
        }

        let after = cursor.saturating_add(1);
        let tail = bytes.get(after..).unwrap_or_default();
        if tail.starts_with(b"!--") {
            cursor = find_from(bytes, after.saturating_add(3), b"-->")
                .map(|position| position.saturating_add(3))
                .unwrap_or(len);
        } else if tail.starts_with(b"![CDATA[") {
            cursor = find_from(bytes, after.saturating_add(8), b"]]>")
                .map(|position| position.saturating_add(3))
                .unwrap_or(len);
        } else if matches!(bytes.get(after), Some(b'!') | Some(b'?')) {
            cursor = scan_tag_end(bytes, after);
        } else {
            let closing = bytes.get(after) == Some(&b'/');
            let name_start = after.saturating_add(usize::from(closing));
            let mut name_end = name_start;
            while bytes
                .get(name_end)
                .is_some_and(u8::is_ascii_alphanumeric)
            {
                name_end = name_end.saturating_add(1);
            }
            if name_end == name_start {
                // 不是标签起始，`<` 是普通字符。
                out.push('<');
                cursor = after;
                text_start = cursor;
                continue;
            }
            let name = html
                .get(name_start..name_end)
                .unwrap_or_default()
                .to_ascii_lowercase();
            let tag_end = scan_tag_end(bytes, name_end);
            cursor = tag_end;
            if !closing {
                if let Some(raw_idx) = RAW_TEXT_TAGS.iter().position(|tag| *tag == name.as_str()) {
                    // 找不到匹配的闭标签时**不跳过**：宁可多一点噪音，
                    // 也不要因为一个畸形 `<head>` 丢掉整封正文。
                    let already_unclosed = unclosed_raw_tags.get(raw_idx).copied().unwrap_or(false);
                    if !already_unclosed {
                        if let Some(end) = skip_raw_text(bytes, tag_end, &name) {
                            cursor = end;
                        } else if let Some(slot) = unclosed_raw_tags.get_mut(raw_idx) {
                            *slot = true;
                        }
                    }
                } else if BLOCK_TAGS.contains(&name.as_str()) {
                    out.push('\n');
                } else if CELL_TAGS.contains(&name.as_str()) {
                    out.push(' ');
                }
            } else if BLOCK_TAGS.contains(&name.as_str()) {
                out.push('\n');
            } else if CELL_TAGS.contains(&name.as_str()) {
                out.push(' ');
            }
        }
        text_start = cursor;
    }
    if let Some(chunk) = html.get(text_start.min(len)..) {
        push_decoded(&mut out, chunk);
    }
    normalize_text(&out)
}

/// 从 `from` 起扫描到标签结束的 `>`（跳过引号内的 `>`），返回其后一位。
fn scan_tag_end(bytes: &[u8], from: usize) -> usize {
    let mut cursor = from;
    let mut quote = 0u8;
    while let Some(&byte) = bytes.get(cursor) {
        if quote != 0 {
            if byte == quote {
                quote = 0;
            }
        } else if byte == b'"' || byte == b'\'' {
            quote = byte;
        } else if byte == b'>' {
            return cursor.saturating_add(1);
        }
        cursor = cursor.saturating_add(1);
    }
    bytes.len()
}

/// 跳到 `</name ...>` 之后；找不到返回 `None`。
fn skip_raw_text(bytes: &[u8], from: usize, name: &str) -> Option<usize> {
    let name_bytes = name.as_bytes();
    let needle_len = 2usize.saturating_add(name_bytes.len());
    let mut cursor = from;
    while let Some(pos) = find_byte_from(bytes, cursor, b'<') {
        let after_lt = pos.saturating_add(1);
        if bytes.get(after_lt) == Some(&b'/') {
            let name_start = after_lt.saturating_add(1);
            let name_end = name_start.saturating_add(name_bytes.len());
            if bytes
                .get(name_start..name_end)
                .is_some_and(|slice| slice.eq_ignore_ascii_case(name_bytes))
            {
                let next = bytes.get(name_end);
                if !matches!(next, Some(byte) if byte.is_ascii_alphanumeric()) {
                    return Some(scan_tag_end(bytes, pos.saturating_add(needle_len)));
                }
            }
        }
        cursor = after_lt;
    }
    None
}

fn find_from(bytes: &[u8], from: usize, needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(from.min(bytes.len()));
    }
    let tail = bytes.get(from..)?;
    tail.windows(needle.len())
        .position(|window| window == needle)
        .map(|position| from.saturating_add(position))
}

const NAMED_ENTITIES: &[(&str, &str)] = &[
    ("amp", "&"),
    ("lt", "<"),
    ("gt", ">"),
    ("quot", "\""),
    ("apos", "'"),
    // 不断行空格解码成普通空格，否则后续空白折叠对它无效。
    ("nbsp", " "),
    ("ensp", " "),
    ("emsp", " "),
    ("thinsp", " "),
    ("shy", ""),
    ("zwnj", ""),
    ("mdash", "—"),
    ("ndash", "–"),
    ("hellip", "…"),
    ("copy", "©"),
    ("reg", "®"),
    ("trade", "™"),
    ("laquo", "«"),
    ("raquo", "»"),
    ("ldquo", "“"),
    ("rdquo", "”"),
    ("lsquo", "‘"),
    ("rsquo", "’"),
    ("bull", "•"),
    ("middot", "·"),
];

/// 解码实体后追加。未知实体原样保留。
fn push_decoded(out: &mut String, text: &str) {
    if text.is_empty() {
        return;
    }
    let mut rest = text;
    while let Some((before, after_amp)) = rest.split_once('&') {
        out.push_str(before);
        // 最多向前看 11 字节（含 `&` 共 12 字节）寻找 ASCII `;`，避免跨 UTF-8 字符边界切片。
        let has_semi = after_amp
            .as_bytes()
            .iter()
            .take(11)
            .any(|&byte| byte == b';');
        if !has_semi {
            out.push('&');
            rest = after_amp;
            continue;
        }
        let Some((entity, remaining)) = after_amp.split_once(';') else {
            out.push('&');
            rest = after_amp;
            continue;
        };
        match decode_entity(entity) {
            Some(decoded) => {
                out.push_str(&decoded);
                rest = remaining;
            }
            None => {
                out.push('&');
                rest = after_amp;
            }
        }
    }
    out.push_str(rest);
}

fn decode_entity(entity: &str) -> Option<String> {
    if entity.is_empty() {
        return None;
    }
    if let Some(digits) = entity.strip_prefix('#') {
        let code = match digits.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => digits.parse::<u32>().ok()?,
        };
        let ch = char::from_u32(code)?;
        // `&#0;` 之类会把控制字符（NUL 尤甚）送进正文文本和 SQLite TEXT 列。
        if ch.is_control() {
            return Some(String::new());
        }
        return Some(if ch == '\u{a0}' { ' '.to_string() } else { ch.to_string() });
    }
    let lowered = entity.to_ascii_lowercase();
    NAMED_ENTITIES
        .iter()
        .find(|(name, _)| *name == lowered)
        .map(|(_, value)| (*value).to_string())
}

/// 折叠空白：行内空白成单空格，行首行尾去空格，最多保留一个空行。
fn normalize_text(raw: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in raw.split('\n') {
        let mut collapsed = String::with_capacity(line.len());
        let mut pending_space = false;
        for ch in line.chars() {
            if ch.is_whitespace() {
                pending_space = !collapsed.is_empty();
                continue;
            }
            if pending_space {
                collapsed.push(' ');
                pending_space = false;
            }
            collapsed.push(ch);
        }
        if collapsed.is_empty() && lines.last().is_some_and(|last| last.is_empty()) {
            continue;
        }
        lines.push(collapsed);
    }
    while lines.first().is_some_and(|line| line.is_empty()) {
        lines.remove(0);
    }
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_date_header_bounds_to_four_digit_years_and_sanitizes_arrival() {
        assert_eq!(
            parse_date_header("Fri, 31 Dec 9999 23:59:59 +0000"),
            Some(LATEST_PLAUSIBLE_DATE_SECS)
        );
        assert_eq!(
            parse_date_header("Sat, 01 Jan 10000 00:00:00 +0000"),
            None
        );
        assert_eq!(parse_date_header("Thu, 01 Jan 1970 00:00:00 +0000"), None);

        let now = 1_795_000_000_u64;
        assert_eq!(sanitize_arrival_secs(1_273_912_200, now), 1_273_912_200);
        assert_eq!(
            sanitize_arrival_secs(now + DATE_FUTURE_TOLERANCE_SECS, now),
            now + DATE_FUTURE_TOLERANCE_SECS
        );
        assert_eq!(
            sanitize_arrival_secs(now + DATE_FUTURE_TOLERANCE_SECS + 1, now),
            now
        );
        assert_eq!(sanitize_arrival_secs(0, now), now);
    }

    fn build_nested_multipart(levels: usize) -> Vec<u8> {
        let mut raw = Vec::with_capacity(levels * 64 + 128);
        raw.extend_from_slice(b"From: attacker@example.test\r\n");
        raw.extend_from_slice(b"To: victim@example.test\r\n");
        raw.extend_from_slice(b"Subject: Deep Nested Multipart\r\n");
        for i in 0..levels {
            raw.extend_from_slice(
                format!("Content-Type: multipart/mixed; boundary=b{i}\r\n\r\n--b{i}\r\n").as_bytes(),
            );
        }
        raw.extend_from_slice(b"Content-Type: text/plain\r\n\r\nLeaf payload\r\n");
        for i in (0..levels).rev() {
            raw.extend_from_slice(format!("--b{i}--\r\n").as_bytes());
        }
        raw
    }

    #[test]
    fn prescan_detects_10000_level_nested_multipart_on_2mib_stack_without_overflow() {
        let raw = build_nested_multipart(10_000);
        // 在与后台 Agent 线程一致的 2 MiB 栈上运行，验证绝不发生栈溢出 abort。
        let handle = std::thread::Builder::new()
            .stack_size(2 * 1024 * 1024)
            .spawn(move || {
                assert!(exceeds_multipart_depth_limit(&raw, MAX_MULTIPART_DEPTH));
                let msg = crate::receive::parse_message_at("acc", "42", &raw, 1_700_000_000);
                assert_eq!(msg.sender, "attacker@example.test");
                assert_eq!(msg.subject, "Deep Nested Multipart");
                assert!(msg.body_html.is_empty());
                assert!(
                    !msg.has_attachments,
                    "纯文本叶子的深度超限降级报文不得误标 has_attachments=true"
                );
                assert_eq!(msg.attachments.len(), 1);
                assert_eq!(
                    msg.attachments.first().map(|a| a.filename.as_str()),
                    Some("message.eml")
                );
            })
            .unwrap();
        handle.join().unwrap();

        // 正常浅层 multipart（<= 64 层）正常放行，不被误判。
        let shallow = build_nested_multipart(5);
        assert!(!exceeds_multipart_depth_limit(&shallow, MAX_MULTIPART_DEPTH));
    }

    #[test]
    fn html_to_text_adversarial_256kib_unclosed_raw_tags_completes_linearly() {
        let pattern = "<style><script><head><title><textarea><noscript>";
        let repeats = (256 * 1024) / pattern.len();
        let mut html = String::with_capacity(256 * 1024 + 64);
        for _ in 0..repeats {
            html.push_str(pattern);
        }
        html.push_str("<p>visible tail &amp; 世界</p>");

        let start = std::time::Instant::now();
        let text = html_to_text(&html);
        let elapsed = start.elapsed();

        assert!(text.contains("visible tail & 世界"), "got: {text}");
        // 记忆化后严格线性 O(N)；即使在 debug 构建下也应在毫秒级完成。
        assert!(
            elapsed < std::time::Duration::from_millis(250),
            "unclosed raw-text tags took too long: {elapsed:?}"
        );
    }

    #[test]
    fn push_decoded_handles_multibyte_utf8_across_12_byte_boundary() {
        for pad in 0..=16 {
            let prefix = "a".repeat(pad);
            let sample = format!("{prefix}&你好世界🌍测试&amp;ok");
            let mut out = String::new();
            push_decoded(&mut out, &sample);
            assert_eq!(out, format!("{prefix}&你好世界🌍测试&ok"));
        }
    }

    fn parse_unsub(raw_headers: &str) -> Option<UnsubscribeMeta> {
        let full = format!("{raw_headers}\r\nbody");
        let (headers, _) = mailparse::parse_headers(full.as_bytes()).unwrap();
        parse_unsubscribe_headers(&headers)
    }

    #[test]
    fn unsubscribe_parses_folded_multi_uri_and_one_click_case_insensitively() {
        let meta = parse_unsub(
            "List-Unsubscribe: <mailto:unsub+42@example.com?subject=Stop%20Now&body=Bye>,\r\n \
             <HTTPS://Unsub.Example.COM:8443/u?token=AbC123>\r\n\
             List-Unsubscribe-Post: list-unsubscribe = one-click ; charset=utf-8\r\n",
        )
        .expect("should parse both https and mailto");
        assert_eq!(
            meta,
            UnsubscribeMeta {
                https_url: "https://unsub.example.com:8443/u?token=AbC123".into(),
                mailto_uri: "mailto:unsub+42@example.com?subject=Stop%20Now&body=Bye".into(),
                one_click: true,
            }
        );

        // Folded inside `<...>` with CRLF and surrounding spaces.
        let folded_inside = parse_unsub(
            "List-Unsubscribe: <\r\n https://mail.example.org/unsub/abc\r\n >\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
        )
        .expect("folded inside angle brackets");
        assert_eq!(folded_inside.https_url, "https://mail.example.org/unsub/abc");
        assert!(folded_inside.one_click);
    }

    #[test]
    fn unsubscribe_skips_nested_rfc5322_comments_and_escaped_parens() {
        let meta = parse_unsub(
            "List-Unsubscribe: (outer (nested \\) <https://evil.example.com/decoy>) comment) \
             <https://real.example.com/unsub>, (trailing <mailto:fake@evil.example.com>) \
             <mailto:real@example.com>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
        )
        .expect("should skip comments and extract real URIs");
        assert_eq!(meta.https_url, "https://real.example.com/unsub");
        assert_eq!(meta.mailto_uri, "mailto:real@example.com");
        assert!(meta.one_click);
    }

    #[test]
    fn unsubscribe_rejects_disallowed_schemes_private_hosts_and_userinfo() {
        let rejected = [
            "List-Unsubscribe: <http://example.com/unsub>\r\n",
            "List-Unsubscribe: <javascript:alert(1)>\r\n",
            "List-Unsubscribe: <file:///etc/passwd>\r\n",
            "List-Unsubscribe: <data:text/html,hi>\r\n",
            "List-Unsubscribe: <ftp://example.com/unsub>\r\n",
            "List-Unsubscribe: <https://user:pass@example.com/unsub>\r\n",
            "List-Unsubscribe: <https://example.com@127.0.0.1/unsub>\r\n",
            "List-Unsubscribe: <https:///missing-host>\r\n",
            "List-Unsubscribe: <https://localhost/unsub>\r\n",
            "List-Unsubscribe: <https://sub.localhost/unsub>\r\n",
            "List-Unsubscribe: <https://127.0.0.1/unsub>\r\n",
            "List-Unsubscribe: <https://10.0.0.1/unsub>\r\n",
            "List-Unsubscribe: <https://192.168.1.5/unsub>\r\n",
            "List-Unsubscribe: <https://169.254.169.254/latest/meta-data>\r\n",
            "List-Unsubscribe: <https://[::1]/unsub>\r\n",
            "List-Unsubscribe: <https://[fe80::1]/unsub>\r\n",
            "List-Unsubscribe: <https://printer.local/unsub>\r\n",
            "List-Unsubscribe: <https://svc.internal/unsub>\r\n",
            "List-Unsubscribe: <https://intranet/unsub>\r\n",
            "List-Unsubscribe: <https://127.1/unsub>\r\n",
            "List-Unsubscribe: <https://example.com:0/unsub>\r\n",
            "List-Unsubscribe: <https://example.com:99999/unsub>\r\n",
            "List-Unsubscribe: <https://evil.com\\@example.com/unsub>\r\n",
            "List-Unsubscribe: <https://example.com/un\x07sub>\r\n",
        ];
        for raw in rejected {
            assert_eq!(parse_unsub(raw), None, "must reject: {raw:?}");
        }

        // Public IPv6 literal & public IPv4 literal are accepted; first valid https wins.
        let ipv6 = parse_unsub(
            "List-Unsubscribe: <http://bad.example.com>, <https://127.0.0.1/no>, \
             <https://[2606:4700:4700::1111]:443/u>, <https://second.example.com/u>\r\n",
        )
        .expect("should fall through to first valid public https");
        assert_eq!(ipv6.https_url, "https://[2606:4700:4700::1111]:443/u");
    }

    #[test]
    fn unsubscribe_mailto_drops_injection_params_and_bounds_subject_body() {
        let long_subject = "s".repeat(300);
        let long_body = "b".repeat(1200);
        let raw = format!(
            "List-Unsubscribe: <mailto:list%40example.com?\
             cc=evil1@attacker.test&\
             bcc=evil2@attacker.test&\
             to=evil3@attacker.test&\
             from=evil4@attacker.test&\
             in-reply-to=%3Cid@x%3E&\
             X-Evil=1&\
             subject=Hi%0D%0ABcc:%20bad+{long_subject}&\
             body=Line1%0D%0ALine2+{long_body}>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"
        );
        let meta = parse_unsub(&raw).expect("valid mailto");
        assert!(meta.https_url.is_empty());
        assert!(!meta.one_click, "one_click must be false without https_url");
        assert!(meta.mailto_uri.starts_with("mailto:list@example.com?subject="));
        assert!(!meta.mailto_uri.contains("cc="));
        assert!(!meta.mailto_uri.contains("bcc="));
        assert!(!meta.mailto_uri.contains("to="));
        assert!(!meta.mailto_uri.contains("from="));
        assert!(!meta.mailto_uri.contains("in-reply-to"));
        assert!(!meta.mailto_uri.contains("X-Evil"));
        assert!(!meta.mailto_uri.contains("%0D"));
        assert!(!meta.mailto_uri.contains("%0A"));

        // Verify decoded subject/body lengths respect 256B / 1024B caps.
        let query = meta.mailto_uri.split_once('?').unwrap().1;
        let mut decoded_subj = String::new();
        let mut decoded_body = String::new();
        for pair in query.split('&') {
            let (k, v) = pair.split_once('=').unwrap();
            let dv = percent_encoding::percent_decode_str(v)
                .decode_utf8()
                .unwrap()
                .into_owned();
            if k == "subject" {
                decoded_subj = dv;
            } else if k == "body" {
                decoded_body = dv;
            } else {
                panic!("unexpected param: {k}");
            }
        }
        assert_eq!(decoded_subj.len(), MAX_MAILTO_SUBJECT_BYTES);
        assert_eq!(decoded_body.len(), MAX_MAILTO_BODY_BYTES);
        assert!(!decoded_subj.chars().any(char::is_control));
        assert!(!decoded_body.chars().any(char::is_control));

        // Invalid / multi-recipient mailto rejected.
        assert_eq!(
            parse_unsub("List-Unsubscribe: <mailto:a@example.com,b@example.com>\r\n"),
            None
        );
        assert_eq!(parse_unsub("List-Unsubscribe: <mailto:not-an-email>\r\n"), None);
    }

    #[test]
    fn unsubscribe_multiple_headers_take_first_valid_and_disable_one_click() {
        let meta = parse_unsub(
            "List-Unsubscribe: <https://first.example.com/unsub>\r\n\
             List-Unsubscribe: <https://second.example.com/unsub>, <mailto:two@example.com>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n",
        )
        .expect("should keep first valid header");
        assert_eq!(meta.https_url, "https://first.example.com/unsub");
        assert!(
            meta.mailto_uri.is_empty(),
            "must not merge URIs from second header"
        );
        assert!(
            !meta.one_click,
            "multiple List-Unsubscribe headers must force one_click = false"
        );
    }

    #[test]
    fn unsubscribe_skips_overlong_uri_beyond_2048_bytes() {
        let overlong = format!("https://example.com/{}", "a".repeat(MAX_UNSUBSCRIBE_URI_BYTES));
        let raw = format!(
            "List-Unsubscribe: <{overlong}>, <https://ok.example.com/unsub>\r\n\
             List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"
        );
        let meta = parse_unsub(&raw).expect("overlong URI skipped, valid fallback kept");
        assert_eq!(meta.https_url, "https://ok.example.com/unsub");
        assert!(meta.one_click);

        let only_overlong = format!("List-Unsubscribe: <{overlong}>\r\n");
        assert_eq!(parse_unsub(&only_overlong), None);
    }
}
