//! xAI `/v1/responses` の SSE を逐次読み、進捗メッセージと最終回答を組み立てる。

use serde_json::Value;

use super::grok::{extract_answer_field, parse_responses_answer};

/// 推論サマリを 1 行にするときの上限(文字数)
const SUMMARY_MAX_CHARS: usize = 80;

/// SSE のバイト列をイベント境界で切り、`data:` ペイロードを返す。
/// チャンクが行や UTF-8 の途中で切れても、次のチャンクとつなげる
#[derive(Default)]
pub struct SseBuffer {
    buf: Vec<u8>,
}

impl SseBuffer {
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// 届いたバイトを足し、完成した `data:` ペイロードを返す
    pub fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        self.drain_events(false)
    }

    /// ストリーム終端。末尾に空行が無くても残りを 1 イベントとして読む
    pub fn finish(&mut self) -> Vec<String> {
        self.drain_events(true)
    }

    fn drain_events(&mut self, flush_tail: bool) -> Vec<String> {
        let mut events = Vec::new();
        loop {
            if let Some((end, sep_len)) = find_event_separator(&self.buf) {
                let raw: Vec<u8> = self.buf.drain(..end).collect();
                self.buf.drain(..sep_len);
                if let Some(data) = data_payload(&raw) {
                    events.push(data);
                }
                continue;
            }
            break;
        }
        if flush_tail && !self.buf.is_empty() {
            let raw = std::mem::take(&mut self.buf);
            if let Some(data) = data_payload(&raw) {
                events.push(data);
            }
        }
        events
    }
}

/// `\n\n` または `\r\n\r\n` の位置と区切り長
fn find_event_separator(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        if buf[i] == b'\n' && i + 1 < buf.len() && buf[i + 1] == b'\n' {
            return Some((i, 2));
        }
        if buf[i] == b'\r'
            && i + 3 < buf.len()
            && buf[i + 1] == b'\n'
            && buf[i + 2] == b'\r'
            && buf[i + 3] == b'\n'
        {
            return Some((i, 4));
        }
        i += 1;
    }
    None
}

/// SSE ブロックから `data:` 行を取り出す。複数行は `\n` でつなぐ
fn data_payload(raw: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(raw);
    let mut parts: Vec<&str> = Vec::new();
    for line in text.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(rest) = line.strip_prefix("data:") {
            parts.push(rest.strip_prefix(' ').unwrap_or(rest));
        }
    }
    if parts.is_empty() {
        return None;
    }
    let joined = parts.join("\n");
    let trimmed = joined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// URL からホスト名を取る。先頭の `www.` は落とす
pub fn host_from_url(url: &str) -> Option<String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let rest = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let rest = rest.rsplit('@').next().unwrap_or(rest);
    let host = if rest.starts_with('[') {
        rest.split(']')
            .next()
            .unwrap_or(rest)
            .trim_start_matches('[')
    } else {
        rest.split(':').next().unwrap_or(rest)
    };
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    let host = host
        .strip_prefix("www.")
        .or_else(|| host.strip_prefix("WWW."))
        .unwrap_or(host);
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// 推論サマリを 1 行の進捗文にする。長いときは先頭ではなく最新の文・末尾を出す
pub fn format_reasoning_progress(summary: &str) -> Option<String> {
    let collapsed = collapse_ws(summary);
    if collapsed.is_empty() {
        return None;
    }
    let latest = latest_summary_segment(&collapsed);
    Some(format!(
        "💭 {}",
        truncate_latest_chars(&latest, SUMMARY_MAX_CHARS)
    ))
}

fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// 句点などで区切った最後の文。区切りが無ければ全体
fn latest_summary_segment(text: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    let mut start = 0;
    for (i, c) in text.char_indices() {
        if matches!(c, '。' | '．' | '.' | '!' | '?' | '！' | '？') {
            let end = i + c.len_utf8();
            let piece = text[start..end].trim();
            if !piece.is_empty() {
                parts.push(piece);
            }
            start = end;
        }
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts.last().copied().unwrap_or(text).trim().to_string()
}

/// 長い文は先頭を捨て、最新側を残す
fn truncate_latest_chars(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let skip = count - keep;
    let mut out = String::from("…");
    out.extend(text.chars().skip(skip));
    out
}

fn truncate_log_chars(text: &str, max_chars: usize) -> String {
    let collapsed = collapse_ws(text);
    let count = collapsed.chars().count();
    if count <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push('…');
    out
}

/// 経過秒を `+12.3s` 形式にする
pub fn format_elapsed_secs(elapsed_secs: f64) -> String {
    format!("+{:.1}s", elapsed_secs.max(0.0))
}

/// 文章やコードの断片、出典の注釈か。1 回の回答で数百件来るのでログには残さない
/// (まとまった内容は、続く `*.done` のイベントで残る)
pub fn is_fragment_event(event: &Value) -> bool {
    event
        .get("type")
        .and_then(|v| v.as_str())
        .is_some_and(|t| t.ends_with(".delta") || t.ends_with(".annotation.added"))
}

/// SSE 1 件を voxtype.log 向けの短い 1 行にする。巨大 JSON や画像は載せない
pub fn format_sse_log_line(elapsed_secs: f64, event: &Value) -> String {
    let typ = event
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let item = event.get("item").unwrap_or(&Value::Null);
    let item_typ = item_type(item);
    let mut parts = vec![
        format!("[Grok] {}", format_elapsed_secs(elapsed_secs)),
        typ.to_string(),
    ];
    if !item_typ.is_empty() {
        parts.push(item_typ.to_string());
    } else if typ.contains("reasoning") {
        parts.push("reasoning".to_string());
    } else if typ.contains("web_search") {
        parts.push("web_search_call".to_string());
    } else if typ.contains("x_search") {
        parts.push("x_search_call".to_string());
    } else if typ.contains("code_interpreter") || typ.contains("code_execution") {
        parts.push("code_interpreter_call".to_string());
    } else if typ.contains("output_text") || typ.contains("content_part") {
        parts.push("message".to_string());
    }

    if let Some(query) = action_query(item).or_else(|| {
        event
            .get("query")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }) {
        parts.push(format!("query={}", truncate_log_chars(query, 80)));
    }
    if let Some(url) = action_url(item)
        && let Some(host) = host_from_url(url)
    {
        parts.push(format!("host={}", host));
    }
    if let Some(delta) = event.get("delta").and_then(|v| v.as_str())
        && typ.contains("reasoning_summary")
    {
        parts.push(format!("summary={}", truncate_log_chars(delta, 80)));
    }
    if typ == "response.reasoning_summary_part.done"
        && let Some(text) = event.pointer("/part/text").and_then(|v| v.as_str())
    {
        parts.push(format!("summary={}", truncate_log_chars(text, 80)));
    }
    if typ == "response.incomplete" {
        if let Some(reason) = incomplete_reason(event) {
            parts.push(format!("reason={}", reason));
        }
        if let Some(status) = event
            .pointer("/response/status")
            .and_then(|v| v.as_str())
            .or_else(|| event.get("status").and_then(|v| v.as_str()))
        {
            parts.push(format!("status={}", status));
        }
    }
    if typ == "response.failed" || typ == "error" || typ == "response.error" {
        parts.push(truncate_log_chars(&stream_error_message(event), 200));
    }
    parts.join(" ")
}

/// `response.incomplete` の理由。無ければ None
pub fn incomplete_reason(event: &Value) -> Option<String> {
    event
        .pointer("/response/incomplete_details/reason")
        .or_else(|| event.pointer("/incomplete_details/reason"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// completed / incomplete 応答の usage を短い文字列にする
pub fn format_usage(response: &Value) -> Option<String> {
    let usage = response.get("usage")?;
    let input = usage
        .get("input_tokens")
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(|v| v.as_u64());
    let output = usage
        .get("output_tokens")
        .or_else(|| usage.get("completion_tokens"))
        .and_then(|v| v.as_u64());
    let total = usage.get("total_tokens").and_then(|v| v.as_u64());
    if input.is_none() && output.is_none() && total.is_none() {
        return None;
    }
    Some(format!(
        "input={} output={} total={}",
        input
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string()),
        output
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string()),
        total
            .map(|n| n.to_string())
            .unwrap_or_else(|| "-".to_string())
    ))
}

/// 最終回答のログ用プレビュー
pub fn answer_preview(answer: &str) -> String {
    truncate_log_chars(answer, 80)
}

fn item_type(item: &Value) -> &str {
    item.get("type").and_then(|v| v.as_str()).unwrap_or("")
}

fn is_x_search_type(typ: &str) -> bool {
    typ.contains("x_search")
}

fn is_web_search_type(typ: &str) -> bool {
    typ.contains("web_search")
}

fn is_code_type(typ: &str) -> bool {
    typ.contains("code_interpreter") || typ.contains("code_execution")
}

fn is_tool_type(typ: &str) -> bool {
    is_x_search_type(typ)
        || is_web_search_type(typ)
        || is_code_type(typ)
        || typ.contains("custom_tool")
}

fn action_type(item: &Value) -> &str {
    item.pointer("/action/type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
}

fn action_query(item: &Value) -> Option<&str> {
    item.pointer("/action/query")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("query").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn action_url(item: &Value) -> Option<&str> {
    item.pointer("/action/url")
        .and_then(|v| v.as_str())
        .or_else(|| item.get("url").and_then(|v| v.as_str()))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn search_progress(item: &Value, query: &str) -> String {
    if is_x_search_type(item_type(item)) {
        format!("🔍 Xで「{}」を検索中...", query)
    } else {
        format!("🔍 「{}」を検索中...", query)
    }
}

fn fallback_for_tool(typ: &str) -> Option<&'static str> {
    if is_x_search_type(typ) {
        Some("🔍 X検索中...")
    } else if is_web_search_type(typ) {
        Some("🔍 Web検索中...")
    } else if is_code_type(typ) {
        Some("💻 コード実行中...")
    } else {
        None
    }
}

fn fallback_for_event(typ: &str) -> Option<&'static str> {
    if typ.contains("x_search") {
        Some("🔍 X検索中...")
    } else if typ.contains("web_search") {
        Some("🔍 Web検索中...")
    } else if typ.contains("code_interpreter") || typ.contains("code_execution") {
        Some("💻 コード実行中...")
    } else {
        None
    }
}

/// SSE イベントから出す進捗文を組み立てる
#[derive(Default)]
pub struct ProgressTracker {
    summary: String,
    last_message: String,
    /// 💭 / 具体的な検索 / ページ確認 / コード実行 を出した
    has_rich_message: bool,
    answer_started: bool,
}

impl ProgressTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// 1 イベントを見て、新しく出すべき進捗があれば返す
    pub fn on_event(&mut self, event: &Value) -> Option<String> {
        let typ = event.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if typ == "response.reasoning_summary_part.added" {
            // 新しい part は前の要約を置き換える。先頭からの連結はしない
            self.summary.clear();
        }
        if typ == "response.reasoning_summary_text.delta"
            && let Some(delta) = event.get("delta").and_then(|v| v.as_str())
        {
            self.summary.push_str(delta);
            return self.emit_summary();
        }
        if typ == "response.reasoning_summary_part.done"
            && let Some(text) = event.pointer("/part/text").and_then(|v| v.as_str())
        {
            self.summary = text.to_string();
            return self.emit_summary();
        }

        if typ == "response.output_item.added" || typ == "response.output_item.done" {
            let item = event.get("item").unwrap_or(&Value::Null);
            let ityp = item_type(item);
            if ityp == "message" {
                return self.emit_answer_started();
            }
            if let Some(msg) = rich_tool_progress(item) {
                self.has_rich_message = true;
                return self.emit(msg);
            }
            if typ == "response.output_item.added"
                && is_tool_type(ityp)
                && !self.has_rich_message
                && !self.answer_started
                && let Some(fallback) = fallback_for_tool(ityp)
            {
                return self.emit(fallback.to_string());
            }
        }

        if (typ.ends_with(".in_progress") || typ.ends_with(".searching"))
            && !self.has_rich_message
            && !self.answer_started
            && let Some(fallback) = fallback_for_event(typ)
        {
            return self.emit(fallback.to_string());
        }

        if typ == "response.output_text.delta" || typ == "response.content_part.added" {
            return self.emit_answer_started();
        }

        None
    }

    fn emit_summary(&mut self) -> Option<String> {
        let msg = format_reasoning_progress(&self.summary)?;
        self.has_rich_message = true;
        self.emit(msg)
    }

    fn emit_answer_started(&mut self) -> Option<String> {
        if self.answer_started {
            return None;
        }
        self.answer_started = true;
        self.has_rich_message = true;
        self.emit("✍️ 回答を作成中...".to_string())
    }

    fn emit(&mut self, msg: String) -> Option<String> {
        if msg == self.last_message {
            return None;
        }
        self.last_message = msg.clone();
        Some(msg)
    }
}

fn rich_tool_progress(item: &Value) -> Option<String> {
    let ityp = item_type(item);
    if is_code_type(ityp) {
        return Some("💻 コードを実行中...".to_string());
    }
    let atyp = action_type(item);
    if (atyp == "open_page" || (atyp.is_empty() && action_url(item).is_some()))
        && let Some(url) = action_url(item)
        && let Some(host) = host_from_url(url)
    {
        return Some(format!("📄 {} を確認中...", host));
    }
    if (atyp == "search" || atyp.is_empty() || action_query(item).is_some())
        && let Some(query) = action_query(item)
    {
        return Some(search_progress(item, query));
    }
    None
}

/// ストリーム全体から最終回答とエラーを集める
#[derive(Default)]
pub struct StreamAssembler {
    pub completed_response: Option<Value>,
    pub incomplete_response: Option<Value>,
    pub incomplete_reason: Option<String>,
    pub output_text: String,
    pub output_text_done: Option<String>,
    pub failed: Option<String>,
    progress: ProgressTracker,
}

impl StreamAssembler {
    pub fn new() -> Self {
        Self {
            progress: ProgressTracker::new(),
            ..Self::default()
        }
    }

    /// `data:` ペイロードを 1 件処理する。進捗があれば返す
    pub fn push_data(&mut self, data: &str) -> Result<Option<String>, String> {
        if data == "[DONE]" {
            return Ok(None);
        }
        let event: Value = serde_json::from_str(data)
            .map_err(|e| format!("Failed to parse xAI SSE event: {}. Data was: {}", e, data))?;
        let typ = event.get("type").and_then(|v| v.as_str()).unwrap_or("");

        if typ == "response.completed" {
            self.completed_response = event.get("response").cloned().or(Some(event.clone()));
        } else if typ == "response.incomplete" {
            self.incomplete_response = event.get("response").cloned().or(Some(event.clone()));
            self.incomplete_reason = incomplete_reason(&event);
        } else if typ == "response.failed" || typ == "error" || typ == "response.error" {
            self.failed = Some(stream_error_message(&event));
        } else if typ == "response.output_text.delta" {
            if let Some(delta) = event.get("delta").and_then(|v| v.as_str()) {
                self.output_text.push_str(delta);
            }
        } else if typ == "response.output_text.done"
            && let Some(text) = event.get("text").and_then(|v| v.as_str())
        {
            self.output_text_done = Some(text.to_string());
        }

        Ok(self.progress.on_event(&event))
    }

    pub fn response_status(&self) -> &'static str {
        if self.failed.is_some() {
            "failed"
        } else if self.completed_response.is_some() {
            "completed"
        } else if self.incomplete_response.is_some() {
            "incomplete"
        } else {
            "unknown"
        }
    }

    pub fn usage_response(&self) -> Option<&Value> {
        self.completed_response
            .as_ref()
            .or(self.incomplete_response.as_ref())
    }

    pub fn finish(self) -> Result<String, String> {
        if let Some(err) = self.failed {
            return Err(err);
        }
        let accumulated = self
            .output_text_done
            .as_deref()
            .unwrap_or(self.output_text.as_str());
        if let Some(completed) = self.completed_response.as_ref() {
            return extract_stream_answer(Some(completed), accumulated);
        }
        if let Some(incomplete) = self.incomplete_response.as_ref() {
            match extract_stream_answer(Some(incomplete), accumulated) {
                Ok(answer) => return Ok(answer),
                Err(_) => {
                    let reason = self.incomplete_reason.as_deref().unwrap_or("unknown");
                    return Err(format!(
                        "xAI response incomplete ({reason}): no usable answer"
                    ));
                }
            }
        }
        extract_stream_answer(None, accumulated)
    }
}

fn stream_error_message(event: &Value) -> String {
    let candidates = [
        event.pointer("/response/error/message"),
        event.pointer("/error/message"),
        event.get("message"),
        event.pointer("/response/error"),
        event.get("error"),
    ];
    for c in candidates.into_iter().flatten() {
        if let Some(s) = c.as_str()
            && !s.trim().is_empty()
        {
            return format!("xAI stream failed: {}", s.trim());
        }
        if c.is_object() {
            return format!("xAI stream failed: {}", c);
        }
    }
    format!("xAI stream failed: {}", event)
}

fn looks_like_structured_json(text: &str) -> bool {
    let t = text.trim();
    t.starts_with('{')
        || t.contains("\"answer\"")
        || (t.contains("\"context\"") && t.contains("\"citation\""))
}

/// `response.completed` を優先し、だめなら output_text から answer を取る。
/// 構造化 JSON の生テキストは返さない
pub fn extract_stream_answer(
    completed_response: Option<&Value>,
    accumulated_output_text: &str,
) -> Result<String, String> {
    if let Some(resp) = completed_response {
        let raw = resp.to_string();
        if let Ok(answer) = parse_responses_answer(&raw) {
            if let Some(extracted) = extract_answer_field(&answer) {
                return Ok(extracted);
            }
            if !looks_like_structured_json(&answer) {
                return Ok(answer);
            }
        }
        if let Some(text) = resp.get("output_text").and_then(|v| v.as_str())
            && let Some(extracted) = extract_answer_field(text)
        {
            return Ok(extracted);
        }
    }

    let trimmed = accumulated_output_text.trim();
    if trimmed.is_empty() {
        return Err("xAI stream had no content".to_string());
    }
    if let Some(answer) = extract_answer_field(trimmed) {
        return Ok(answer);
    }
    if looks_like_structured_json(trimmed) {
        return Err(
            "xAI stream returned structured JSON without an extractable answer".to_string(),
        );
    }
    Ok(trimmed.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sse(event: &Value) -> String {
        format!("data: {}\n\n", event)
    }

    #[test]
    fn test_sse_buffer_handles_chunk_boundaries() {
        let mut buf = SseBuffer::new();
        assert!(buf.push(b"data: {\"type\":\"response.created\"").is_empty());
        let events = buf.push(b"}\n\ndata: {\"type\":\"response.in_progress\"}\n\n");
        assert_eq!(events.len(), 2);
        assert!(events[0].contains("response.created"));
        assert!(events[1].contains("response.in_progress"));
    }

    #[test]
    fn test_sse_buffer_crlf_and_split_utf8() {
        let payload = "data: {\"delta\":\"天気\"}\r\n\r\n";
        let bytes = payload.as_bytes();
        // 「天」の途中で切る
        let split = payload.find('天').unwrap() + 1;
        let mut buf = SseBuffer::new();
        assert!(buf.push(&bytes[..split]).is_empty());
        let events = buf.push(&bytes[split..]);
        assert_eq!(events, vec!["{\"delta\":\"天気\"}".to_string()]);
    }

    #[test]
    fn test_sse_buffer_finish_without_trailing_blank_line() {
        let mut buf = SseBuffer::new();
        assert!(
            buf.push(b"data: {\"type\":\"response.completed\"}")
                .is_empty()
        );
        let events = buf.finish();
        assert_eq!(
            events,
            vec!["{\"type\":\"response.completed\"}".to_string()]
        );
    }

    #[test]
    fn test_sse_buffer_ignores_event_lines_and_done() {
        let mut buf = SseBuffer::new();
        let events = buf.push(
            b"event: response.created\ndata: {\"type\":\"response.created\"}\n\ndata: [DONE]\n\n",
        );
        assert_eq!(
            events,
            vec![
                "{\"type\":\"response.created\"}".to_string(),
                "[DONE]".to_string()
            ]
        );
    }

    #[test]
    fn test_host_from_url_strips_www_and_path() {
        assert_eq!(
            host_from_url("https://weather.yahoo.co.jp/weather/jp/13/4410.html").as_deref(),
            Some("weather.yahoo.co.jp")
        );
        assert_eq!(
            host_from_url("https://www.example.com/foo").as_deref(),
            Some("example.com")
        );
        assert_eq!(host_from_url("not a url"), Some("not a url".to_string()));
        assert_eq!(host_from_url(""), None);
    }

    #[test]
    fn test_format_reasoning_progress_collapses_and_truncates() {
        assert_eq!(
            format_reasoning_progress("東京の今日の天気を調べ、\n日本語で一言で答える。")
                .as_deref(),
            Some("💭 東京の今日の天気を調べ、 日本語で一言で答える。")
        );
        let long = "あ".repeat(100);
        let formatted = format_reasoning_progress(&long).unwrap();
        assert!(formatted.starts_with("💭 …"));
        assert!(formatted.ends_with('あ'));
        assert_eq!(formatted.chars().count(), 2 + SUMMARY_MAX_CHARS);
    }

    #[test]
    fn test_format_reasoning_progress_prefers_latest_sentence() {
        let text = format!(
            "{}。最新の考えは天気を一言で答えること",
            "最初の長い前置き".repeat(8)
        );
        let formatted = format_reasoning_progress(&text).unwrap();
        assert!(formatted.contains("最新の考えは天気を一言で答えること"));
        assert!(!formatted.contains("最初の長い前置き"));
    }

    fn collect_progress(events: &[Value]) -> Vec<String> {
        let mut tracker = ProgressTracker::new();
        let mut out = Vec::new();
        for event in events {
            if let Some(msg) = tracker.on_event(event) {
                out.push(msg);
            }
        }
        out
    }

    #[test]
    fn test_progress_from_realistic_xai_sse_sequence() {
        let events = vec![
            serde_json::json!({"type": "response.created"}),
            serde_json::json!({"type": "response.reasoning_summary_part.added"}),
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "delta": "東京の今日の天気を調べ、"
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "delta": "日本語で一言で答える。"
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_part.done",
                "part": {"text": "東京の今日の天気を調べ、日本語で一言で答える。"}
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "web_search_call", "status": "in_progress"}
            }),
            serde_json::json!({"type": "response.web_search_call.searching"}),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "web_search_call",
                    "action": {"type": "search", "query": "東京 今日の天気"}
                }
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "web_search_call",
                    "action": {
                        "type": "open_page",
                        "url": "https://weather.yahoo.co.jp/weather/jp/13/4410.html"
                    }
                }
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "message"}
            }),
            serde_json::json!({
                "type": "response.output_text.delta",
                "delta": "{\"answer\":"
            }),
        ];
        let progress = collect_progress(&events);
        assert_eq!(
            progress,
            vec![
                "💭 東京の今日の天気を調べ、".to_string(),
                "💭 東京の今日の天気を調べ、日本語で一言で答える。".to_string(),
                "🔍 「東京 今日の天気」を検索中...".to_string(),
                "📄 weather.yahoo.co.jp を確認中...".to_string(),
                "✍️ 回答を作成中...".to_string(),
            ]
        );
        // 構造化 JSON の途中トークンは進捗に出さない
        assert!(progress.iter().all(|m| !m.contains("\"answer\"")));
    }

    #[test]
    fn test_progress_replaces_reasoning_summary_on_new_part() {
        let events = vec![
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "delta": "最初の考え。"
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_part.done",
                "part": {"text": "最初の考え。"}
            }),
            serde_json::json!({"type": "response.reasoning_summary_part.added"}),
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "delta": "最新の考え。"
            }),
            serde_json::json!({
                "type": "response.reasoning_summary_part.done",
                "part": {"text": "最新の考え。"}
            }),
        ];
        let progress = collect_progress(&events);
        assert_eq!(
            progress,
            vec!["💭 最初の考え。".to_string(), "💭 最新の考え。".to_string()]
        );
        assert!(progress.iter().all(|m| !m.contains("最初の考え。最新")));
    }

    #[test]
    fn test_progress_fallback_only_before_rich_message() {
        let events = vec![
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "web_search_call", "status": "in_progress"}
            }),
            serde_json::json!({"type": "response.web_search_call.searching"}),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "web_search_call",
                    "action": {"type": "search", "query": "東京 天気"}
                }
            }),
        ];
        assert_eq!(
            collect_progress(&events),
            vec![
                "🔍 Web検索中...".to_string(),
                "🔍 「東京 天気」を検索中...".to_string(),
            ]
        );
    }

    #[test]
    fn test_progress_x_search_and_code_execution() {
        let events = vec![
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "x_search_call", "status": "in_progress"}
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {
                    "type": "x_search_call",
                    "action": {"type": "search", "query": "VRChat 最新"}
                }
            }),
            serde_json::json!({
                "type": "response.output_item.added",
                "item": {"type": "code_interpreter_call", "status": "in_progress"}
            }),
            serde_json::json!({
                "type": "response.output_item.done",
                "item": {"type": "code_execution"}
            }),
        ];
        assert_eq!(
            collect_progress(&events),
            vec![
                "🔍 X検索中...".to_string(),
                "🔍 Xで「VRChat 最新」を検索中...".to_string(),
                "💻 コードを実行中...".to_string(),
            ]
        );
    }

    fn structured(answer: &str) -> String {
        serde_json::json!({
            "context": "memo",
            "citation": "https://example.com",
            "answer": answer
        })
        .to_string()
    }

    #[test]
    fn test_extract_stream_answer_prefers_completed_response() {
        let completed = serde_json::json!({
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": structured("晴れ")}]
            }]
        });
        let answer = extract_stream_answer(Some(&completed), &structured("無視される")).unwrap();
        assert_eq!(answer, "晴れ");
    }

    #[test]
    fn test_extract_stream_answer_falls_back_to_output_text_deltas() {
        let answer = extract_stream_answer(None, &structured("曇り")).unwrap();
        assert_eq!(answer, "曇り");
    }

    #[test]
    fn test_extract_stream_answer_does_not_leak_raw_json() {
        let raw = structured("秘密の回答");
        // answer を抜いた JSON は漏らさない
        let leaked = r#"{"context":"memo","citation":"https://example.com"}"#;
        let err = extract_stream_answer(None, leaked).unwrap_err();
        assert!(err.contains("structured JSON"));
        assert!(!err.contains("秘密の回答"));

        let completed = serde_json::json!({
            "output": [{
                "type": "message",
                "content": [{"type": "output_text", "text": raw}]
            }]
        });
        assert_eq!(
            extract_stream_answer(Some(&completed), leaked).unwrap(),
            "秘密の回答"
        );
    }

    #[test]
    fn test_assembler_incomplete_extracts_usable_answer() {
        let mut asm = StreamAssembler::new();
        asm.push_data(
            &serde_json::json!({
                "type": "response.incomplete",
                "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"},
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": structured("途中まで")}]
                    }],
                    "usage": {"input_tokens": 10, "output_tokens": 20, "total_tokens": 30}
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(asm.response_status(), "incomplete");
        assert_eq!(
            format_usage(asm.usage_response().unwrap()).as_deref(),
            Some("input=10 output=20 total=30")
        );
        assert_eq!(asm.finish().unwrap(), "途中まで");
    }

    #[test]
    fn test_assembler_incomplete_without_answer_is_error() {
        let mut asm = StreamAssembler::new();
        asm.push_data(
            &serde_json::json!({
                "type": "response.incomplete",
                "response": {
                    "status": "incomplete",
                    "incomplete_details": {"reason": "max_output_tokens"}
                }
            })
            .to_string(),
        )
        .unwrap();
        let err = asm.finish().unwrap_err();
        assert!(err.contains("incomplete"));
        assert!(err.contains("max_output_tokens"));
    }

    #[test]
    fn test_sse_log_line_includes_elapsed_and_tool_detail() {
        let event = serde_json::json!({
            "type": "response.output_item.done",
            "item": {
                "type": "web_search_call",
                "action": {"type": "search", "query": "東京 今日の天気"}
            }
        });
        let line = format_sse_log_line(12.34, &event);
        assert!(line.starts_with("[Grok] +12.3s "));
        assert!(line.contains("response.output_item.done"));
        assert!(line.contains("web_search_call"));
        assert!(line.contains("query=東京 今日の天気"));
        assert!(!line.contains("base64"));
    }

    #[test]
    fn test_assembler_failed_event() {
        let mut asm = StreamAssembler::new();
        asm.push_data(
            &serde_json::json!({
                "type": "response.failed",
                "response": {"error": {"message": "rate limited"}}
            })
            .to_string(),
        )
        .unwrap();
        let err = asm.finish().unwrap_err();
        assert!(err.contains("rate limited"));
    }

    #[test]
    fn test_assembler_completed_and_progress() {
        let mut asm = StreamAssembler::new();
        let progress = asm
            .push_data(
                &serde_json::json!({
                    "type": "response.reasoning_summary_text.delta",
                    "delta": "調べる"
                })
                .to_string(),
            )
            .unwrap();
        assert_eq!(progress.as_deref(), Some("💭 調べる"));

        asm.push_data(
            &serde_json::json!({
                "type": "response.output_text.delta",
                "delta": structured("回答本文")
            })
            .to_string(),
        )
        .unwrap();
        asm.push_data(
            &serde_json::json!({
                "type": "response.completed",
                "response": {
                    "output": [{
                        "type": "message",
                        "content": [{"type": "output_text", "text": structured("回答本文")}]
                    }]
                }
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(asm.finish().unwrap(), "回答本文");
    }

    #[test]
    fn test_sse_roundtrip_realistic_payloads() {
        let events = [
            serde_json::json!({"type": "response.created"}),
            serde_json::json!({
                "type": "response.reasoning_summary_text.delta",
                "delta": "東京の今日の天気を調べ、日本語で一言で答える。"
            }),
        ];
        let mut wire = String::new();
        for event in &events {
            wire.push_str(&sse(event));
        }
        let mut buf = SseBuffer::new();
        let parsed = buf.push(wire.as_bytes());
        assert_eq!(parsed.len(), 2);
        let mut tracker = ProgressTracker::new();
        let v: Value = serde_json::from_str(&parsed[1]).unwrap();
        assert_eq!(
            tracker.on_event(&v).as_deref(),
            Some("💭 東京の今日の天気を調べ、日本語で一言で答える。")
        );
    }

    #[test]
    fn test_fragment_events_are_left_out_of_the_log() {
        let is_fragment = |t: &str| is_fragment_event(&serde_json::json!({ "type": t }));
        for t in [
            "response.output_text.delta",
            "response.reasoning_summary_text.delta",
            "response.code_interpreter_call_code.delta",
            "response.output_text.annotation.added",
        ] {
            assert!(is_fragment(t), "{t}");
        }
        for t in [
            "response.created",
            "response.output_item.added",
            "response.web_search_call.searching",
            "response.reasoning_summary_part.done",
            "response.output_text.done",
            "response.completed",
            "response.failed",
            "response.incomplete",
        ] {
            assert!(!is_fragment(t), "{t}");
        }
        assert!(!is_fragment_event(&serde_json::json!({})));
    }
}
