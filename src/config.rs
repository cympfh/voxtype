use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// PC / Windows 側のアプリ名。設定ディレクトリと exe の名前に使う。
/// SteamVR 側の表示名は VRC Companion のまま(issue #12)。
pub const APP_DIR_NAME: &str = "voxtype";
/// 0.10 までの設定ディレクトリ名。config.json のコピー元
pub const LEGACY_APP_DIR_NAME: &str = "vrc-companion";

/// `%APPDATA%\voxtype` (Windows) / `~/.config/voxtype` (Linux)
pub fn app_config_dir() -> Result<PathBuf, String> {
    Ok(dirs::config_dir()
        .ok_or("Failed to get config directory")?
        .join(APP_DIR_NAME))
}

/// 0.10 までの設定ディレクトリ。無ければ None
pub fn legacy_app_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join(LEGACY_APP_DIR_NAME))
}

/// 新しい場所に config.json が無く、古い場所にあればコピーする。元のファイルは消さない。
/// コピーしたら true。
pub fn copy_legacy_config_if_needed(new_dir: &Path, old_dir: &Path) -> Result<bool, String> {
    let new_path = new_dir.join("config.json");
    let old_path = old_dir.join("config.json");
    if new_path.exists() || !old_path.exists() {
        return Ok(false);
    }
    fs::create_dir_all(new_dir).map_err(|e| format!("Failed to create config directory: {}", e))?;
    fs::copy(&old_path, &new_path).map_err(|e| format!("Failed to copy legacy config: {}", e))?;
    Ok(true)
}

/// 最初からあるプリセットの名前
pub const DEFAULT_PRESET_NAME: &str = "デフォルト";

/// 認識結果の加工モード(排他)。パイプラインの【モード選択】に対応する
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    /// そのまま出力
    #[default]
    Echo,
    /// Grok で翻訳してから出力
    Translate,
    /// Grok (QuestionAgent) に質問して回答を出力。
    /// 旧「写真質問」(`photo` / `Photo`) は質問モードとして読む
    #[serde(alias = "photo", alias = "Photo")]
    Question,
}

/// 質問モードの Responses API `reasoning.effort`。low / medium / high
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum QuestionReasoningEffort {
    Low,
    #[default]
    Medium,
    High,
}

impl QuestionReasoningEffort {
    pub const ALL: [QuestionReasoningEffort; 3] = [
        QuestionReasoningEffort::Low,
        QuestionReasoningEffort::Medium,
        QuestionReasoningEffort::High,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            QuestionReasoningEffort::Low => "low",
            QuestionReasoningEffort::Medium => "medium",
            QuestionReasoningEffort::High => "high",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "low" => Some(QuestionReasoningEffort::Low),
            "medium" => Some(QuestionReasoningEffort::Medium),
            "high" => Some(QuestionReasoningEffort::High),
            _ => None,
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|v| *v == self).unwrap_or(1)
    }

    pub fn from_index(i: i32) -> Self {
        usize::try_from(i)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or_default()
    }

    /// low → medium → high → low
    pub fn cycle(self) -> Self {
        match self {
            QuestionReasoningEffort::Low => QuestionReasoningEffort::Medium,
            QuestionReasoningEffort::Medium => QuestionReasoningEffort::High,
            QuestionReasoningEffort::High => QuestionReasoningEffort::Low,
        }
    }
}

impl Serialize for QuestionReasoningEffort {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

/// 知らない値は既定の medium にしてログに残す。設定全体の読み込みは失敗させない
impl<'de> Deserialize<'de> for QuestionReasoningEffort {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let parsed = value.as_str().and_then(QuestionReasoningEffort::from_name);
        Ok(parsed.unwrap_or_else(|| {
            let fallback = QuestionReasoningEffort::default();
            crate::log!(
                "[App] question_reasoning_effort {} は知らない値なので {} を使う",
                value,
                fallback.as_str()
            );
            fallback
        }))
    }
}

/// 翻訳モードで使う Grok のモデル。設定画面には表示名だけを出し、
/// reasoning の強さはここで決める(issue #20)。質問モードと校正は対象外
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TranslateModel {
    /// grok-4.20-0309-non-reasoning。reasoning なしで一番速い
    #[default]
    Grok420,
    /// grok-4.7 (reasoning low)。0.11 までの翻訳と同じ
    Grok47,
    /// grok-4.5 (reasoning low)
    Grok45,
    /// grok-4.3 (reasoning none)
    Grok43,
}

impl TranslateModel {
    /// 設定画面の ComboBox の並び順
    pub const ALL: [TranslateModel; 4] = [
        TranslateModel::Grok420,
        TranslateModel::Grok47,
        TranslateModel::Grok45,
        TranslateModel::Grok43,
    ];

    /// 設定画面と config.json に出す名前
    pub fn display_name(self) -> &'static str {
        match self {
            TranslateModel::Grok420 => "grok-4.20",
            TranslateModel::Grok47 => "grok-4.7",
            TranslateModel::Grok45 => "grok-4.5",
            TranslateModel::Grok43 => "grok-4.3",
        }
    }

    /// API に渡すモデル ID
    pub fn model_id(self) -> &'static str {
        match self {
            TranslateModel::Grok420 => "grok-4.20-0309-non-reasoning",
            TranslateModel::Grok47 => "grok-4.7",
            TranslateModel::Grok45 => "grok-4.5",
            TranslateModel::Grok43 => "grok-4.3",
        }
    }

    /// chat completions の `reasoning_effort`。None なら送らない。
    /// grok-4.7 / 4.5 は reasoning を切れないので最小の low、
    /// grok-4.3 は none で切れる。grok-4.20 non-reasoning は指定しない
    pub fn reasoning_effort(self) -> Option<&'static str> {
        match self {
            TranslateModel::Grok420 => None,
            TranslateModel::Grok47 | TranslateModel::Grok45 => Some("low"),
            TranslateModel::Grok43 => Some("none"),
        }
    }

    pub fn from_display_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.display_name() == name)
    }

    /// ComboBox の位置
    pub fn index(self) -> usize {
        Self::ALL.iter().position(|m| *m == self).unwrap_or(0)
    }

    /// ComboBox の位置から。範囲外は既定
    pub fn from_index(i: i32) -> Self {
        usize::try_from(i)
            .ok()
            .and_then(|i| Self::ALL.get(i).copied())
            .unwrap_or_default()
    }
}

impl Serialize for TranslateModel {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.display_name())
    }
}

/// 知らない値(文字列以外も含む)は既定の grok-4.20 にしてログに残す。
/// 設定ファイル全体の読み込みは失敗させない
impl<'de> Deserialize<'de> for TranslateModel {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let parsed = value.as_str().and_then(TranslateModel::from_display_name);
        Ok(parsed.unwrap_or_else(|| {
            let fallback = TranslateModel::default();
            crate::log!(
                "[App] translate_model {} は知らない値なので {} を使う",
                value,
                fallback.display_name()
            );
            fallback
        }))
    }
}

/// プリセット: 送り先と加工の組み合わせに名前と呼び出しキーを付けたもの
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Preset {
    /// 並び替えや削除をしても変わらない番号
    #[serde(default)]
    pub id: u32,
    #[serde(default)]
    pub name: String,
    /// このプリセットで録音を始めるグローバルショートカットキー。空なら無し
    #[serde(default)]
    pub shortcut_key: String,
    #[serde(default = "default_clipboard_enabled")]
    pub clipboard_enabled: bool,
    #[serde(default = "default_auto_input_enabled")]
    pub auto_input_enabled: bool,
    #[serde(default = "default_auto_input_send_enter")]
    pub auto_input_send_enter: bool,
    #[serde(default = "default_vrchat_enabled")]
    pub vrchat_enabled: bool,
    #[serde(default)]
    pub proofread_enabled: bool,
    #[serde(default)]
    pub mode: Mode,
    #[serde(default = "default_translate_lang_selected")]
    pub translate_lang_selected: String,
    #[serde(default)]
    pub question_reasoning_effort: QuestionReasoningEffort,
}

impl Preset {
    /// 加工に Grok が要るか
    pub fn needs_llm(&self) -> bool {
        self.proofread_enabled || self.mode != Mode::Echo
    }
}

/// 送り先と加工の設定(`clipboard_enabled` 〜 `mode` と `translate_lang_selected`、
/// `question_reasoning_effort`)は、選択中のプリセットの作業用コピー。
/// 画面での変更はここに入り、`store_active` で `presets` に書き戻す。
/// 選択の切り替えは必ず `select_preset` を通す
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub xai_api_key: String,
    #[serde(default)]
    pub input_device_name: Option<String>,
    #[serde(default = "default_silence_duration_secs")]
    pub silence_duration_secs: f32,
    #[serde(default = "default_silence_threshold")]
    pub silence_threshold: f32,
    #[serde(default = "default_clipboard_enabled")]
    pub clipboard_enabled: bool,
    #[serde(default = "default_auto_input_enabled")]
    pub auto_input_enabled: bool,
    #[serde(default = "default_auto_input_send_enter")]
    pub auto_input_send_enter: bool,
    #[serde(default = "default_vrchat_enabled")]
    pub vrchat_enabled: bool,
    /// 校正(Grok でフィラー除去・言い間違い修正)。翻訳モードでは翻訳の前にかかる。
    /// 質問モードではかけない(質問のプロンプトが音声認識ノイズを前提にしているため)
    #[serde(default)]
    pub proofread_enabled: bool,
    /// 加工モード(エコー/翻訳/質問)
    #[serde(default)]
    pub mode: Mode,
    /// 翻訳先言語の候補。先頭が初期選択。設定画面で `/` 区切りで編集する
    #[serde(default = "default_translate_langs")]
    pub translate_langs: Vec<String>,
    /// 翻訳先言語の現在の選択。translate_langs のどれか
    #[serde(default = "default_translate_lang_selected")]
    pub translate_lang_selected: String,
    /// 翻訳に使うモデル。無ければ grok-4.20
    #[serde(default)]
    pub translate_model: TranslateModel,
    /// 翻訳モードの出力テンプレート。`{source}` `{translated}` が使える
    #[serde(default = "default_translate_format")]
    pub translate_format: String,
    /// 質問モードの出力テンプレート。`{source}` `{answer}` が使える
    #[serde(default = "default_question_format")]
    pub question_format: String,
    /// 翻訳モードで結果を待つ間に VRChat へ先に送るテンプレート。`{source}` が使える
    #[serde(default = "default_pending_format")]
    pub translate_pending_format: String,
    /// 質問モードで結果を待つ間に VRChat へ先に送るテンプレート。`{source}` が使える
    #[serde(default = "default_pending_format")]
    pub question_pending_format: String,
    /// SteamVR オーバーレイの表示幅(メートル)。起動時に読む
    #[serde(default = "default_steamvr_overlay_width_m")]
    pub steamvr_overlay_width_m: f32,
    /// プリセットの一覧。`migrate_and_parse` を通せば必ず 1 つ以上ある
    #[serde(default = "default_presets")]
    pub presets: Vec<Preset>,
    /// 選択中のプリセットの id
    #[serde(default = "default_preset_id")]
    pub active_preset_id: u32,
    /// SteamVR のボタン割り当てで録音を始めるときのプリセットの id
    #[serde(default = "default_preset_id")]
    pub steamvr_preset_id: u32,
    /// VR パネル右端の A/B/X/Y ボタン(アバターパラメーター)
    #[serde(default = "crate::avatar_buttons::default_buttons")]
    pub avatar_buttons: [crate::avatar_buttons::AvatarButton; 4],
    /// VRChat のスクリーンショット置き場。質問モードで最近の画像を探す
    #[serde(default = "default_vrchat_photo_dir")]
    pub vrchat_photo_dir: String,
    /// 質問モードで写真を自動添付する有効時間(秒)。0 で無効
    #[serde(default = "default_vrchat_photo_recent_secs")]
    pub vrchat_photo_recent_secs: u64,
    /// 質問モードの Responses API `reasoning.effort`。無ければ medium
    #[serde(default)]
    pub question_reasoning_effort: QuestionReasoningEffort,
}

fn default_silence_duration_secs() -> f32 {
    2.0
}

fn default_silence_threshold() -> f32 {
    0.01
}

fn default_clipboard_enabled() -> bool {
    true
}

fn default_auto_input_enabled() -> bool {
    false
}

fn default_auto_input_send_enter() -> bool {
    false
}

fn default_vrchat_enabled() -> bool {
    false
}

fn default_translate_langs() -> Vec<String> {
    vec!["ZH".to_string(), "EN".to_string()]
}

fn default_translate_lang_selected() -> String {
    "ZH".to_string()
}

fn default_shortcut_key() -> String {
    "F9".to_string()
}

fn default_preset_id() -> u32 {
    1
}

fn default_presets() -> Vec<Preset> {
    vec![Preset {
        id: default_preset_id(),
        name: DEFAULT_PRESET_NAME.to_string(),
        shortcut_key: default_shortcut_key(),
        clipboard_enabled: default_clipboard_enabled(),
        auto_input_enabled: default_auto_input_enabled(),
        auto_input_send_enter: default_auto_input_send_enter(),
        vrchat_enabled: default_vrchat_enabled(),
        proofread_enabled: false,
        mode: Mode::default(),
        translate_lang_selected: default_translate_lang_selected(),
        question_reasoning_effort: QuestionReasoningEffort::default(),
    }]
}

fn default_translate_format() -> String {
    "{source}/{translated}".to_string()
}

fn default_question_format() -> String {
    "> {source}\nAI> {answer}".to_string()
}

fn default_pending_format() -> String {
    "{source}".to_string()
}

/// 以前は指定なし(SteamVR の既定 1m、UI は 400px 幅に 14px の文字)。
/// 1.92m(0.5.1 までの 2.4m の 80%)。UI は 600px 幅・16〜17px の文字
fn default_steamvr_overlay_width_m() -> f32 {
    1.92
}

/// VRChat の既定の写真フォルダ(Windows)
pub fn default_vrchat_photo_dir() -> String {
    r"C:\Users\cympf\OneDrive\画像\VRChat".to_string()
}

/// 質問モードで写真を自動添付する既定の有効時間(秒)
pub fn default_vrchat_photo_recent_secs() -> u64 {
    20
}

/// 設定画面の秒数。空・不正は既定の 20。0 は自動添付オフ
pub fn parse_vrchat_photo_recent_secs(text: &str) -> u64 {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return default_vrchat_photo_recent_secs();
    }
    trimmed
        .parse()
        .unwrap_or_else(|_| default_vrchat_photo_recent_secs())
}

/// おかしな値(0、負、巨大)で SteamVR に渡さないように丸める
#[cfg_attr(not(windows), allow(dead_code))]
pub fn clamp_overlay_width_m(w: f32) -> f32 {
    if w.is_finite() {
        w.clamp(0.5, 6.0)
    } else {
        default_steamvr_overlay_width_m()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            xai_api_key: String::new(),
            input_device_name: None,
            silence_duration_secs: default_silence_duration_secs(),
            silence_threshold: default_silence_threshold(),
            clipboard_enabled: default_clipboard_enabled(),
            auto_input_enabled: default_auto_input_enabled(),
            auto_input_send_enter: default_auto_input_send_enter(),
            vrchat_enabled: default_vrchat_enabled(),
            proofread_enabled: false,
            mode: Mode::default(),
            translate_langs: default_translate_langs(),
            translate_lang_selected: default_translate_lang_selected(),
            translate_model: TranslateModel::default(),
            translate_format: default_translate_format(),
            question_format: default_question_format(),
            translate_pending_format: default_pending_format(),
            question_pending_format: default_pending_format(),
            steamvr_overlay_width_m: default_steamvr_overlay_width_m(),
            presets: default_presets(),
            active_preset_id: default_preset_id(),
            steamvr_preset_id: default_preset_id(),
            avatar_buttons: crate::avatar_buttons::default_buttons(),
            vrchat_photo_dir: default_vrchat_photo_dir(),
            vrchat_photo_recent_secs: default_vrchat_photo_recent_secs(),
            question_reasoning_effort: QuestionReasoningEffort::default(),
        }
    }
}

impl Config {
    pub fn config_path() -> Result<PathBuf, String> {
        let app_config_dir = app_config_dir()?;
        if let Some(old) = legacy_app_config_dir() {
            match copy_legacy_config_if_needed(&app_config_dir, &old) {
                Ok(true) => crate::log!(
                    "[App] 設定を {} から {} へコピーした(元のファイルは残してある)",
                    old.join("config.json").display(),
                    app_config_dir.join("config.json").display()
                ),
                Ok(false) => {}
                Err(e) => crate::log!("[App] 旧設定のコピーに失敗: {}", e),
            }
        }

        if !app_config_dir.exists() {
            fs::create_dir_all(&app_config_dir)
                .map_err(|e| format!("Failed to create config directory: {}", e))?;
        }

        Ok(app_config_dir.join("config.json"))
    }

    pub fn load() -> Self {
        match Self::config_path() {
            Ok(path) if path.exists() => match fs::read_to_string(&path) {
                Ok(content) => Self::migrate_and_parse(&content).unwrap_or_else(|e| {
                    crate::log!("Failed to parse config: {}", e);
                    Self::default()
                }),
                Err(e) => {
                    crate::log!("Failed to read config file: {}", e);
                    Self::default()
                }
            },
            Ok(_) => Self::default(),
            Err(e) => {
                crate::log!("Failed to get config path: {}", e);
                Self::default()
            }
        }
    }

    /// 0.6 までの設定ファイルを読む。
    /// - `auto_translate_enabled: true` だった → mode = translate
    /// - eliza_* は削除(知らないキーは serde が読み飛ばす)
    fn migrate_and_parse(content: &str) -> Result<Self, String> {
        let mut value: serde_json::Value =
            serde_json::from_str(content).map_err(|e| e.to_string())?;
        if let Some(obj) = value.as_object_mut() {
            let old_translate = obj
                .get("auto_translate_enabled")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if old_translate && !obj.contains_key("mode") {
                obj.insert("mode".to_string(), serde_json::json!("translate"));
            }
            // 0.8.0 未満の翻訳先言語 (preset: EN/CN/CUSTOM + custom) を
            // 候補リスト + 選択値に移す
            if !obj.contains_key("translate_lang_selected")
                && let Some(preset) = obj.get("translate_lang_preset").and_then(|v| v.as_str())
            {
                let selected = match preset {
                    "CN" => "ZH".to_string(),
                    "EN" => "EN".to_string(),
                    _ => obj
                        .get("translate_lang_custom")
                        .and_then(|v| v.as_str())
                        .unwrap_or("ZH")
                        .to_string(),
                };
                obj.insert(
                    "translate_lang_selected".to_string(),
                    serde_json::json!(selected),
                );
            }
            obj.remove("translate_lang_preset");
            obj.remove("translate_lang_custom");

            obj.remove("auto_translate_enabled");
            obj.remove("eliza_enabled");
            obj.remove("eliza_response_to_vrchat_enabled");
            obj.remove("eliza_url");
        }
        // 0.13 まではプリセットが無かった。今までの設定とショートカットキーを 1 つ目のプリセットにする
        let old_shortcut = value.as_object_mut().and_then(|obj| {
            let had_presets = obj.contains_key("presets");
            let key = obj.remove("shortcut_key");
            (!had_presets).then(|| {
                key.and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_else(default_shortcut_key)
            })
        });
        let mut config: Self = serde_json::from_value(value).map_err(|e| e.to_string())?;
        if let Some(shortcut_key) = old_shortcut {
            config.store_active();
            config.presets[0].shortcut_key = shortcut_key;
        }
        config.normalize_presets();
        Ok(config)
    }

    /// 手で編集された設定ファイルなどで崩れたプリセットを直し、選択中のものを読み込む
    fn normalize_presets(&mut self) {
        if self.presets.is_empty() {
            self.presets = default_presets();
            self.active_preset_id = default_preset_id();
            self.store_active();
        }
        let mut seen: Vec<u32> = Vec::new();
        for i in 0..self.presets.len() {
            if self.presets[i].id == 0 || seen.contains(&self.presets[i].id) {
                self.presets[i].id = self.next_preset_id();
            }
            seen.push(self.presets[i].id);
            if self.presets[i].name.trim().is_empty() {
                self.presets[i].name = format!("プリセット {}", i + 1);
            }
        }
        if self.preset(self.active_preset_id).is_none() {
            self.active_preset_id = self.presets[0].id;
        }
        if self.preset(self.steamvr_preset_id).is_none() {
            self.steamvr_preset_id = self.active_preset_id;
        }
        self.load_active();
    }

    fn next_preset_id(&self) -> u32 {
        self.presets.iter().map(|p| p.id).max().unwrap_or(0) + 1
    }

    pub fn preset(&self, id: u32) -> Option<&Preset> {
        self.presets.iter().find(|p| p.id == id)
    }

    pub fn active_preset_index(&self) -> usize {
        self.presets
            .iter()
            .position(|p| p.id == self.active_preset_id)
            .unwrap_or(0)
    }

    /// 選択中のプリセット。画面で変えたばかりの値も入っている
    pub fn active_preset(&self) -> Preset {
        let stored = &self.presets[self.active_preset_index()];
        Preset {
            id: stored.id,
            name: stored.name.clone(),
            shortcut_key: stored.shortcut_key.clone(),
            clipboard_enabled: self.clipboard_enabled,
            auto_input_enabled: self.auto_input_enabled,
            auto_input_send_enter: self.auto_input_send_enter,
            vrchat_enabled: self.vrchat_enabled,
            proofread_enabled: self.proofread_enabled,
            mode: self.mode,
            translate_lang_selected: self.translate_lang_selected.clone(),
            question_reasoning_effort: self.question_reasoning_effort,
        }
    }

    /// id のプリセットの今の値。選択中なら画面で変えたばかりの値も入る。
    /// 消されていたら選択中のものを返す
    pub fn preset_now(&self, id: u32) -> Preset {
        if id == self.active_preset_id {
            return self.active_preset();
        }
        self.preset(id)
            .cloned()
            .unwrap_or_else(|| self.active_preset())
    }

    /// 今の送り先と加工の設定を、選択中のプリセットに書き戻す
    fn store_active(&mut self) {
        let i = self.active_preset_index();
        self.presets[i] = self.active_preset();
    }

    /// 選択中のプリセットを、今の送り先と加工の設定に読み込む
    fn load_active(&mut self) {
        let p = self.presets[self.active_preset_index()].clone();
        self.clipboard_enabled = p.clipboard_enabled;
        self.auto_input_enabled = p.auto_input_enabled;
        self.auto_input_send_enter = p.auto_input_send_enter;
        self.vrchat_enabled = p.vrchat_enabled;
        self.proofread_enabled = p.proofread_enabled;
        self.mode = p.mode;
        self.translate_lang_selected = p.translate_lang_selected;
        self.question_reasoning_effort = p.question_reasoning_effort;
    }

    /// プリセットを切り替える。今の設定は元のプリセットに残る。知らない id なら何もせず false
    pub fn select_preset(&mut self, id: u32) -> bool {
        if self.preset(id).is_none() {
            return false;
        }
        self.store_active();
        self.active_preset_id = id;
        self.load_active();
        true
    }

    /// 選択中のプリセットの設定を写した新しいプリセットを末尾に足し、選択する
    pub fn add_preset(&mut self, name: &str, shortcut_key: &str) -> u32 {
        self.store_active();
        let id = self.next_preset_id();
        let preset = Preset {
            id,
            name: name.to_string(),
            shortcut_key: shortcut_key.to_string(),
            ..self.active_preset()
        };
        self.presets.push(preset);
        self.active_preset_id = id;
        id
    }

    /// 名前とショートカットキーを変える
    pub fn edit_preset(&mut self, id: u32, name: &str, shortcut_key: &str) {
        if let Some(p) = self.presets.iter_mut().find(|p| p.id == id) {
            p.name = name.to_string();
            p.shortcut_key = shortcut_key.to_string();
        }
    }

    /// プリセットを消す。最後の 1 つは消せない(false)。
    /// 選択中のものを消したら隣を選び、SteamVR 用を消したら選択中のものに変える
    pub fn delete_preset(&mut self, id: u32) -> bool {
        let Some(i) = self.presets.iter().position(|p| p.id == id) else {
            return false;
        };
        if self.presets.len() == 1 {
            return false;
        }
        self.store_active();
        self.presets.remove(i);
        if self.active_preset_id == id {
            self.active_preset_id = self.presets[i.min(self.presets.len() - 1)].id;
            self.load_active();
        }
        if self.steamvr_preset_id == id {
            self.steamvr_preset_id = self.active_preset_id;
        }
        true
    }

    pub fn save(&mut self) -> Result<(), String> {
        self.store_active();
        let path = Self::config_path()?;
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("Failed to serialize config: {}", e))?;
        fs::write(&path, json).map_err(|e| format!("Failed to write config file: {}", e))?;
        Ok(())
    }

    /// auto_input と vrchat は排他。一方を有効にしたらもう一方を無効化する。
    pub fn enable_auto_input_exclusive(&mut self) {
        self.auto_input_enabled = true;
        self.vrchat_enabled = false;
    }

    pub fn enable_vrchat_exclusive(&mut self) {
        self.vrchat_enabled = true;
        self.auto_input_enabled = false;
    }

    /// 翻訳先言語。選んだ値(候補に無ければ先頭)を Grok に渡す表示名に解決する
    pub fn translate_target_lang(&self, selected: &str) -> String {
        let selected = if self.translate_langs.iter().any(|l| l == selected) {
            selected.to_string()
        } else {
            self.translate_langs
                .first()
                .cloned()
                .unwrap_or_else(default_translate_lang_selected)
        };
        lang_display_name(&selected)
    }
}

/// 言語コードは日本語名に、それ以外(自由記述)はそのまま Grok に渡す
pub fn lang_display_name(code: &str) -> String {
    match code {
        "ZH" => "中国語".to_string(),
        "EN" => "英語".to_string(),
        "JA" => "日本語".to_string(),
        other => other.to_string(),
    }
}

/// 設定画面の `/` 区切りテキストから候補リストを作る。空・空白だけなら既定
pub fn parse_translate_langs(text: &str) -> Vec<String> {
    let mut langs: Vec<String> = text
        .split('/')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    langs.dedup();
    if langs.is_empty() {
        default_translate_langs()
    } else {
        langs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.silence_duration_secs, 2.0);
        assert_eq!(config.silence_threshold, 0.01);
        assert!(config.clipboard_enabled);
        assert!(!config.auto_input_enabled);
        assert!(!config.vrchat_enabled);
        assert!(!config.proofread_enabled);
        assert_eq!(config.mode, Mode::Echo);
        assert_eq!(
            config.question_reasoning_effort,
            QuestionReasoningEffort::Medium
        );
    }

    #[test]
    fn test_serde_roundtrip() {
        let config = Config {
            xai_api_key: "secret".to_string(),
            vrchat_enabled: true,
            proofread_enabled: true,
            mode: Mode::Translate,
            ..Default::default()
        };
        let json = serde_json::to_string(&config).unwrap();
        let restored: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(restored.xai_api_key, "secret");
        assert!(restored.vrchat_enabled);
        assert!(restored.proofread_enabled);
        assert_eq!(restored.mode, Mode::Translate);
    }

    #[test]
    fn test_mode_serializes_lowercase() {
        assert_eq!(serde_json::to_string(&Mode::Echo).unwrap(), "\"echo\"");
        assert_eq!(
            serde_json::to_string(&Mode::Translate).unwrap(),
            "\"translate\""
        );
        assert_eq!(
            serde_json::to_string(&Mode::Question).unwrap(),
            "\"question\""
        );
        let photo: Mode = serde_json::from_str("\"photo\"").unwrap();
        assert_eq!(photo, Mode::Question);
        let photo_cap: Mode = serde_json::from_str("\"Photo\"").unwrap();
        assert_eq!(photo_cap, Mode::Question);
    }

    #[test]
    fn test_vrchat_photo_dir_default_and_missing_field() {
        assert_eq!(
            Config::default().vrchat_photo_dir,
            r"C:\Users\cympf\OneDrive\画像\VRChat"
        );
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(
            config.vrchat_photo_dir,
            r"C:\Users\cympf\OneDrive\画像\VRChat"
        );
        let config: Config =
            serde_json::from_str(r#"{"mode":"photo","vrchat_photo_dir":"D:\\shots"}"#).unwrap();
        assert_eq!(config.mode, Mode::Question);
        assert_eq!(config.vrchat_photo_dir, r"D:\shots");
    }

    #[test]
    fn test_photo_mode_migrates_to_question() {
        for raw in [
            r#"{"mode":"photo"}"#,
            r#"{"mode":"Photo"}"#,
            r#"{"mode": "photo", "vrchat_photo_dir": "D:\\shots"}"#,
        ] {
            let config = Config::migrate_and_parse(raw).unwrap();
            assert_eq!(config.mode, Mode::Question, "{}", raw);
        }
        let saved = serde_json::to_string(&Config {
            mode: Mode::Question,
            ..Default::default()
        })
        .unwrap();
        assert!(saved.contains("\"mode\":\"question\""));
        assert!(!saved.contains("\"mode\":\"photo\""));
    }

    #[test]
    fn test_vrchat_photo_recent_secs_default_and_missing_field() {
        assert_eq!(Config::default().vrchat_photo_recent_secs, 20);
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.vrchat_photo_recent_secs, 20);
        let config: Config = serde_json::from_str(r#"{"vrchat_photo_recent_secs":0}"#).unwrap();
        assert_eq!(config.vrchat_photo_recent_secs, 0);
        let config: Config = serde_json::from_str(r#"{"vrchat_photo_recent_secs":45}"#).unwrap();
        assert_eq!(config.vrchat_photo_recent_secs, 45);
    }

    #[test]
    fn test_parse_vrchat_photo_recent_secs() {
        assert_eq!(parse_vrchat_photo_recent_secs("20"), 20);
        assert_eq!(parse_vrchat_photo_recent_secs(" 0 "), 0);
        assert_eq!(parse_vrchat_photo_recent_secs(""), 20);
        assert_eq!(parse_vrchat_photo_recent_secs("abc"), 20);
        assert_eq!(parse_vrchat_photo_recent_secs("-1"), 20);
    }

    #[test]
    fn test_old_config_without_photo_fields_still_loads() {
        let json = r#"{"mode":"question","question_format":"> {source}\nAI> {answer}"}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.mode, Mode::Question);
        assert_eq!(
            config.vrchat_photo_dir,
            r"C:\Users\cympf\OneDrive\画像\VRChat"
        );
        assert_eq!(config.vrchat_photo_recent_secs, 20);
    }

    #[test]
    fn test_load_missing_fields_uses_defaults() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert!(config.clipboard_enabled);
        assert_eq!(config.mode, Mode::Echo);
        assert_eq!(config.translate_format, "{source}/{translated}");
        assert_eq!(config.question_format, "> {source}\nAI> {answer}");
        assert_eq!(config.translate_pending_format, "{source}");
        assert_eq!(config.question_pending_format, "{source}");
    }

    #[test]
    fn test_steamvr_overlay_width_default_and_clamp() {
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.steamvr_overlay_width_m, 1.92);
        assert_eq!(clamp_overlay_width_m(2.0), 2.0);
        assert_eq!(clamp_overlay_width_m(0.0), 0.5);
        assert_eq!(clamp_overlay_width_m(100.0), 6.0);
        assert_eq!(clamp_overlay_width_m(f32::NAN), 1.92);
    }

    #[test]
    fn test_auto_input_and_vrchat_are_mutually_exclusive() {
        let mut config = Config::default();
        config.enable_vrchat_exclusive();
        assert!(config.vrchat_enabled);
        assert!(!config.auto_input_enabled);

        config.enable_auto_input_exclusive();
        assert!(config.auto_input_enabled);
        assert!(!config.vrchat_enabled);
    }

    #[test]
    fn test_translate_target_lang_presets() {
        let mut config = Config::default();
        // 既定は ZH/EN で先頭の ZH が選ばれる
        assert_eq!(config.translate_langs, vec!["ZH", "EN"]);
        assert_eq!(
            config.translate_target_lang(&config.translate_lang_selected),
            "中国語"
        );

        config.translate_lang_selected = "EN".to_string();
        assert_eq!(
            config.translate_target_lang(&config.translate_lang_selected),
            "英語"
        );

        // 自由記述の言語はそのまま Grok に渡す
        config.translate_langs = vec!["ZH".to_string(), "フランス語".to_string()];
        config.translate_lang_selected = "フランス語".to_string();
        assert_eq!(
            config.translate_target_lang(&config.translate_lang_selected),
            "フランス語"
        );

        // 選択が候補に無ければ先頭にフォールバック
        config.translate_lang_selected = "JA".to_string();
        assert_eq!(
            config.translate_target_lang(&config.translate_lang_selected),
            "中国語"
        );
    }

    #[test]
    fn test_parse_translate_langs() {
        assert_eq!(parse_translate_langs("ZH/EN"), vec!["ZH", "EN"]);
        assert_eq!(
            parse_translate_langs(" ZH / EN / 韓国語 "),
            vec!["ZH", "EN", "韓国語"]
        );
        assert_eq!(parse_translate_langs(""), vec!["ZH", "EN"]);
        assert_eq!(parse_translate_langs(" / / "), vec!["ZH", "EN"]);
        assert_eq!(parse_translate_langs("ZH/ZH"), vec!["ZH"]);
    }

    #[test]
    fn test_migrate_old_auto_translate_to_mode() {
        // 0.6 までの「自動翻訳 by Eliza」が ON だった設定は翻訳モードに引き継ぐ
        let json = r#"{"auto_translate_enabled": true, "translate_lang_preset": "CN"}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.mode, Mode::Translate);
        // 旧 CN は ZH に引き継ぐ
        assert_eq!(config.translate_lang_selected, "ZH");
        assert_eq!(
            config.translate_target_lang(&config.translate_lang_selected),
            "中国語"
        );

        // 自由記述 (CUSTOM) だった場合はその文言を引き継ぐ
        let json = r#"{"translate_lang_preset": "CUSTOM", "translate_lang_custom": "フランス語"}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.translate_lang_selected, "フランス語");

        // OFF だった・キーが無い場合はエコー
        let config = Config::migrate_and_parse(r#"{"auto_translate_enabled": false}"#).unwrap();
        assert_eq!(config.mode, Mode::Echo);
        let config = Config::migrate_and_parse("{}").unwrap();
        assert_eq!(config.mode, Mode::Echo);

        // 新しい設定に mode があればそちらを優先
        let json = r#"{"auto_translate_enabled": true, "mode": "question"}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.mode, Mode::Question);
    }

    #[test]
    fn test_migrate_drops_eliza_keys() {
        // 0.6 までの Eliza の設定が残っていても読める。保存からは消える
        let json = r#"{"eliza_enabled": true, "eliza_url": "http://localhost:9096", "eliza_response_to_vrchat_enabled": true}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.mode, Mode::Echo);
        let saved = serde_json::to_string(&config).unwrap();
        assert!(!saved.contains("eliza"));
    }

    #[test]
    fn test_old_osc_mute_key_is_ignored() {
        // 0.5.0 の途中まであった設定(OSC でミュート2回を受ける)。残っていても読める
        let json = r#"{"vrchat_osc_mute_trigger_enabled": true, "vrchat_enabled": false}"#;
        let config: Config = serde_json::from_str(json).unwrap();
        assert!(!config.vrchat_enabled);
        let saved = serde_json::to_string(&config).unwrap();
        assert!(!saved.contains("vrchat_osc_mute_trigger_enabled"));
    }

    #[test]
    fn test_copy_legacy_config_when_new_is_missing() {
        let root = std::env::temp_dir().join(format!(
            "voxtype-cfg-migrate-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_dir = root.join("vrc-companion");
        let new_dir = root.join("voxtype");
        fs::create_dir_all(&old_dir).unwrap();
        fs::write(old_dir.join("config.json"), r#"{"mode":"translate"}"#).unwrap();

        assert!(copy_legacy_config_if_needed(&new_dir, &old_dir).unwrap());
        assert_eq!(
            fs::read_to_string(new_dir.join("config.json")).unwrap(),
            r#"{"mode":"translate"}"#
        );
        // 元は残る
        assert!(old_dir.join("config.json").exists());

        // 既に新しいファイルがあるときは上書きしない
        fs::write(new_dir.join("config.json"), r#"{"mode":"echo"}"#).unwrap();
        fs::write(old_dir.join("config.json"), r#"{"mode":"question"}"#).unwrap();
        assert!(!copy_legacy_config_if_needed(&new_dir, &old_dir).unwrap());
        assert_eq!(
            fs::read_to_string(new_dir.join("config.json")).unwrap(),
            r#"{"mode":"echo"}"#
        );

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_copy_legacy_config_skips_when_old_is_missing() {
        let root = std::env::temp_dir().join(format!(
            "voxtype-cfg-nolegacy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let old_dir = root.join("vrc-companion");
        let new_dir = root.join("voxtype");
        fs::create_dir_all(&old_dir).unwrap();
        assert!(!copy_legacy_config_if_needed(&new_dir, &old_dir).unwrap());
        assert!(!new_dir.join("config.json").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn test_translate_model_mapping() {
        let cases = [
            (
                TranslateModel::Grok420,
                "grok-4.20",
                "grok-4.20-0309-non-reasoning",
                None,
            ),
            (TranslateModel::Grok47, "grok-4.7", "grok-4.7", Some("low")),
            (TranslateModel::Grok45, "grok-4.5", "grok-4.5", Some("low")),
            (TranslateModel::Grok43, "grok-4.3", "grok-4.3", Some("none")),
        ];
        for (i, (m, name, id, effort)) in cases.into_iter().enumerate() {
            assert_eq!(m.display_name(), name);
            assert_eq!(m.model_id(), id);
            assert_eq!(m.reasoning_effort(), effort);
            assert_eq!(TranslateModel::from_display_name(name), Some(m));
            assert_eq!(m.index(), i);
            assert_eq!(TranslateModel::from_index(i as i32), m);
        }
        assert_eq!(TranslateModel::ALL.len(), 4);
    }

    #[test]
    fn test_translate_model_from_index_out_of_range_is_default() {
        assert_eq!(TranslateModel::from_index(-1), TranslateModel::Grok420);
        assert_eq!(TranslateModel::from_index(4), TranslateModel::Grok420);
    }

    #[test]
    fn test_translate_model_default_is_grok420() {
        assert_eq!(Config::default().translate_model, TranslateModel::Grok420);
        let config: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(config.translate_model, TranslateModel::Grok420);
    }

    #[test]
    fn test_translate_model_serde_roundtrip() {
        for m in TranslateModel::ALL {
            let config = Config {
                translate_model: m,
                ..Default::default()
            };
            let json = serde_json::to_string(&config).unwrap();
            assert!(json.contains(&format!("\"translate_model\":\"{}\"", m.display_name())));
            let restored: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(restored.translate_model, m);
        }
    }

    #[test]
    fn test_translate_model_unknown_value_falls_back_to_default() {
        for raw in [
            r#"{"translate_model": "grok-9", "mode": "translate"}"#,
            r#"{"translate_model": "grok-4.20-0309-non-reasoning", "mode": "translate"}"#,
            r#"{"translate_model": 3, "mode": "translate"}"#,
            r#"{"translate_model": null, "mode": "translate"}"#,
        ] {
            let config = Config::migrate_and_parse(raw).unwrap();
            assert_eq!(config.translate_model, TranslateModel::Grok420, "{}", raw);
            // ほかの設定は読めている
            assert_eq!(config.mode, Mode::Translate);
        }
    }

    #[test]
    fn test_question_reasoning_effort_default_and_roundtrip() {
        assert_eq!(
            Config::default().question_reasoning_effort,
            QuestionReasoningEffort::Medium
        );
        let missing = Config::migrate_and_parse(r#"{"mode":"question"}"#).unwrap();
        assert_eq!(
            missing.question_reasoning_effort,
            QuestionReasoningEffort::Medium
        );
        for effort in QuestionReasoningEffort::ALL {
            let config = Config {
                question_reasoning_effort: effort,
                ..Default::default()
            };
            let json = serde_json::to_string(&config).unwrap();
            assert!(json.contains(&format!(
                "\"question_reasoning_effort\":\"{}\"",
                effort.as_str()
            )));
            let restored: Config = serde_json::from_str(&json).unwrap();
            assert_eq!(restored.question_reasoning_effort, effort);
        }
    }

    #[test]
    fn test_question_reasoning_effort_unknown_falls_back_to_medium() {
        for raw in [
            r#"{"question_reasoning_effort":"ultra","mode":"question"}"#,
            r#"{"question_reasoning_effort":"none","mode":"question"}"#,
            r#"{"question_reasoning_effort":3,"mode":"question"}"#,
            r#"{"question_reasoning_effort":null,"mode":"question"}"#,
        ] {
            let config = Config::migrate_and_parse(raw).unwrap();
            assert_eq!(
                config.question_reasoning_effort,
                QuestionReasoningEffort::Medium,
                "{}",
                raw
            );
            assert_eq!(config.mode, Mode::Question);
        }
        let high = Config::migrate_and_parse(r#"{"question_reasoning_effort":"HIGH"}"#).unwrap();
        assert_eq!(
            high.question_reasoning_effort,
            QuestionReasoningEffort::High
        );
    }

    #[test]
    fn test_question_reasoning_effort_cycle() {
        assert_eq!(
            QuestionReasoningEffort::Low.cycle(),
            QuestionReasoningEffort::Medium
        );
        assert_eq!(
            QuestionReasoningEffort::Medium.cycle(),
            QuestionReasoningEffort::High
        );
        assert_eq!(
            QuestionReasoningEffort::High.cycle(),
            QuestionReasoningEffort::Low
        );
        assert_eq!(QuestionReasoningEffort::from_index(0).as_str(), "low");
        assert_eq!(QuestionReasoningEffort::from_index(2).as_str(), "high");
        assert_eq!(
            QuestionReasoningEffort::from_index(9),
            QuestionReasoningEffort::Medium
        );
    }

    /// PC(入力+校正) と VR(VRChat+質問) の 2 つを持つ設定
    fn two_presets() -> (Config, u32, u32) {
        let mut config = Config::migrate_and_parse("{}").unwrap();
        let pc = config.active_preset_id;
        config.edit_preset(pc, "PC", "F9");
        config.enable_auto_input_exclusive();
        config.proofread_enabled = true;
        let vr = config.add_preset("VR", "");
        config.enable_vrchat_exclusive();
        config.proofread_enabled = false;
        config.mode = Mode::Question;
        config.question_reasoning_effort = QuestionReasoningEffort::High;
        (config, pc, vr)
    }

    #[test]
    fn test_old_config_becomes_one_preset_with_same_behavior() {
        let json = r#"{"shortcut_key":"Ctrl+F8","vrchat_enabled":true,"clipboard_enabled":false,
            "proofread_enabled":true,"mode":"translate","translate_lang_selected":"EN",
            "question_reasoning_effort":"high","xai_api_key":"k"}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        assert_eq!(config.presets.len(), 1);
        let p = &config.presets[0];
        assert_eq!(p.name, DEFAULT_PRESET_NAME);
        assert_eq!(p.shortcut_key, "Ctrl+F8");
        assert!(p.vrchat_enabled && !p.clipboard_enabled && p.proofread_enabled);
        assert_eq!(p.mode, Mode::Translate);
        assert_eq!(p.translate_lang_selected, "EN");
        assert_eq!(p.question_reasoning_effort, QuestionReasoningEffort::High);
        // 画面が見る値も、キーとボタンが呼ぶプリセットも今までと同じ
        assert_eq!(config.active_preset(), *p);
        assert_eq!(config.active_preset_id, p.id);
        assert_eq!(config.steamvr_preset_id, p.id);
        assert_eq!(config.xai_api_key, "k");
    }

    #[test]
    fn test_old_shortcut_key_default_and_disabled() {
        let config = Config::migrate_and_parse("{}").unwrap();
        assert_eq!(config.presets[0].shortcut_key, "F9");
        // 空欄(無効)にしていた人には F9 を復活させない
        let config = Config::migrate_and_parse(r#"{"shortcut_key":""}"#).unwrap();
        assert_eq!(config.presets[0].shortcut_key, "");
        assert!(
            !serde_json::to_value(&config)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("shortcut_key")
        );
    }

    #[test]
    fn test_select_preset_switches_settings_and_keeps_edits() {
        let (mut config, pc, vr) = two_presets();
        assert_eq!(config.active_preset_id, vr);
        assert!(config.select_preset(pc));
        assert!(config.auto_input_enabled && !config.vrchat_enabled);
        assert!(config.proofread_enabled);
        assert_eq!(config.mode, Mode::Echo);
        // 選択中のプリセットへの変更は、そのプリセットにだけ残る
        config.mode = Mode::Translate;
        assert!(config.select_preset(vr));
        assert!(config.vrchat_enabled && !config.auto_input_enabled);
        assert_eq!(config.mode, Mode::Question);
        assert_eq!(
            config.question_reasoning_effort,
            QuestionReasoningEffort::High
        );
        assert!(config.select_preset(pc));
        assert_eq!(config.mode, Mode::Translate);
    }

    #[test]
    fn test_select_unknown_preset_does_nothing() {
        let (mut config, _, vr) = two_presets();
        assert!(!config.select_preset(999));
        assert_eq!(config.active_preset_id, vr);
        assert_eq!(config.mode, Mode::Question);
    }

    #[test]
    fn test_presets_survive_save_and_load() {
        let (mut config, pc, vr) = two_presets();
        config.steamvr_preset_id = vr;
        config.select_preset(pc);
        config.clipboard_enabled = false;
        config.store_active();
        let json = serde_json::to_string(&config).unwrap();
        let restored = Config::migrate_and_parse(&json).unwrap();
        assert_eq!(restored.presets, config.presets);
        assert_eq!(restored.active_preset_id, pc);
        assert_eq!(restored.steamvr_preset_id, vr);
        assert!(!restored.clipboard_enabled);
        assert!(restored.preset(vr).unwrap().clipboard_enabled);
    }

    #[test]
    fn test_add_preset_copies_current_settings_without_touching_the_original() {
        let (mut config, pc, vr) = two_presets();
        let id = config.add_preset("翻訳", "F10");
        assert!(id != pc && id != vr);
        assert_eq!(config.active_preset_id, id);
        config.mode = Mode::Translate;
        config.store_active();
        assert_eq!(config.preset(vr).unwrap().mode, Mode::Question);
        assert_eq!(config.preset(id).unwrap().mode, Mode::Translate);
        assert_eq!(config.preset(id).unwrap().shortcut_key, "F10");
        assert!(config.preset(id).unwrap().vrchat_enabled);
    }

    #[test]
    fn test_edit_preset_keeps_its_settings() {
        let (mut config, pc, vr) = two_presets();
        config.edit_preset(vr, "🎧 VR", "F10");
        config.edit_preset(pc, "仕事", "");
        config.store_active();
        assert_eq!(config.preset(vr).unwrap().name, "🎧 VR");
        assert_eq!(config.preset(vr).unwrap().shortcut_key, "F10");
        assert_eq!(config.preset(vr).unwrap().mode, Mode::Question);
        assert_eq!(config.preset(pc).unwrap().name, "仕事");
        assert!(config.preset(pc).unwrap().proofread_enabled);
    }

    #[test]
    fn test_delete_preset_moves_selection_and_steamvr() {
        let (mut config, pc, vr) = two_presets();
        config.steamvr_preset_id = vr;
        assert!(config.delete_preset(vr));
        assert_eq!(config.active_preset_id, pc);
        assert_eq!(config.steamvr_preset_id, pc);
        // 残ったプリセットの中身が読み込まれている
        assert!(config.auto_input_enabled && config.proofread_enabled);
        assert_eq!(config.mode, Mode::Echo);
        // 最後の 1 つは消せない
        assert!(!config.delete_preset(pc));
        assert_eq!(config.presets.len(), 1);
    }

    #[test]
    fn test_delete_other_preset_keeps_unsaved_edits() {
        let (mut config, pc, vr) = two_presets();
        config.clipboard_enabled = false;
        assert!(config.delete_preset(pc));
        assert_eq!(config.active_preset_id, vr);
        assert!(!config.clipboard_enabled);
        assert_eq!(config.mode, Mode::Question);
    }

    #[test]
    fn test_broken_presets_are_repaired() {
        let json = r#"{"mode":"translate","active_preset_id":77,"steamvr_preset_id":88,
            "presets":[{"id":2,"name":"A","mode":"question"},{"id":2,"name":" "},{"name":"C"}]}"#;
        let config = Config::migrate_and_parse(json).unwrap();
        let mut ids: Vec<u32> = config.presets.iter().map(|p| p.id).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 3);
        assert!(!ids.contains(&0));
        assert_eq!(config.presets[1].name, "プリセット 2");
        assert_eq!(config.active_preset_id, config.presets[0].id);
        assert_eq!(config.steamvr_preset_id, config.presets[0].id);
        // 選択中のプリセットの中身が優先
        assert_eq!(config.mode, Mode::Question);

        // 空の一覧でも今の設定から 1 つ作る
        let config = Config::migrate_and_parse(r#"{"mode":"translate","presets":[]}"#).unwrap();
        assert_eq!(config.presets.len(), 1);
        assert_eq!(config.mode, Mode::Translate);
    }

    #[test]
    fn test_switching_presets_during_a_recording_keeps_its_destination() {
        let (mut config, pc, vr) = two_presets();
        // VR で録音を始めたあと、中身を変えてから PC に切り替える
        let recording = config.active_preset_id;
        config.proofread_enabled = true;
        assert!(config.preset_now(recording).proofread_enabled);
        config.select_preset(pc);
        let p = config.preset_now(recording);
        assert_eq!(p.id, vr);
        assert!(p.vrchat_enabled && !p.auto_input_enabled);
        assert!(p.proofread_enabled);
        assert_eq!(p.mode, Mode::Question);
        // 録音中に消されたら選択中のものを使う
        config.delete_preset(vr);
        assert_eq!(config.preset_now(recording).id, pc);
    }

    #[test]
    fn test_preset_needs_llm() {
        let (mut config, pc, _) = two_presets();
        assert!(config.active_preset().needs_llm());
        config.select_preset(pc);
        assert!(config.active_preset().needs_llm());
        config.proofread_enabled = false;
        assert!(!config.active_preset().needs_llm());
    }
}
