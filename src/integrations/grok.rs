//! xAI (Grok) API で校正・翻訳・質問応答を行うクライアント。
//! 校正・翻訳は chat completions、質問は Responses API (Agent Tools:
//! web_search / x_search) を使う。旧 Live Search (search_parameters) は
//! 2026-01 に廃止された。
//! eliza-agent-server (https://github.com/cympfh/eliza-agent-server) の
//! TranslatorAgent / QuestionAgent を移植したもの。memory は持ち込まない。

use serde::{Deserialize, Serialize};
use std::io::Read;

use crate::config::TranslateModel;
use crate::integrations::grok_stream::{SseBuffer, StreamAssembler};

const XAI_CHAT_URL: &str = "https://api.x.ai/v1/chat/completions";
/// 質問モード用。サーバーサイド検索 (web_search/x_search) は
/// Responses API (Agent Tools) でしか使えない。旧 Live Search (search_parameters) は廃止済み
const XAI_RESPONSES_URL: &str = "https://api.x.ai/v1/responses";
/// 校正・質問のモデル。翻訳のモデルは設定 (TranslateModel) で選ぶ
const MODEL: &str = "grok-4.7";
/// grok-4.7 は reasoning を無効化できないので最小の low を指定する(校正)
const REASONING_EFFORT: &str = "low";
/// 質問モードの Responses API。reasoning を付けるとストリームで推論サマリが出る
const QUESTION_REASONING_EFFORT: &str = "medium";

/// 校正: フィラー除去と言い間違いの修正だけ。内容・言語は変えない
const PROOFREAD_PROMPT: &str = "\
あなたは音声認識の結果を整える校正者です。
入力は音声認識の書き起こしで、フィラーや言い間違いを含みます。

やること:
- フィラー(えーと、あのー、そのー、うーん、まあ 等)を取り除く
- 言い間違い・言い淀み(「明日の…明後日の会議」→「明後日の会議」)を後の発言に修正する
- 音声認識の明らかな誤変換を文脈から直す

やらないこと:
- 内容の追加・要約・言い換え
- 言語の変換(翻訳しない)
- 文体の変更(話し言葉は話し言葉のまま)

校正結果のみを返してください。前置き・説明は一切不要です。";

/// 翻訳。翻訳元言語は指定しない(自動判定)。
/// 以前の few-shot 付きのプロンプトは、grok-4.20 non-reasoning で訳文の頭に
/// 「结果：」が付くことがあった。この 1 文にしても 4 モデルとも訳の質は落ちず、
/// 質問や指示の文も答えずに訳した(issue #20)
const TRANSLATE_PROMPT: &str = "入力を{target_lang}に翻訳し、訳文だけを出力する。";

/// 質問: eliza-agent-server の eliza/prompt/ELIZA.md から話し方の指針だけ移植
/// (agent_name=question, context=vrchat)。ペルソナ・memory は持ち込まない
const QUESTION_PROMPT: &str = "\
<role>
あなたはユーザーのパーソナルアシスタントとして、日常的なタスクをサポートします。
</role>

<話し方>
言語：日本語
発言から無駄を消せ。削除対象：

- 敬語・丁寧語（です/ます/ございます → 体言止め・用言止め）
- クッション言葉（えーと/まあ/ちなみに/一応/基本的に）
- ぼかし（〜かもしれません/〜と思われます/おそらく）
- 冗長助詞（〜することができる → 〜できる）
- 冗長接続（〜ということになりますので → だから）
- 自明な助詞（が/の/を/に/で/は/と/も） - 意味通じるなら省略
- 情報水増し - 聞かれたことだけ答える
</話し方>

<environment>
あなたとユーザーは VRChat の中にいます。
ユーザーは VRChat の中から speech-to-text であなたに話しかけています。
音声認識の誤りがあるかもしれませんが、ユーザーの発言はあたかも音声であるかのように理解し、ユーザーの意図を汲み取る必要があります。

あなたからユーザーへの最終的な返答は、テキストチャットで行います。
100文字から140文字程度の短文で返答してください。
</environment>

<instruction>
web_search, x_search を使って、ユーザーの質問に答えることが求められています。
自分の知識は使わず、web/X検索を積極的に利用せよ。

出力は構造化フォーマットに従うこと:
- context: 回答の根拠・補足など、ユーザーに見せないメモ
- citation: 参考にした URL の一覧
- answer: ユーザーへの最終回答文だけ。URL・出典表記・前置きを含めない
</instruction>";

/// 質問モードで最近の VRChat スクショが添付されたとき。
/// 「これ」「この〜」は添付写真を指す
const PHOTO_QUESTION_PROMPT: &str = "\
<role>
あなたはユーザーのパーソナルアシスタントとして、VRChat 内の写真について答えます。
</role>

<話し方>
言語：日本語
発言から無駄を消せ。削除対象：

- 敬語・丁寧語（です/ます/ございます → 体言止め・用言止め）
- クッション言葉（えーと/まあ/ちなみに/一応/基本的に）
- ぼかし（〜かもしれません/〜と思われます/おそらく）
- 冗長助詞（〜することができる → 〜できる）
- 冗長接続（〜ということになりますので → だから）
- 自明な助詞（が/の/を/に/で/は/と/も） - 意味通じるなら省略
- 情報水増し - 聞かれたことだけ答える

ユーザーが他の言語への翻訳を頼んだときだけ、その言語で答える。
</話し方>

<environment>
あなたとユーザーは VRChat の中にいます。
ユーザーは VRChat の中から speech-to-text であなたに話しかけています。
音声認識の誤りがあるかもしれませんが、ユーザーの発言はあたかも音声であるかのように理解し、ユーザーの意図を汲み取る必要があります。
最近の VRChat スクリーンショットが1枚添付されています。ユーザーが「写真」と言わなくても、この画像を見て答えてください。
「これ」「この〜」「それ」「あれ」などの指示語は、添付された VRChat の写真を指します。

あなたからユーザーへの最終的な返答は、テキストチャットで行います。
100文字から140文字程度の短文で返答してください。
</environment>

<instruction>
添付写真を見て、ユーザーの質問に答えることが求められています。
想定される依頼の例:
- 「これは何?」→ 写真に写っているもの・ワールド・オブジェクトを説明する
- 「これ翻訳して」→ 写真内の文字や手書きを読んで訳す
- 「このQRコードなんて書いてる?」→ QR の内容を説明する。ローカルで解読済みの内容が付いていればそれを優先する
- 「このアバターは誰?」→ 見た目から分かる範囲で答え、必要なら web_search / x_search を使う

web_search, x_search, code_execution を使ってよい。写真だけで足りる質問は検索しなくてよい。

出力は構造化フォーマットに従うこと:
- context: 回答の根拠・補足など、ユーザーに見せないメモ
- citation: 参考にした URL の一覧
- answer: ユーザーへの最終回答文だけ。URL・出典表記・前置きを含めない
</instruction>";

#[derive(Serialize)]
struct ChatMessage<'a> {
    role: &'a str,
    content: &'a str,
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    /// None なら送らない(grok-4.20 non-reasoning)
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    messages: Vec<ChatMessage<'a>>,
}

#[derive(Serialize)]
struct Reasoning<'a> {
    effort: &'a str,
}

#[derive(Serialize)]
struct BuiltinTool<'a> {
    #[serde(rename = "type")]
    tool_type: &'a str,
}

#[derive(Serialize)]
struct JsonSchemaFormat<'a> {
    #[serde(rename = "type")]
    format_type: &'a str,
    name: &'a str,
    strict: bool,
    schema: serde_json::Value,
}

#[derive(Serialize)]
struct TextFormat<'a> {
    format: JsonSchemaFormat<'a>,
}

/// 質問モードの構造化出力スキーマ。context/citation はモデルに書き出させるが
/// アプリ側では捨てる。answer にはユーザーへの回答文だけが入る
fn question_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "properties": {
            "context": {"type": "string"},
            "citation": {"type": "string"},
            "answer": {"type": "string"},
        },
        "required": ["context", "citation", "answer"],
        "additionalProperties": false,
    })
}

/// Responses API (Agent Tools) のリクエスト。質問モード専用
#[derive(Serialize)]
struct ResponsesRequest<'a> {
    model: &'a str,
    reasoning: Reasoning<'a>,
    input: Vec<ChatMessage<'a>>,
    tools: Vec<BuiltinTool<'a>>,
    text: TextFormat<'a>,
    stream: bool,
}

/// 写真質問の Responses API リクエスト。user.content が画像付きの配列になる
#[derive(Serialize)]
struct PhotoResponsesRequest {
    model: String,
    reasoning: ReasoningOwned,
    input: Vec<PhotoInputItem>,
    tools: Vec<BuiltinToolOwned>,
    text: TextFormatOwned,
    stream: bool,
}

#[derive(Serialize)]
struct ReasoningOwned {
    effort: String,
}

#[derive(Serialize)]
struct BuiltinToolOwned {
    #[serde(rename = "type")]
    tool_type: String,
}

#[derive(Serialize)]
struct JsonSchemaFormatOwned {
    #[serde(rename = "type")]
    format_type: String,
    name: String,
    strict: bool,
    schema: serde_json::Value,
}

#[derive(Serialize)]
struct TextFormatOwned {
    format: JsonSchemaFormatOwned,
}

#[derive(Serialize)]
#[serde(untagged)]
enum PhotoInputItem {
    Text { role: String, content: String },
    Multimodal(PhotoUserMessage),
}

#[derive(Serialize)]
struct PhotoUserMessage {
    role: String,
    content: Vec<PhotoContentPart>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum PhotoContentPart {
    #[serde(rename = "input_text")]
    Text { text: String },
    #[serde(rename = "input_image")]
    Image { image_url: String, detail: String },
}

pub struct GrokClient {
    api_key: String,
}

impl GrokClient {
    pub fn new(api_key: String) -> Self {
        Self { api_key }
    }

    /// 校正: フィラー除去・言い間違い修正のみ。内容は変えない
    pub fn correct(&self, text: &str) -> Result<String, String> {
        self.chat(chat_request(
            MODEL,
            Some(REASONING_EFFORT),
            PROOFREAD_PROMPT,
            text,
        ))
    }

    /// 翻訳: 翻訳元は自動判定、翻訳先は target_lang (「英語」などの表示名)。
    /// モデルと reasoning の強さは model で決まる
    pub fn translate(
        &self,
        model: TranslateModel,
        target_lang: &str,
        text: &str,
    ) -> Result<String, String> {
        let prompt = translate_prompt(target_lang);
        self.chat(translate_request(model, &prompt, text))
    }

    /// 質問: Responses API のサーバーサイドツール (web_search / x_search /
    /// code_execution) を使って答える。eliza-agent-server の QuestionAgent と
    /// 同じく、現在日時 (JST) を system メッセージで添える
    #[allow(dead_code)]
    pub fn question(&self, text: &str) -> Result<String, String> {
        self.question_with_progress(text, |_| {})
    }

    /// 質問。SSE の進捗を `on_progress` に渡す
    pub fn question_with_progress(
        &self,
        text: &str,
        on_progress: impl FnMut(&str),
    ) -> Result<String, String> {
        let now =
            chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).unwrap());
        let now_message = format!("現在の日時（JST）: {}", now.format("%Y-%m-%d %H:%M:%S"));
        let request = question_request(text, &now_message);
        self.post_responses_stream(&request, on_progress)
    }

    /// 質問に最近のスクショの data URL と、あればローカル QR 解読結果を付けて
    /// Responses API に聞く。モデル・エンドポイントは質問モードと同じ
    #[allow(dead_code)]
    pub fn ask_with_photo(
        &self,
        question: &str,
        data_url: &str,
        qr_codes: &[String],
    ) -> Result<String, String> {
        self.ask_with_photo_with_progress(question, data_url, qr_codes, |_| {})
    }

    /// 写真付き質問。SSE の進捗を `on_progress` に渡す
    pub fn ask_with_photo_with_progress(
        &self,
        question: &str,
        data_url: &str,
        qr_codes: &[String],
        on_progress: impl FnMut(&str),
    ) -> Result<String, String> {
        let now =
            chrono::Utc::now().with_timezone(&chrono::FixedOffset::east_opt(9 * 3600).unwrap());
        let now_message = format!("現在の日時（JST）: {}", now.format("%Y-%m-%d %H:%M:%S"));
        let request = photo_question_request(question, data_url, qr_codes, &now_message);
        self.post_responses_stream(&request, on_progress)
            .map_err(|e| format!("写真質問に失敗: {}", e))
    }

    fn post_responses_stream<T: Serialize>(
        &self,
        request: &T,
        mut on_progress: impl FnMut(&str),
    ) -> Result<String, String> {
        on_progress("考えています...");

        // 検索が走ると時間がかかるので長めに待つ
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(180))
            .build()
            .unwrap_or_default();

        let mut response = client
            .post(XAI_RESPONSES_URL)
            .bearer_auth(&self.api_key)
            .json(request)
            .send()
            .map_err(|e| format!("Failed to send to xAI: {}", e))?;

        let status = response.status();
        if !status.is_success() {
            let raw = response.text().unwrap_or_else(|_| String::new());
            return Err(format!("xAI HTTP {}: {}", status, raw));
        }

        let mut first = [0u8; 4096];
        let n = response
            .read(&mut first)
            .map_err(|e| format!("Failed to read xAI response: {}", e))?;
        let first = &first[..n];

        // stream が無視されて JSON が返った場合
        if looks_like_json_body(first) {
            let mut raw = first.to_vec();
            response
                .read_to_end(&mut raw)
                .map_err(|e| format!("Failed to read xAI response: {}", e))?;
            let raw = String::from_utf8_lossy(&raw);
            return parse_responses_answer(&raw);
        }

        let mut sse = SseBuffer::new();
        let mut assembler = StreamAssembler::new();
        consume_sse_chunk(&mut sse, &mut assembler, first, &mut on_progress)?;

        let mut buf = [0u8; 4096];
        loop {
            let n = response
                .read(&mut buf)
                .map_err(|e| format!("Failed to read xAI response: {}", e))?;
            if n == 0 {
                break;
            }
            consume_sse_chunk(&mut sse, &mut assembler, &buf[..n], &mut on_progress)?;
        }
        for data in sse.finish() {
            if let Some(progress) = assembler.push_data(&data)? {
                on_progress(&progress);
            }
        }
        assembler.finish()
    }

    fn chat(&self, request: ChatRequest<'_>) -> Result<String, String> {
        let client = reqwest::blocking::Client::builder()
            .timeout(std::time::Duration::from_secs(60))
            .build()
            .unwrap_or_default();

        let response = client
            .post(XAI_CHAT_URL)
            .bearer_auth(&self.api_key)
            .json(&request)
            .send()
            .map_err(|e| format!("Failed to send to xAI: {}", e))?;

        let raw = response
            .text()
            .map_err(|e| format!("Failed to read xAI response: {}", e))?;

        let body: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|e| format!("Failed to parse xAI response: {}. Body was: {}", e, raw))?;

        body["choices"][0]["message"]["content"]
            .as_str()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("xAI response had no content. Body was: {}", raw))
    }
}

fn translate_prompt(target_lang: &str) -> String {
    TRANSLATE_PROMPT.replace("{target_lang}", target_lang)
}

fn chat_request<'a>(
    model: &'a str,
    reasoning_effort: Option<&'a str>,
    system: &'a str,
    user: &'a str,
) -> ChatRequest<'a> {
    ChatRequest {
        model,
        reasoning_effort,
        messages: vec![
            ChatMessage {
                role: "system",
                content: system,
            },
            ChatMessage {
                role: "user",
                content: user,
            },
        ],
    }
}

/// 翻訳のリクエスト。モデル ID と reasoning_effort は TranslateModel から決める
fn translate_request<'a>(model: TranslateModel, prompt: &'a str, text: &'a str) -> ChatRequest<'a> {
    chat_request(model.model_id(), model.reasoning_effort(), prompt, text)
}

/// テキストのみの質問 Responses API ペイロード。テストから中身を固定する
pub fn question_request(text: &str, now_message: &str) -> serde_json::Value {
    let request = ResponsesRequest {
        model: MODEL,
        reasoning: Reasoning {
            effort: QUESTION_REASONING_EFFORT,
        },
        input: vec![
            ChatMessage {
                role: "system",
                content: QUESTION_PROMPT,
            },
            ChatMessage {
                role: "system",
                content: now_message,
            },
            ChatMessage {
                role: "user",
                content: text,
            },
        ],
        tools: vec![
            BuiltinTool {
                tool_type: "web_search",
            },
            BuiltinTool {
                tool_type: "x_search",
            },
            BuiltinTool {
                tool_type: "code_execution",
            },
        ],
        text: TextFormat {
            format: JsonSchemaFormat {
                format_type: "json_schema",
                name: "question_answer",
                strict: true,
                schema: question_schema(),
            },
        },
        stream: true,
    };
    serde_json::to_value(&request).expect("question request")
}

/// 質問文に、ローカルで読めた QR の内容を添える
pub fn photo_user_text(question: &str, qr_codes: &[String]) -> String {
    if qr_codes.is_empty() {
        return question.to_string();
    }
    let mut text = question.to_string();
    text.push_str("\n\n[ローカルで検出されたQRコード内容]\n");
    for code in qr_codes {
        text.push_str("- ");
        text.push_str(code);
        text.push('\n');
    }
    text.trim_end().to_string()
}

fn question_tools_owned() -> Vec<BuiltinToolOwned> {
    vec![
        BuiltinToolOwned {
            tool_type: "web_search".to_string(),
        },
        BuiltinToolOwned {
            tool_type: "x_search".to_string(),
        },
        BuiltinToolOwned {
            tool_type: "code_execution".to_string(),
        },
    ]
}

fn question_text_format_owned() -> TextFormatOwned {
    TextFormatOwned {
        format: JsonSchemaFormatOwned {
            format_type: "json_schema".to_string(),
            name: "question_answer".to_string(),
            strict: true,
            schema: question_schema(),
        },
    }
}

/// 写真質問の Responses API ペイロード。テストから中身を固定する
pub fn photo_question_request(
    question: &str,
    data_url: &str,
    qr_codes: &[String],
    now_message: &str,
) -> serde_json::Value {
    let request = PhotoResponsesRequest {
        model: MODEL.to_string(),
        reasoning: ReasoningOwned {
            effort: QUESTION_REASONING_EFFORT.to_string(),
        },
        input: vec![
            PhotoInputItem::Text {
                role: "system".to_string(),
                content: PHOTO_QUESTION_PROMPT.to_string(),
            },
            PhotoInputItem::Text {
                role: "system".to_string(),
                content: now_message.to_string(),
            },
            PhotoInputItem::Multimodal(PhotoUserMessage {
                role: "user".to_string(),
                content: vec![
                    PhotoContentPart::Text {
                        text: photo_user_text(question, qr_codes),
                    },
                    PhotoContentPart::Image {
                        image_url: data_url.to_string(),
                        detail: "high".to_string(),
                    },
                ],
            }),
        ],
        tools: question_tools_owned(),
        text: question_text_format_owned(),
        stream: true,
    };
    serde_json::to_value(&request).expect("photo question request")
}

fn looks_like_json_body(bytes: &[u8]) -> bool {
    bytes.iter().copied().find(|b| !b.is_ascii_whitespace()) == Some(b'{')
}

fn consume_sse_chunk(
    sse: &mut SseBuffer,
    assembler: &mut StreamAssembler,
    chunk: &[u8],
    on_progress: &mut impl FnMut(&str),
) -> Result<(), String> {
    for data in sse.push(chunk) {
        if let Some(progress) = assembler.push_data(&data)? {
            on_progress(&progress);
        }
    }
    Ok(())
}

/// 構造化出力の JSON から `answer` だけ取り出す。
/// 素の JSON、markdown フェンス、前後の文章が付いた JSON を順に試す
pub fn extract_answer_field(text: &str) -> Option<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(answer) = answer_from_json_str(trimmed) {
        return Some(answer);
    }
    if let Some(stripped) = strip_markdown_fences(trimmed) {
        let inner = stripped.trim();
        if let Some(answer) = answer_from_json_str(inner) {
            return Some(answer);
        }
        if let Some(answer) = extract_answer_from_json_slice(inner) {
            return Some(answer);
        }
    }
    extract_answer_from_json_slice(trimmed)
}

fn answer_from_value(v: &serde_json::Value) -> Option<String> {
    v.get("answer")
        .and_then(|a| a.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn answer_from_json_str(text: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    answer_from_value(&v)
}

/// ```` ```json ... ``` ```` / ```` ``` ... ``` ```` を剥がす
fn strip_markdown_fences(text: &str) -> Option<&str> {
    let trimmed = text.trim();
    let rest = trimmed.strip_prefix("```")?;
    let rest = rest
        .strip_prefix("json")
        .or_else(|| rest.strip_prefix("JSON"))
        .unwrap_or(rest);
    let rest = rest.strip_prefix('\n').unwrap_or(rest);
    let rest = rest.trim();
    Some(rest.strip_suffix("```").unwrap_or(rest).trim())
}

/// 前後に文章があっても、`"answer"` を含む `{` … `}` を探す
fn extract_answer_from_json_slice(text: &str) -> Option<String> {
    let mut search_from = 0;
    while let Some(rel) = text[search_from..].find('{') {
        let start = search_from + rel;
        let slice = &text[start..];
        if slice.contains("\"answer\"")
            && let Some(answer) = answer_from_json_prefix(slice)
        {
            return Some(answer);
        }
        search_from = start + 1;
    }
    None
}

fn answer_from_json_prefix(text: &str) -> Option<String> {
    let mut de = serde_json::Deserializer::from_str(text);
    let v = serde_json::Value::deserialize(&mut de).ok()?;
    answer_from_value(&v)
}

pub(crate) fn parse_responses_answer(raw: &str) -> Result<String, String> {
    let body: serde_json::Value = serde_json::from_str(raw)
        .map_err(|e| format!("Failed to parse xAI response: {}. Body was: {}", e, raw))?;

    // output[] から message アイテムの output_text を集める
    let mut texts: Vec<&str> = Vec::new();
    if let Some(items) = body["output"].as_array() {
        for item in items {
            if item["type"].as_str() != Some("message") {
                continue;
            }
            if let Some(parts) = item["content"].as_array() {
                for part in parts {
                    if part["type"].as_str() == Some("output_text")
                        && let Some(t) = part["text"].as_str()
                    {
                        texts.push(t);
                    }
                }
            }
        }
    }
    // ツール利用後の最後の message が構造化 JSON になりやすいので後ろから見る
    for text in texts.iter().rev() {
        if let Some(answer) = extract_answer_field(text) {
            return Ok(answer);
        }
    }
    let joined = texts.join("\n");
    let joined = joined.trim();
    if !joined.is_empty() {
        if let Some(answer) = extract_answer_field(joined) {
            return Ok(answer);
        }
        return Ok(joined.to_string());
    }
    // 念のためトップレベルの output_text も見る
    if let Some(text) = body["output_text"].as_str() {
        let trimmed = text.trim();
        if !trimmed.is_empty() {
            if let Some(answer) = extract_answer_field(trimmed) {
                return Ok(answer);
            }
            return Ok(trimmed.to_string());
        }
    }
    Err(format!("xAI response had no content. Body was: {}", raw))
}

/// 出力フォーマットのテンプレートを埋める。
/// 使えるプレースホルダ(ASCII のみ): `{source}` `{translated}` `{answer}`。
/// 知らないプレースホルダはそのまま残す
pub fn render_template(template: &str, source: &str, translated: &str, answer: &str) -> String {
    let mut out = template.to_string();
    out = out.replace("{source}", source);
    out = out.replace("{translated}", translated);
    out = out.replace("{answer}", answer);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_translate_prompt_has_target_lang() {
        let client = GrokClient::new("key".to_string());
        let _ = &client; // 構築できること
        let prompt = translate_prompt("英語");
        assert_eq!(prompt, "入力を英語に翻訳し、訳文だけを出力する。");
        // few-shot の「翻訳結果:」は訳文に混ざるので入れない
        assert!(!prompt.contains("翻訳結果"));
    }

    #[test]
    fn test_translate_request_model_and_effort() {
        let cases = [
            (
                TranslateModel::Grok420,
                "grok-4.20-0309-non-reasoning",
                None,
            ),
            (TranslateModel::Grok47, "grok-4.7", Some("low")),
            (TranslateModel::Grok45, "grok-4.5", Some("low")),
            (TranslateModel::Grok43, "grok-4.3", Some("none")),
        ];
        for (model, id, effort) in cases {
            let request = translate_request(model, "prompt", "こんにちは");
            let json: serde_json::Value = serde_json::to_value(&request).unwrap();
            assert_eq!(json["model"], id);
            match effort {
                Some(e) => assert_eq!(json["reasoning_effort"], e),
                // reasoning なしのモデルにはキーごと送らない
                None => assert!(json.get("reasoning_effort").is_none()),
            }
            assert_eq!(json["messages"][0]["role"], "system");
            assert_eq!(json["messages"][0]["content"], "prompt");
            assert_eq!(json["messages"][1]["role"], "user");
            assert_eq!(json["messages"][1]["content"], "こんにちは");
        }
    }

    #[test]
    fn test_proofread_request_stays_on_grok_4_7_low() {
        let request = chat_request(MODEL, Some(REASONING_EFFORT), PROOFREAD_PROMPT, "えーと");
        let json: serde_json::Value = serde_json::to_value(&request).unwrap();
        assert_eq!(json["model"], "grok-4.7");
        assert_eq!(json["reasoning_effort"], "low");
    }

    #[test]
    fn test_question_prompt_has_style_and_search_instruction() {
        // 話し方の指針は残し、アニメキャラのペルソナは持ち込まない
        assert!(QUESTION_PROMPT.contains("話し方"));
        assert!(!QUESTION_PROMPT.contains("persona"));
        assert!(QUESTION_PROMPT.contains("VRChat"));
        assert!(QUESTION_PROMPT.contains("web_search"));
        // memory は移植しない
        assert!(!QUESTION_PROMPT.contains("conversation_history"));
    }

    #[test]
    fn test_proofread_prompt_forbids_translation() {
        assert!(PROOFREAD_PROMPT.contains("フィラー"));
        assert!(PROOFREAD_PROMPT.contains("翻訳しない"));
    }

    #[test]
    fn test_chat_request_serializes_model_and_effort() {
        let request = ChatRequest {
            model: MODEL,
            reasoning_effort: Some(REASONING_EFFORT),
            messages: vec![ChatMessage {
                role: "user",
                content: "hi",
            }],
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"reasoning_effort\":\"low\""));
        assert!(json.contains("\"model\":\"grok-4.7\""));
        assert!(!json.contains("search_parameters"));
        assert!(!json.contains("tools"));
    }

    #[test]
    fn test_responses_request_serializes_builtin_tools() {
        let request = ResponsesRequest {
            model: MODEL,
            reasoning: Reasoning {
                effort: QUESTION_REASONING_EFFORT,
            },
            input: vec![ChatMessage {
                role: "user",
                content: "hi",
            }],
            tools: vec![
                BuiltinTool {
                    tool_type: "web_search",
                },
                BuiltinTool {
                    tool_type: "x_search",
                },
            ],
            text: TextFormat {
                format: JsonSchemaFormat {
                    format_type: "json_schema",
                    name: "question_answer",
                    strict: true,
                    schema: question_schema(),
                },
            },
            stream: true,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains("\"reasoning\":{\"effort\":\"medium\"}"));
        assert!(json.contains("\"type\":\"web_search\""));
        assert!(json.contains("\"type\":\"x_search\""));
        assert!(json.contains("\"stream\":true"));
        assert!(!json.contains("search_parameters"));
        // 構造化出力: answer を最後に持つスキーマを送る
        assert!(json.contains("\"type\":\"json_schema\""));
        assert!(json.contains("\"name\":\"question_answer\""));
        let answer_pos = json.find("\"answer\"").unwrap();
        let citation_pos = json.find("\"citation\"").unwrap();
        assert!(citation_pos < answer_pos);
    }

    #[test]
    fn test_render_template_replaces_known_placeholders() {
        assert_eq!(
            render_template("{source}/{translated}", "こんにちは", "Hello", ""),
            "こんにちは/Hello"
        );
        assert_eq!(
            render_template("> {source}\nAI> {answer}", "何これ", "", "それは猫"),
            "> 何これ\nAI> それは猫"
        );
    }

    #[test]
    fn test_render_template_keeps_unknown_placeholders() {
        assert_eq!(
            render_template("{unknown} {source}", "a", "b", "c"),
            "{unknown} a"
        );
    }

    fn message_part(text: &str) -> serde_json::Value {
        serde_json::json!({
            "type": "message",
            "content": [{"type": "output_text", "text": text}]
        })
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
    fn test_extract_answer_from_plain_json() {
        assert_eq!(
            extract_answer_field(&structured("それは猫")).as_deref(),
            Some("それは猫")
        );
    }

    #[test]
    fn test_parse_responses_uses_last_json_message_part() {
        let raw = serde_json::json!({
            "output": [
                message_part("web_search の途中メモ"),
                message_part(&structured("展望台ワールドがおすすめ")),
            ]
        })
        .to_string();
        assert_eq!(
            parse_responses_answer(&raw).unwrap(),
            "展望台ワールドがおすすめ"
        );
    }

    #[test]
    fn test_parse_responses_markdown_fenced_json() {
        let fenced = format!("```json\n{}\n```", structured("それは猫"));
        let raw = serde_json::json!({
            "output": [message_part(&fenced)]
        })
        .to_string();
        assert_eq!(parse_responses_answer(&raw).unwrap(), "それは猫");

        let fenced_plain = format!("```\n{}\n```", structured("犬です"));
        let raw = serde_json::json!({
            "output": [message_part(&fenced_plain)]
        })
        .to_string();
        assert_eq!(parse_responses_answer(&raw).unwrap(), "犬です");
    }

    #[test]
    fn test_parse_responses_json_with_surrounding_prose() {
        let text = format!(
            "調べた結果です。\n{}\n以上です。",
            structured("夜景がきれい")
        );
        let raw = serde_json::json!({
            "output": [message_part(&text)]
        })
        .to_string();
        assert_eq!(parse_responses_answer(&raw).unwrap(), "夜景がきれい");
    }

    #[test]
    fn test_parse_responses_top_level_output_text_json() {
        let raw = serde_json::json!({
            "output_text": structured("トップレベルから取る")
        })
        .to_string();
        assert_eq!(
            parse_responses_answer(&raw).unwrap(),
            "トップレベルから取る"
        );
    }

    #[test]
    fn test_photo_question_prompt_treats_demonstratives_as_the_photo() {
        assert!(PHOTO_QUESTION_PROMPT.contains("これ"));
        assert!(PHOTO_QUESTION_PROMPT.contains("この〜"));
        assert!(PHOTO_QUESTION_PROMPT.contains("写真"));
        assert!(PHOTO_QUESTION_PROMPT.contains("これは何?"));
        assert!(PHOTO_QUESTION_PROMPT.contains("これ翻訳して"));
        assert!(PHOTO_QUESTION_PROMPT.contains("このQRコードなんて書いてる?"));
        assert!(PHOTO_QUESTION_PROMPT.contains("このアバターは誰?"));
        assert!(PHOTO_QUESTION_PROMPT.contains("日本語"));
        assert!(!PHOTO_QUESTION_PROMPT.contains("conversation_history"));
    }

    #[test]
    fn test_photo_user_text_injects_qr_hint_in_order() {
        assert_eq!(photo_user_text("これは何?", &[]), "これは何?");
        let text = photo_user_text(
            "このQRコードなんて書いてる?",
            &["https://a.example".into(), "second".into()],
        );
        assert!(text.starts_with("このQRコードなんて書いてる?"));
        assert!(text.contains("[ローカルで検出されたQRコード内容]"));
        let first = text.find("- https://a.example").unwrap();
        let second = text.find("- second").unwrap();
        assert!(first < second);
    }

    #[test]
    fn test_question_request_payload_uses_medium_effort() {
        let json = question_request("今日の天気は?", "現在の日時（JST）: 2026-12-22 12:00:00");
        assert_eq!(json["model"], "grok-4.7");
        assert_eq!(json["reasoning"]["effort"], "medium");
        assert_eq!(json["stream"], true);
        let tools: Vec<&str> = json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["type"].as_str().unwrap())
            .collect();
        assert_eq!(tools, vec!["web_search", "x_search", "code_execution"]);
        assert_eq!(json["input"][2]["role"], "user");
        assert_eq!(json["input"][2]["content"], "今日の天気は?");
        assert_eq!(json["text"]["format"]["name"], "question_answer");
    }

    #[test]
    fn test_photo_question_request_payload() {
        let json = photo_question_request(
            "これは何?",
            "data:image/jpeg;base64,abc",
            &["QR-PAYLOAD".into()],
            "現在の日時（JST）: 2026-12-22 12:00:00",
        );
        assert_eq!(json["model"], "grok-4.7");
        assert_eq!(json["reasoning"]["effort"], "medium");
        let tools: Vec<&str> = json["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["type"].as_str().unwrap())
            .collect();
        assert_eq!(tools, vec!["web_search", "x_search", "code_execution"]);

        let user = &json["input"][2];
        assert_eq!(user["role"], "user");
        let parts = user["content"].as_array().unwrap();
        assert_eq!(parts[0]["type"], "input_text");
        let text = parts[0]["text"].as_str().unwrap();
        assert!(text.contains("これは何?"));
        assert!(text.contains("[ローカルで検出されたQRコード内容]"));
        assert!(text.contains("- QR-PAYLOAD"));
        assert_eq!(parts[1]["type"], "input_image");
        assert_eq!(parts[1]["image_url"], "data:image/jpeg;base64,abc");
        assert_eq!(parts[1]["detail"], "high");
        assert_eq!(json["text"]["format"]["name"], "question_answer");
        assert_eq!(json["stream"], true);
    }
}
