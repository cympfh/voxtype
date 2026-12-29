#![cfg_attr(windows, windows_subsystem = "windows")]

mod applog;
mod audio;
mod avatar_buttons;
mod config;
mod integrations;
mod steamvr;
mod tray;

slint::include_modules!();

use audio::AudioRecorder;
use audio::speech_to_text::SpeechToTextClient;
use avatar_buttons::{AvatarButton, ParamType, ToggleStates};
use config::{Config, Mode, Preset, QuestionReasoningEffort};
use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use integrations::updater::ReleaseInfo;
use integrations::{auto_input, grok, updater, vrchat, vrchat_photo};
use slint::Model;
use std::cell::RefCell;
use std::rc::Rc;
use std::str::FromStr;
use std::sync::mpsc::{Receiver, channel};
use std::time::Instant;
use steamvr::{OverlayAction, OverlayHandle, OverlaySnapshot};
use tokio::sync::mpsc::UnboundedReceiver;

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    // 見た目の確認用: SteamVR なしでオーバーレイを BMP に書き出して終わる
    #[cfg(windows)]
    {
        if let Some(i) = args.iter().position(|a| a == "--dump-overlay") {
            let prefix = args.get(i + 1).map(String::as_str).unwrap_or("overlay");
            if let Err(e) = steamvr::dump_overlay(prefix) {
                crate::log!("--dump-overlay 失敗: {}", e);
                std::process::exit(1);
            }
            return Ok(());
        }
    }
    // 実機確認用: 最新写真を付けて Grok に聞き、結果を標準出力へ出して終わる
    if let Some(i) = args.iter().position(|a| a == "--photo-question") {
        let prompt = args.get(i + 1).map(String::as_str).unwrap_or("");
        match run_photo_question_cli(prompt) {
            Ok(()) => return Ok(()),
            Err(e) => {
                eprintln!("{}", e);
                std::process::exit(1);
            }
        }
    }
    updater::finish_update(&args);
    applog::init();
    applog::install_panic_hook();
    crate::log!("[App] voxtype {} 起動", env!("CARGO_PKG_VERSION"));

    // Windows 11 標準の見た目に寄せる(ウィンドウ生成より前に決める)
    // SAFETY: まだスレッドを立てていない main の先頭でのみ呼ぶ
    unsafe { std::env::set_var("SLINT_STYLE", "fluent") };

    let config = Config::load();
    let window = MainWindow::new()?;
    let app = Rc::new(RefCell::new(App::new(config)));

    // 初期値を UI に流す
    {
        let app = app.borrow();
        app.sync_config_to_ui(&window);
        app.sync_display_to_ui(&window);
        let devices: Vec<slint::SharedString> = app
            .available_devices
            .iter()
            .cloned()
            .map(Into::into)
            .collect();
        window.set_devices(slint::ModelRc::new(slint::VecModel::from(devices)));
        window.set_device_index(app.selected_device_index as i32);
        window.set_silence_duration(app.config.silence_duration_secs);
        window.set_silence_threshold(app.config.silence_threshold);
        window.set_app_version(env!("CARGO_PKG_VERSION").into());
    }

    wire_callbacks(&window, &app);

    // 録音の無音検知・チャネルの poll を回すタイマー。
    // VR の中でデスクトップ画面を見ていない間も状態を更新し続けるために常時回す
    // (egui 版の request_repaint_after(100ms) と同じ役割)
    let timer = slint::Timer::default();
    {
        let app = app.clone();
        let weak = window.as_weak();
        timer.start(
            slint::TimerMode::Repeated,
            std::time::Duration::from_millis(50),
            move || {
                let Some(window) = weak.upgrade() else { return };
                app.borrow_mut().tick(&window);
            },
        );
    }

    let tray = VoxtypeTray::new()?;
    {
        let mut app = app.borrow_mut();
        app.tray = Some(tray.as_weak());
    }
    {
        let window_weak = window.as_weak();
        let app = app.clone();
        tray.on_show_window(move || {
            let Some(window) = window_weak.upgrade() else {
                return;
            };
            app.borrow_mut()
                .apply_desktop(tray::DesktopEvent::RestoreRequested, &window);
        });
    }
    {
        let window_weak = window.as_weak();
        let app = app.clone();
        tray.on_exit_app(move || {
            if let Some(window) = window_weak.upgrade() {
                app.borrow_mut()
                    .apply_desktop(tray::DesktopEvent::CloseRequested, &window);
            } else {
                app.borrow().hide_tray_and_quit();
            }
        });
    }
    {
        let app = app.clone();
        let window_for_close = window.as_weak();
        window.window().on_close_requested(move || {
            if let Some(window) = window_for_close.upgrade() {
                app.borrow_mut()
                    .apply_desktop(tray::DesktopEvent::CloseRequested, &window);
            } else {
                let _ = slint::quit_event_loop();
            }
            slint::CloseRequestResponse::HideWindow
        });
    }
    if let Err(e) = tray.show() {
        crate::log!("トレイアイコンを出せない: {}", e);
    }

    window.run()
}

/// 無音/発話の自動キャリブレーションの進行状態
struct Calibration {
    recorder: AudioRecorder,
    /// チャンク受信側。drop されると送信が詰まるので保持だけする
    _rx: tokio::sync::mpsc::UnboundedReceiver<Vec<f32>>,
    /// 0=無音(5秒), 1=発話(5秒), 2=無音(5秒)
    phase: u8,
    phase_start: Instant,
    noise_samples: Vec<f32>,
    speech_samples: Vec<f32>,
    /// フェーズ2終了時に計算した推奨 threshold
    new_threshold: Option<f32>,
    /// フェーズ3でレベルが threshold を下回るまでの秒数(発話の尾ひれ)
    tail_secs: Option<f32>,
}

const CALIB_PHASE_SECS: f32 = 5.0;

fn percentile(samples: &[f32], q: f32) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mut v = samples.to_vec();
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = ((v.len() - 1) as f32 * q).round() as usize;
    v[idx]
}

pub enum TranscriptionMessage {
    Partial(String),
    Success(String),
    Error(String),
}

/// 設定ページの「最新版をチェック」ボタン1つが兼ねる状態
enum UpdateState {
    Idle,
    Checking,
    CheckFailed,
    UpToDate,
    Available(ReleaseInfo),
    Downloading,
    DownloadFailed,
    ReadyToRestart,
    RestartFailed,
}

enum UpdateEvent {
    /// Ok(Some) なら更新あり、Ok(None) なら既に最新
    Checked(Result<Option<ReleaseInfo>, String>),
    Downloaded(Result<std::path::PathBuf, String>),
}

/// 認識が終わった 1 回分の発話。加工している間にプリセットを切り替えたり
/// 次の録音を始めたりしても、送り先と元の文が入れ替わらないように控えておく
struct OutputJob {
    preset: Preset,
    /// 認識結果。加工に失敗したらこれをそのまま出す
    source: String,
}

/// UpdateState → ボタンのラベル
fn update_button_label(state: &UpdateState) -> &str {
    match state {
        UpdateState::Idle => "最新版をチェック",
        UpdateState::Checking => "確認中",
        UpdateState::CheckFailed => "最新版の確認に失敗しました",
        UpdateState::UpToDate => "既に最新版です",
        UpdateState::Available(_) => "最新版があります",
        UpdateState::Downloading => "更新中...",
        UpdateState::DownloadFailed => "ダウンロードに失敗しました",
        UpdateState::ReadyToRestart => "再起動しますか?",
        UpdateState::RestartFailed => "更新の適用に失敗しました",
    }
}

struct App {
    config: Config,
    is_recording: bool,
    is_transcribing: bool,
    audio_recorder: Option<AudioRecorder>,
    transcribed_text: String,
    /// 加工後の出力(フォーマット済み。未加工なら認識結果そのまま)
    processed_output: String,
    status_message: String,

    transcription_receiver: Option<UnboundedReceiver<TranscriptionMessage>>,
    tokio_runtime: Option<tokio::runtime::Runtime>,
    /// Grok の加工(校正/翻訳/質問)の結果を受け取る
    process_receiver: Option<Receiver<Result<String, String>>>,
    /// 質問モードの SSE 進捗
    progress_receiver: Option<Receiver<String>>,
    /// VRChat へ出す進捗の最新文。2 秒制限で送れなかった分を tick で再送する
    pending_vrchat_progress: Option<String>,
    progress_gate: vrchat::ChatboxProgressGate,
    steamvr_overlay: Option<OverlayHandle>,

    /// A/B/X/Y の今のオン/オフ(起動時はすべてオフ)
    avatar_states: ToggleStates,
    /// A/B/X/Y の設定の窓。開いている間だけ持つ
    avatar_window: Option<AvatarWindow>,

    available_devices: Vec<String>,
    selected_device_index: usize,

    /// オーバーレイ側から config が変わったら true。次の tick で UI に流す
    ui_config_dirty: bool,

    /// 録音開始/停止のグローバルショートカット
    hotkey_manager: Option<GlobalHotKeyManager>,
    /// 登録できたショートカットキーと、それが呼ぶプリセットの id
    registered_hotkeys: Vec<(HotKey, u32)>,

    /// 今の(または最後の)録音を始めたときのプリセットの id。
    /// 録音中に選択を切り替えても、その録音の加工と送り先は変えない
    recording_preset_id: u32,
    /// 無音で自動停止した時刻
    auto_stopped_at: Option<Instant>,
    /// 加工中・出力中の発話
    job: OutputJob,
    /// 編集ページで開いているプリセット。None なら新規
    editing_preset: Option<u32>,

    /// 実行中の自動キャリブレーション
    calibration: Option<Calibration>,

    /// デスクトップ窓がタスクバー上かトレイに入っているか
    desktop: tray::DesktopState,
    /// タスクトレイのアイコン。終了時に隠すために持つ
    tray: Option<slint::Weak<VoxtypeTray>>,

    /// 質問モードで最近の写真があるときの表示
    photo_label: String,
    /// 最近写真ラベルの裏取り。tick を止めない
    photo_label_rx: Option<Receiver<String>>,
    last_photo_refresh: Option<Instant>,
    last_photo_watch: bool,

    /// 設定ページの自己アップデートボタンの状態
    update_state: UpdateState,
    update_receiver: Option<Receiver<UpdateEvent>>,
    /// ダウンロード済みの新しい exe (current_exe と同じフォルダの `voxtype.exe.update`)
    update_download_path: Option<std::path::PathBuf>,
}

impl App {
    fn new(config: Config) -> Self {
        let mut available_devices = audio::get_input_devices().unwrap_or_else(|e| {
            crate::log!("Failed to get input devices: {}", e);
            vec![]
        });
        available_devices.insert(0, "デフォルト".to_string());

        let selected_device_index = config
            .input_device_name
            .as_ref()
            .and_then(|name| available_devices.iter().position(|d| d == name))
            .unwrap_or(0);

        let steamvr_overlay = steamvr::start(
            OverlaySnapshot::from_config(&config, false, "", "", &ToggleStates::default()),
            config.steamvr_overlay_width_m,
        );

        let recording_preset_id = config.active_preset_id;
        let job = OutputJob {
            preset: config.active_preset(),
            source: String::new(),
        };
        let mut app = Self {
            config,
            is_recording: false,
            is_transcribing: false,
            audio_recorder: None,
            transcribed_text: String::new(),
            processed_output: String::new(),
            status_message: String::new(),
            transcription_receiver: None,
            tokio_runtime: None,
            process_receiver: None,
            progress_receiver: None,
            pending_vrchat_progress: None,
            progress_gate: vrchat::ChatboxProgressGate::new(),
            steamvr_overlay,
            avatar_states: ToggleStates::default(),
            avatar_window: None,
            available_devices,
            selected_device_index,
            ui_config_dirty: false,
            hotkey_manager: None,
            registered_hotkeys: Vec::new(),
            recording_preset_id,
            auto_stopped_at: None,
            job,
            editing_preset: None,
            calibration: None,
            desktop: tray::DesktopState::Shown,
            tray: None,
            photo_label: String::new(),
            photo_label_rx: None,
            last_photo_refresh: None,
            last_photo_watch: false,
            update_state: UpdateState::Idle,
            update_receiver: None,
            update_download_path: None,
        };
        app.register_shortcuts();
        app
    }

    /// 自動キャリブレーションの開始/中止(設定ページのボタン)
    fn toggle_calibration(&mut self, window: &MainWindow) {
        if self.calibration.is_some() {
            self.calibration = None;
            window.set_calib_active(false);
            window.set_calib_guide("中止しました".into());
            window.set_level(0.0);
            return;
        }
        if self.is_recording {
            window.set_calib_guide("録音中はキャリブレーションできません".into());
            return;
        }
        let idx = window.get_device_index().max(0) as usize;
        let device_name = if idx == 0 {
            None
        } else {
            self.available_devices.get(idx).cloned()
        };
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut recorder = AudioRecorder::new(0.0);
        if let Err(e) = recorder.start_recording(device_name.as_deref(), tx) {
            window.set_calib_guide(format!("マイクを開けません: {}", e).into());
            return;
        }
        self.calibration = Some(Calibration {
            recorder,
            _rx: rx,
            phase: 0,
            phase_start: Instant::now(),
            noise_samples: Vec::new(),
            speech_samples: Vec::new(),
            new_threshold: None,
            tail_secs: None,
        });
        window.set_calib_active(true);
    }

    /// キャリブレーションの採取とフェーズ進行。tick から毎回呼ぶ
    fn tick_calibration(&mut self, window: &MainWindow) {
        let Some(calib) = &mut self.calibration else {
            return;
        };
        let level = calib.recorder.get_max_amplitude();
        let elapsed = calib.phase_start.elapsed().as_secs_f32();
        let remaining = (CALIB_PHASE_SECS - elapsed).max(0.0).ceil();
        match calib.phase {
            0 => {
                calib.noise_samples.push(level);
                window.set_calib_guide(
                    format!("① 無音のまま待ってください… あと {:.0} 秒", remaining).into(),
                );
            }
            1 => {
                calib.speech_samples.push(level);
                window
                    .set_calib_guide(format!("② 話してください… あと {:.0} 秒", remaining).into());
            }
            _ => {
                if calib.tail_secs.is_none()
                    && let Some(t) = calib.new_threshold
                    && level < t
                {
                    calib.tail_secs = Some(elapsed);
                }
                window.set_calib_guide(
                    format!("③ もう一度無音にしてください… あと {:.0} 秒", remaining).into(),
                );
            }
        }
        window.set_level(level);
        if let Some(t) = calib.new_threshold {
            window.set_level_below_threshold(level < t);
        }

        if elapsed < CALIB_PHASE_SECS {
            return;
        }
        match calib.phase {
            0 => {
                calib.phase = 1;
                calib.phase_start = Instant::now();
            }
            1 => {
                let noise = percentile(&calib.noise_samples, 0.95);
                let speech = percentile(&calib.speech_samples, 0.50);
                // 無音と発話の幾何平均を推奨 threshold とする
                let t = (noise * speech).sqrt().clamp(0.001, 0.3);
                calib.new_threshold = Some(t);
                calib.phase = 2;
                calib.phase_start = Instant::now();
            }
            _ => self.finish_calibration(window),
        }
    }

    /// 採取結果から推奨値をスライダーに反映する(config への確定は保存ボタン)
    fn finish_calibration(&mut self, window: &MainWindow) {
        let Some(calib) = self.calibration.take() else {
            return;
        };
        drop(calib.recorder);
        let threshold = calib.new_threshold.unwrap_or(self.config.silence_threshold);
        let duration = (calib.tail_secs.unwrap_or(0.5) + 0.5).clamp(0.5, 3.0);
        window.set_silence_threshold(threshold);
        window.set_silence_duration(duration);
        window.set_calib_active(false);
        window.set_level(0.0);
        let noise = percentile(&calib.noise_samples, 0.95);
        let speech = percentile(&calib.speech_samples, 0.50);
        if speech < noise * 1.5 {
            window.set_calib_guide(
                format!(
                    "声が小さいか検出できませんでした。暫定値 Threshold={:.3} / Duration={:.1}秒 を入れたのでスライダーで調整し、保存してください",
                    threshold, duration
                )
                .into(),
            );
        } else {
            window.set_calib_guide(
                format!(
                    "完了。推奨値 Threshold={:.3} / Duration={:.1}秒 を入れました。保存してください",
                    threshold, duration
                )
                .into(),
            );
        }
    }

    /// 各プリセットのショートカットキーを登録し直す。登録できなかったら画面に出す
    fn register_shortcuts(&mut self) {
        if let Some(manager) = &self.hotkey_manager {
            for (hotkey, _) in &self.registered_hotkeys {
                let _ = manager.unregister(*hotkey);
            }
        }
        self.registered_hotkeys.clear();
        let wanted: Vec<(u32, String)> = self
            .config
            .presets
            .iter()
            .map(|p| (p.id, p.shortcut_key.trim().to_string()))
            .filter(|(_, key)| !key.is_empty())
            .collect();
        if wanted.is_empty() {
            return;
        }
        if self.hotkey_manager.is_none() {
            match GlobalHotKeyManager::new() {
                Ok(m) => self.hotkey_manager = Some(m),
                Err(e) => {
                    crate::log!("ホットキーマネージャの作成に失敗: {}", e);
                    return;
                }
            }
        }
        let manager = self.hotkey_manager.as_ref().unwrap();
        let mut failed: Vec<String> = Vec::new();
        for (id, key) in wanted {
            let result = HotKey::from_str(&key)
                .map_err(|e| e.to_string())
                .and_then(|h| manager.register(h).map(|_| h).map_err(|e| e.to_string()));
            match result {
                Ok(hotkey) => self.registered_hotkeys.push((hotkey, id)),
                Err(e) => {
                    crate::log!("ショートカット {} の登録に失敗: {}", key, e);
                    failed.push(key);
                }
            }
        }
        if !failed.is_empty() {
            self.status_message = format!(
                "⚠ ショートカットキー {} を登録できません(ほかで使用中の可能性)",
                failed.join(", ")
            );
        }
    }

    /// プリセットを切り替える。保存と画面への反映は呼び出し側でする
    fn select_preset(&mut self, id: u32) {
        if self.config.active_preset_id != id && self.config.select_preset(id) {
            self.invalidate_photo_label();
        }
    }

    /// 録音を始める。加工と送り先は、このときの選択中のプリセットに固定する
    fn begin_recording(&mut self) {
        self.recording_preset_id = self.config.active_preset_id;
        self.is_recording = true;
        self.on_start_recording();
    }

    /// 今の操作は「止めるつもりが、自動停止に先を越された」ものか。
    /// そのまま録音を始めると、認識中の発話が捨てられる
    fn is_late_stop(&self) -> bool {
        let late = !self.is_recording && within_late_stop(self.auto_stopped_at, Instant::now());
        if late {
            crate::log!("自動停止の直後なので、録音の開始/停止の操作を無視した");
        }
        late
    }

    /// 録音の開始/停止をトグルする(録音ボタンとショートカットの共通処理)
    fn toggle_recording(&mut self, window: &MainWindow) {
        if self.is_late_stop() {
            return;
        }
        if self.is_recording {
            self.is_recording = false;
            self.on_stop_recording();
        } else {
            self.begin_recording();
        }
        self.push_steamvr_snapshot();
        self.sync_display_to_ui(window);
    }

    /// ショートカットキー。録音中ならどのキーでも止め、そうでなければそのキーのプリセットで始める
    fn on_shortcut(&mut self, preset_id: u32, window: &MainWindow) {
        if self.is_late_stop() {
            return;
        }
        if !self.is_recording {
            self.select_preset(preset_id);
            self.persist_and_push(window);
        }
        self.toggle_recording(window);
    }

    /// 50ms ごとに呼ばれる。チャネルの回収・無音の自動停止・UI への反映をまとめてやる
    fn tick(&mut self, window: &MainWindow) {
        // グローバルショートカットのイベントを回収
        {
            let mut pressed = None;
            while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
                if event.state == HotKeyState::Pressed
                    && let Some((_, id)) = self
                        .registered_hotkeys
                        .iter()
                        .find(|(h, _)| h.id() == event.id)
                {
                    pressed = Some(*id);
                }
            }
            if let Some(id) = pressed {
                crate::log!("ショートカットキーで録音をトグル (プリセット {})", id);
                self.on_shortcut(id, window);
            }
        }

        self.tick_calibration(window);
        self.tick_photo_label();

        // 最小化されたらタスクバーから消してトレイへ
        if window.window().is_minimized() {
            self.apply_desktop(tray::DesktopEvent::Minimized, window);
        }

        if let Some(overlay) = &self.steamvr_overlay
            && overlay.exit_requested()
        {
            self.exit_with_steamvr();
            return;
        }

        // 質問モードの進捗。最終結果より先に反映する
        if let Some(receiver) = &self.progress_receiver {
            let updates: Vec<String> = receiver.try_iter().collect();
            if !updates.is_empty() {
                for msg in updates {
                    self.apply_question_progress(&msg);
                }
                self.push_steamvr_snapshot();
            }
        }
        self.flush_vrchat_progress();

        // Grok の加工結果を受け取る
        if let Some(ref receiver) = self.process_receiver
            && let Ok(result) = receiver.try_recv()
        {
            match result {
                Ok(output) => {
                    self.processed_output = output.clone();
                    self.dispatch_output(&output);
                    self.status_message = "完了".to_string();
                }
                Err(e) => {
                    crate::log!("Grok error: {}", e);
                    self.status_message = format!("Grok の処理に失敗: {}", e);
                    // 失敗したときは認識結果をそのまま出力する
                    let raw = self.job.source.clone();
                    self.processed_output = raw.clone();
                    self.dispatch_output(&raw);
                }
            }
            self.process_receiver = None;
            self.progress_receiver = None;
            self.pending_vrchat_progress = None;
            self.push_steamvr_snapshot();
        }

        // 自己アップデートのチェック/ダウンロード結果
        if let Some(ref receiver) = self.update_receiver
            && let Ok(event) = receiver.try_recv()
        {
            self.update_receiver = None;
            match event {
                UpdateEvent::Checked(Ok(Some(release))) => {
                    self.update_state = UpdateState::Available(release);
                }
                UpdateEvent::Checked(Ok(None)) => {
                    self.update_state = UpdateState::UpToDate;
                }
                UpdateEvent::Checked(Err(e)) => {
                    crate::log!("最新版の確認に失敗: {}", e);
                    self.update_state = UpdateState::CheckFailed;
                }
                UpdateEvent::Downloaded(Ok(path)) => {
                    self.update_download_path = Some(path);
                    self.update_state = UpdateState::ReadyToRestart;
                }
                UpdateEvent::Downloaded(Err(e)) => {
                    crate::log!("更新のダウンロードに失敗: {}", e);
                    self.update_state = UpdateState::DownloadFailed;
                }
            }
        }

        // オーバーレイからのアクション
        let steamvr_actions: Vec<OverlayAction> = self
            .steamvr_overlay
            .as_ref()
            .map(|overlay| overlay.action_rx.try_iter().collect())
            .unwrap_or_default();
        if !steamvr_actions.is_empty() {
            for action in steamvr_actions {
                self.apply_steamvr_action(action);
            }
            if let Err(e) = self.config.save() {
                crate::log!("Failed to save config: {}", e);
            }
            self.push_steamvr_snapshot();
            self.ui_config_dirty = true;
        }

        // 文字起こしの途中経過・結果
        if let Some(receiver) = &mut self.transcription_receiver
            && let Ok(message) = receiver.try_recv()
        {
            match message {
                TranscriptionMessage::Partial(text) => {
                    self.transcribed_text = text;
                    self.push_steamvr_snapshot();
                }
                TranscriptionMessage::Success(text) => {
                    self.transcribed_text = text;
                    self.on_transcription_success();
                }
                TranscriptionMessage::Error(error) => {
                    self.status_message = format!("Transcription failed: {}", error);
                    self.is_transcribing = false;
                    self.transcription_receiver = None;
                    if let Some(rt) = self.tokio_runtime.take() {
                        rt.shutdown_background();
                    }
                }
            }
        }

        // 無音が続いたら録音停止
        if self.is_recording
            && let Some(recorder) = &self.audio_recorder
            && recorder.is_silent(self.config.silence_duration_secs)
        {
            self.is_recording = false;
            self.auto_stopped_at = Some(Instant::now());
            self.on_stop_recording();
            self.push_steamvr_snapshot();
        }

        if self.ui_config_dirty {
            self.sync_config_to_ui(window);
            self.ui_config_dirty = false;
        }
        self.sync_display_to_ui(window);
    }

    fn on_start_recording(&mut self) {
        self.status_message = format!(
            "録音中「{}」... 話してください",
            self.config.active_preset().name
        );

        let mut recorder = AudioRecorder::new(self.config.silence_threshold);
        let (chunk_tx, chunk_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<f32>>();
        let device_name = self.config.input_device_name.as_deref();

        match recorder.start_recording(device_name, chunk_tx) {
            Ok(_) => {
                integrations::sound::play_start();
                let sample_rate = recorder.get_sample_rate();
                self.audio_recorder = Some(recorder);

                if self.config.xai_api_key.is_empty() {
                    self.status_message =
                        "Recording... (Set xAI API key in Settings to enable transcription)"
                            .to_string();
                } else {
                    self.start_streaming_transcription(sample_rate, chunk_rx);
                }
            }
            Err(e) => {
                self.status_message = format!("Error: {}", e);
                self.is_recording = false;
            }
        }
    }

    fn on_stop_recording(&mut self) {
        if let Some(mut recorder) = self.audio_recorder.take() {
            recorder.stop_recording();
        }
        integrations::sound::play_stop();
        self.status_message = if self.is_transcribing {
            "Transcribing...".to_string()
        } else {
            "Recording stopped.".to_string()
        };
    }

    /// 設定ページの自己アップデートボタン。今の update_state によって
    /// 「再チェック」「ダウンロード開始」「再起動」のどれかに分岐する
    fn on_update_button_clicked(&mut self) {
        match &self.update_state {
            UpdateState::Idle
            | UpdateState::UpToDate
            | UpdateState::CheckFailed
            | UpdateState::DownloadFailed
            | UpdateState::RestartFailed => {
                self.start_check_update();
            }
            UpdateState::Checking | UpdateState::Downloading => {}
            UpdateState::Available(release) => {
                self.start_download_update(release.clone());
            }
            UpdateState::ReadyToRestart => {
                self.restart_with_update();
            }
        }
    }

    fn start_check_update(&mut self) {
        self.update_state = UpdateState::Checking;
        let (tx, rx) = channel::<UpdateEvent>();
        std::thread::spawn(move || {
            let result = updater::fetch_latest_release().map(|release| {
                if updater::is_newer(env!("CARGO_PKG_VERSION"), &release.version) {
                    Some(release)
                } else {
                    None
                }
            });
            let _ = tx.send(UpdateEvent::Checked(result));
        });
        self.update_receiver = Some(rx);
    }

    fn start_download_update(&mut self, release: ReleaseInfo) {
        self.update_state = UpdateState::Downloading;
        let (tx, rx) = channel::<UpdateEvent>();
        std::thread::spawn(move || {
            let result = (|| {
                let current_exe = std::env::current_exe()
                    .map_err(|e| format!("実行ファイルの場所が分かりません: {}", e))?;
                let dest = current_exe.with_file_name("voxtype.exe.update");
                updater::download_exe(&release, &dest)?;
                Ok(dest)
            })();
            let _ = tx.send(UpdateEvent::Downloaded(result));
        });
        self.update_receiver = Some(rx);
    }

    fn restart_with_update(&mut self) {
        let Some(new_exe) = self.update_download_path.clone() else {
            return;
        };
        let current_exe = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                crate::log!("実行ファイルの場所が分かりません: {}", e);
                self.update_state = UpdateState::RestartFailed;
                return;
            }
        };
        if let Err(e) = updater::apply_update_and_restart(&current_exe, &new_exe) {
            crate::log!("自己アップデートの適用に失敗: {}", e);
            self.update_state = UpdateState::RestartFailed;
            return;
        }
        std::process::exit(0);
    }

    /// SteamVR が終わってアプリごと閉じるとき。録音を止め(文字起こしの結果は待たない)、
    /// ログを書き切ってから終了する
    fn exit_with_steamvr(&mut self) {
        crate::log!("[App] SteamVR が終わったので終了する");
        if let Some(mut recorder) = self.audio_recorder.take() {
            recorder.stop_recording();
        }
        self.is_recording = false;
        self.transcription_receiver = None;
        if let Some(rt) = self.tokio_runtime.take() {
            // 文字起こしの通信の終わりを待たずに閉じる(UI スレッドを止めない)
            rt.shutdown_background();
        }
        use std::io::Write;
        let _ = std::io::stdout().flush();
        let _ = std::io::stderr().flush();
        self.hide_tray_and_quit();
    }

    /// トレイの「表示」・最小化・閉じる/終了を、状態機械を通して窓へ反映する
    fn apply_desktop(&mut self, event: tray::DesktopEvent, window: &MainWindow) {
        let (next, action) = tray::handle_desktop(self.desktop, event);
        match action {
            tray::DesktopAction::None => {
                self.desktop = next;
            }
            tray::DesktopAction::HideToTray => match window.hide() {
                Ok(()) => {
                    self.desktop = next;
                    crate::log!("[App] ウィンドウをトレイにしまった");
                }
                Err(e) => crate::log!("トレイへの退避に失敗: {}", e),
            },
            tray::DesktopAction::RestoreWindow => {
                window.window().set_minimized(false);
                match window.show() {
                    Ok(()) => self.desktop = next,
                    Err(e) => crate::log!("ウィンドウの再表示に失敗: {}", e),
                }
            }
            tray::DesktopAction::Quit => {
                self.desktop = next;
                self.hide_tray_and_quit();
            }
        }
    }

    fn hide_tray_and_quit(&self) {
        if let Some(tray) = self.tray.as_ref().and_then(|w| w.upgrade()) {
            let _ = tray.hide();
        }
        let _ = slint::quit_event_loop();
    }

    fn start_streaming_transcription(
        &mut self,
        sample_rate: u32,
        chunk_rx: tokio::sync::mpsc::UnboundedReceiver<Vec<f32>>,
    ) {
        let (msg_tx, msg_rx) = tokio::sync::mpsc::unbounded_channel::<TranscriptionMessage>();
        self.transcription_receiver = Some(msg_rx);
        self.is_transcribing = true;

        let api_key = self.config.xai_api_key.clone();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime");

        rt.spawn(async move {
            let client = SpeechToTextClient::new(api_key);
            if let Err(e) = client
                .stream_transcribe(sample_rate, chunk_rx, msg_tx.clone())
                .await
            {
                let _ = msg_tx.send(TranscriptionMessage::Error(e.to_string()));
            }
        });

        self.tokio_runtime = Some(rt);
    }

    fn on_transcription_success(&mut self) {
        let text = self.transcribed_text.clone();
        self.status_message = "認識完了".to_string();
        self.is_transcribing = false;
        self.transcription_receiver = None;
        if let Some(rt) = self.tokio_runtime.take() {
            rt.shutdown_background();
        }

        let preset = self.config.preset_now(self.recording_preset_id);
        self.job = OutputJob {
            preset: preset.clone(),
            source: text.clone(),
        };

        if text.is_empty() || !preset.needs_llm() {
            self.processed_output = text.clone();
            self.dispatch_output(&text);
        } else if self.config.xai_api_key.is_empty() {
            crate::log!("xAI API key が無いので加工をスキップしてそのまま出力する");
            self.status_message = "⚠ xAI API key 未設定。加工せず出力しました".to_string();
            self.processed_output = text.clone();
            self.dispatch_output(&text);
        } else {
            let api_key = self.config.xai_api_key.clone();
            let mode = preset.mode;
            let proofread = preset.proofread_enabled;
            let target_lang = self
                .config
                .translate_target_lang(&preset.translate_lang_selected);
            let translate_model = self.config.translate_model;
            let translate_format = self.config.translate_format.clone();
            let question_format = self.config.question_format.clone();
            let photo_dir = self.config.vrchat_photo_dir.clone();
            let photo_recent_secs = self.config.vrchat_photo_recent_secs;
            let question_effort = preset.question_reasoning_effort;
            let raw = text;
            // 翻訳・質問モードでは結果を待たず、まずソースを VRChat へ送る。
            // 結果が来たらフォーマット済みの文でもう一度送り直す(chatbox は上書き表示)
            if preset.vrchat_enabled && mode != Mode::Echo {
                let pending_format = match mode {
                    Mode::Translate => &self.config.translate_pending_format,
                    _ => &self.config.question_pending_format,
                };
                let pending = grok::render_template(pending_format, &raw, "", "");
                if !pending.is_empty() {
                    let client = vrchat::VRChatClient::new();
                    if let Err(e) = client.send_message(&pending) {
                        crate::log!("VRChat OSC error (pending): {}", e);
                    }
                }
            }
            let (tx, rx) = channel::<Result<String, String>>();
            let (progress_tx, progress_rx) = channel::<String>();
            let question_mode = mode == Mode::Question;
            std::thread::spawn(move || {
                let result = (|| {
                    let client = grok::GrokClient::new(api_key);
                    match mode {
                        // 校正のみ
                        Mode::Echo => client.correct(&raw),
                        Mode::Translate => {
                            let source = if proofread {
                                client.correct(&raw)?
                            } else {
                                raw
                            };
                            let translated =
                                client.translate(translate_model, &target_lang, &source)?;
                            Ok(grok::render_template(
                                &translate_format,
                                &source,
                                &translated,
                                "",
                            ))
                        }
                        Mode::Question => {
                            let source = if proofread {
                                client.correct(&raw)?
                            } else {
                                raw
                            };
                            let progress_tx = progress_tx.clone();
                            let answer = question_with_optional_photo(
                                &client,
                                &source,
                                &photo_dir,
                                photo_recent_secs,
                                question_effort,
                                |msg| {
                                    let _ = progress_tx.send(msg.to_string());
                                },
                            )?;
                            Ok(grok::render_template(
                                &question_format,
                                &source,
                                "",
                                &answer,
                            ))
                        }
                    }
                })();
                let _ = tx.send(result);
            });
            self.process_receiver = Some(rx);
            if question_mode {
                self.progress_receiver = Some(progress_rx);
                self.pending_vrchat_progress = None;
                self.progress_gate = vrchat::ChatboxProgressGate::new();
            } else {
                self.progress_receiver = None;
            }
            self.status_message = match mode {
                Mode::Echo => "校正中...".to_string(),
                Mode::Translate => "翻訳中...".to_string(),
                Mode::Question => "質問中...".to_string(),
            };
        }
        self.push_steamvr_snapshot();
    }

    /// 質問の途中経過をデスクトップ・VR の表示に出し、必要なら VRChat へも送る
    fn apply_question_progress(&mut self, msg: &str) {
        self.status_message = msg.to_string();
        self.processed_output = msg.to_string();
        if self.job.preset.vrchat_enabled {
            self.pending_vrchat_progress = Some(msg.to_string());
        }
    }

    /// 進捗を VRChat チャットボックスへ送る。通知音なし、2 秒間隔、同一文は再送しない
    fn flush_vrchat_progress(&mut self) {
        if !self.job.preset.vrchat_enabled {
            self.pending_vrchat_progress = None;
            return;
        }
        let Some(msg) = self.pending_vrchat_progress.clone() else {
            return;
        };
        let formatted = vrchat::truncate_chatbox_text(&msg);
        if self.progress_gate.allow(&formatted, Instant::now()) {
            let client = vrchat::VRChatClient::new();
            if let Err(e) = client.send_progress(&formatted) {
                crate::log!("VRChat OSC error (progress): {}", e);
            }
            self.pending_vrchat_progress = None;
        }
    }

    /// その発話のプリセットの送り先へ送る(クリップボード / アクティブウィンドウ / VRChat)
    fn dispatch_output(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let preset = &self.job.preset;
        if preset.clipboard_enabled
            && let Ok(mut clipboard) = arboard::Clipboard::new()
        {
            let _ = clipboard.set_text(text);
        }
        if preset.vrchat_enabled {
            let client = vrchat::VRChatClient::new();
            if let Err(e) = client.send_message(text) {
                crate::log!("VRChat OSC error: {}", e);
            }
        }
        if preset.auto_input_enabled {
            let result = match (preset.clipboard_enabled, preset.auto_input_send_enter) {
                (true, true) => auto_input::send_ctrl_v_with_enter(),
                (true, false) => auto_input::send_ctrl_v(),
                (false, true) => auto_input::type_text_with_enter(text),
                (false, false) => auto_input::type_text(text),
            };
            if let Err(e) = result {
                crate::log!("Auto-input error: {}", e);
            }
        }
    }

    /// デスクトップ側の Config を VR オーバーレイ描画スレッドに反映する。
    fn push_steamvr_snapshot(&self) {
        if let Some(overlay) = &self.steamvr_overlay {
            let mut snapshot = OverlaySnapshot::from_config(
                &self.config,
                self.is_recording,
                &self.transcribed_text,
                &self.processed_output,
                &self.avatar_states,
            );
            if self.config.mode == Mode::Question {
                snapshot.photo_label = self.photo_label.clone();
            }
            let _ = overlay.snapshot_tx.send(snapshot);
        }
    }

    /// config を保存し、VR に反映し、排他の結果を UI にも流し直す
    fn persist_and_push(&mut self, window: &MainWindow) {
        if let Err(e) = self.config.save() {
            crate::log!("Failed to save config: {}", e);
        }
        self.push_steamvr_snapshot();
        self.sync_config_to_ui(window);
    }

    /// VR オーバーレイ側から受け取ったアクションを Config に適用する。
    fn apply_steamvr_action(&mut self, action: OverlayAction) {
        match action {
            OverlayAction::ToggleClipboard => {
                self.config.clipboard_enabled = !self.config.clipboard_enabled;
            }
            OverlayAction::ToggleAutoInput => {
                if self.config.auto_input_enabled {
                    self.config.auto_input_enabled = false;
                } else {
                    self.config.enable_auto_input_exclusive();
                }
            }
            OverlayAction::ToggleAutoInputSendEnter => {
                self.config.auto_input_send_enter = !self.config.auto_input_send_enter;
            }
            OverlayAction::ToggleVrchat => {
                if self.config.vrchat_enabled {
                    self.config.vrchat_enabled = false;
                } else {
                    self.config.enable_vrchat_exclusive();
                }
            }
            OverlayAction::ToggleProofread => {
                self.config.proofread_enabled = !self.config.proofread_enabled;
            }
            OverlayAction::SetMode(mode) => {
                self.config.mode = mode;
                self.invalidate_photo_label();
            }
            OverlayAction::CycleQuestionReasoningEffort => {
                self.config.question_reasoning_effort =
                    self.config.question_reasoning_effort.cycle();
            }
            OverlayAction::CallQvPen => {
                if let Err(e) = auto_input::call_qvpen() {
                    crate::log!("call_qvpen error: {}", e);
                }
            }
            // オーバーレイのスレッドが自分で処理するので、ここには来ない
            OverlayAction::OpenBindingUi => {}
            OverlayAction::ToggleAvatarButton(i) => {
                if let Some((addr, value)) =
                    self.avatar_states.press(&self.config.avatar_buttons, i)
                {
                    crate::log!("[OSC] {} = {:?}", addr, value);
                    if let Err(e) = vrchat::VRChatClient::new().send_parameter(&addr, value) {
                        crate::log!("Failed to send avatar parameter: {}", e);
                    }
                }
            }
            OverlayAction::SelectPreset(id) => self.select_preset(id),
            OverlayAction::StartRecordingByKey => {
                // 録音中・文字起こし中は何もしない
                if !self.is_recording && !self.is_transcribing {
                    self.select_preset(self.config.steamvr_preset_id);
                    self.begin_recording();
                }
            }
            OverlayAction::ToggleRecording | OverlayAction::ToggleRecordingByKey => {
                if self.is_recording {
                    self.is_recording = false;
                    self.on_stop_recording();
                } else if !self.is_late_stop() {
                    if action == OverlayAction::ToggleRecordingByKey {
                        self.select_preset(self.config.steamvr_preset_id);
                    }
                    self.begin_recording();
                }
            }
        }
    }

    /// Config → UI(送り先と加工のコントロール)。起動時と、オーバーレイで変わったときに呼ぶ
    fn sync_config_to_ui(&self, window: &MainWindow) {
        // 一覧を入れてから位置を入れる(逆だと ComboBox が古い一覧の長さで丸める)
        window.set_preset_names(preset_names(&self.config));
        window.set_preset_index(self.config.active_preset_index() as i32);
        let active = self.config.active_preset();
        window.set_preset_triggers(
            preset_triggers(&active, self.config.steamvr_preset_id == active.id).into(),
        );
        window.set_preset_name(active.name.into());
        window.set_clipboard_enabled(self.config.clipboard_enabled);
        window.set_auto_input_enabled(self.config.auto_input_enabled);
        window.set_send_enter_enabled(self.config.auto_input_send_enter);
        window.set_vrchat_enabled(self.config.vrchat_enabled);
        window.set_proofread_enabled(self.config.proofread_enabled);
        window.set_mode(match self.config.mode {
            Mode::Echo => 0,
            Mode::Translate => 1,
            Mode::Question => 2,
        });
        window.set_question_reasoning_effort_index(
            self.config.question_reasoning_effort.index() as i32
        );
        let langs: Vec<slint::SharedString> = self
            .config
            .translate_langs
            .iter()
            .cloned()
            .map(Into::into)
            .collect();
        window.set_lang_list(slint::ModelRc::new(slint::VecModel::from(langs)));
        window.set_lang_selected(self.config.translate_lang_selected.clone().into());
    }

    /// 状態 → UI(表示物)。毎 tick 呼ぶ
    fn sync_display_to_ui(&self, window: &MainWindow) {
        window.set_status_text(self.status_message.clone().into());
        window.set_photo_label(if self.config.mode == Mode::Question {
            self.photo_label.clone().into()
        } else {
            "".into()
        });
        window.set_transcribed_text(self.transcribed_text.clone().into());
        window.set_output_text(self.processed_output.clone().into());
        window.set_show_output(
            !self.processed_output.is_empty() && self.processed_output != self.transcribed_text,
        );
        window.set_is_recording(self.is_recording);
        window.set_steamvr_connected(
            self.steamvr_overlay
                .as_ref()
                .map(|o| o.is_connected())
                .unwrap_or(false),
        );
        window.set_update_button_label(update_button_label(&self.update_state).into());
        window.set_update_button_enabled(!matches!(
            self.update_state,
            UpdateState::Checking | UpdateState::Downloading
        ));

        // 警告(API キー未設定 / VR の異常)をまとめて出す
        let mut warnings: Vec<String> = Vec::new();
        if self.config.xai_api_key.is_empty() {
            warnings.push("⚠ xAI API key not set. Please configure in Settings.".to_string());
        }
        if let Some(problem) = self.steamvr_overlay.as_ref().and_then(|o| o.problem()) {
            warnings.push(format!("⚠ {}", problem));
        }
        window.set_warning_text(warnings.join("\n").into());

        // 録音の情報(時間・無音・音量)
        if self.is_recording
            && let Some(recorder) = &self.audio_recorder
        {
            window.set_recording_info(
                format!(
                    "録音: {:.1}秒 | 無音: {:.1}秒/{:.1}秒",
                    recorder.get_recording_duration(),
                    recorder.get_silence_duration().as_secs_f32(),
                    self.config.silence_duration_secs,
                )
                .into(),
            );
            let silence_progress = (recorder.get_silence_duration().as_secs_f32()
                / self.config.silence_duration_secs)
                .min(1.0);
            window.set_silence_progress(silence_progress);
            let level = recorder.get_max_amplitude();
            window.set_level(level);
            window.set_level_below_threshold(level < self.config.silence_threshold);
        } else if self.calibration.is_none() {
            window.set_recording_info("".into());
            window.set_silence_progress(0.0);
            window.set_level(0.0);
        }
    }

    /// 質問モードで最近の写真があるか、裏で取り直す。50ms tick は止めない
    fn tick_photo_label(&mut self) {
        if let Some(rx) = &self.photo_label_rx
            && let Ok(label) = rx.try_recv()
        {
            self.photo_label = label;
            self.photo_label_rx = None;
            self.push_steamvr_snapshot();
        }

        let watching =
            self.config.mode == Mode::Question && self.config.vrchat_photo_recent_secs > 0;
        if !watching {
            if self.last_photo_watch {
                self.photo_label.clear();
                self.photo_label_rx = None;
            }
            self.last_photo_watch = false;
            return;
        }
        let switched = !self.last_photo_watch;
        self.last_photo_watch = true;
        let due = self
            .last_photo_refresh
            .map(|t| t.elapsed() >= std::time::Duration::from_secs(1))
            .unwrap_or(true);
        if self.photo_label_rx.is_some() || (!switched && !due) {
            return;
        }
        self.last_photo_refresh = Some(Instant::now());
        let dir = self.config.vrchat_photo_dir.clone();
        let window = self.config.vrchat_photo_recent_secs;
        let (tx, rx) = channel::<String>();
        std::thread::spawn(move || {
            let label = vrchat_photo::recent_photo_indicator(std::path::Path::new(&dir), window);
            let _ = tx.send(label);
        });
        self.photo_label_rx = Some(rx);
    }

    /// 設定やモードが変わったら、写真ラベルのキャッシュを捨ててすぐ取り直す
    fn invalidate_photo_label(&mut self) {
        self.last_photo_refresh = None;
        self.photo_label.clear();
        self.photo_label_rx = None;
    }

    /// A/B/X/Y の設定の窓を開く。保存できたら config に書いて VR にも反映する
    fn open_avatar_window(&mut self, app: Rc<RefCell<App>>) {
        if self.avatar_window.is_some() {
            return;
        }
        let avatar_window = match AvatarWindow::new() {
            Ok(w) => w,
            Err(e) => {
                crate::log!("Avatar window を開けない: {}", e);
                return;
            }
        };
        avatar_window.set_rows(rows_from_buttons(&self.config.avatar_buttons));

        {
            let app = app.clone();
            let weak = avatar_window.as_weak();
            avatar_window.on_save(move || {
                let Some(aw) = weak.upgrade() else { return };
                let mut app = app.borrow_mut();
                let rows = aw.get_rows();
                let mut new_buttons: [AvatarButton; 4] = app.config.avatar_buttons.clone();
                let mut errors: Vec<String> = Vec::new();
                for (i, row) in rows.iter().enumerate() {
                    new_buttons[i] = AvatarButton {
                        param: row.param.to_string(),
                        kind: match row.kind.as_str() {
                            "Int" => ParamType::Int,
                            "Float" => ParamType::Float,
                            _ => ParamType::Bool,
                        },
                        on: row.on.to_string(),
                        off: row.off.to_string(),
                    };
                    errors.push(new_buttons[i].error().unwrap_or_default());
                }
                if errors.iter().any(|e| !e.is_empty()) {
                    // エラーを表示して閉じない
                    let mut data: Vec<AvatarButtonData> = rows.iter().collect();
                    for (i, e) in errors.iter().enumerate() {
                        data[i].error = e.clone().into();
                    }
                    aw.set_rows(slint::ModelRc::new(slint::VecModel::from(data)));
                    aw.set_show_errors(true);
                    return;
                }
                let old_buttons = app.config.avatar_buttons.clone();
                app.avatar_states.reset_changed(&old_buttons, &new_buttons);
                app.config.avatar_buttons = new_buttons;
                if let Err(e) = app.config.save() {
                    crate::log!("Failed to save config: {}", e);
                }
                app.push_steamvr_snapshot();
                let _ = aw.hide();
                app.avatar_window = None;
            });
        }
        {
            let weak = avatar_window.as_weak();
            avatar_window.on_cancel(move || {
                let Some(aw) = weak.upgrade() else { return };
                let _ = aw.hide();
                app.borrow_mut().avatar_window = None;
            });
        }

        if let Err(e) = avatar_window.show() {
            crate::log!("Avatar window を表示できない: {}", e);
            return;
        }
        self.avatar_window = Some(avatar_window);
    }
}

/// ウィンドウの各ボタン・コントロールを App に結びつける
fn wire_callbacks(window: &MainWindow, app: &Rc<RefCell<App>>) {
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_start_stop(move || {
            let Some(window) = weak.upgrade() else { return };
            app.borrow_mut().toggle_recording(&window);
        });
    }

    // 送り先・加工の切り替えは即座に保存して VR にも反映する
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_toggle_clipboard(move |v| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.clipboard_enabled = v;
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_toggle_auto_input(move |v| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            if v {
                app.config.enable_auto_input_exclusive();
            } else {
                app.config.auto_input_enabled = false;
            }
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_toggle_send_enter(move |v| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.auto_input_send_enter = v;
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_toggle_vrchat(move |v| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            if v {
                app.config.enable_vrchat_exclusive();
            } else {
                app.config.vrchat_enabled = false;
            }
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_toggle_proofread(move |v| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.proofread_enabled = v;
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_set_mode(move |m| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.mode = match m {
                1 => Mode::Translate,
                2 => Mode::Question,
                _ => Mode::Echo,
            };
            app.invalidate_photo_label();
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_set_question_reasoning_effort(move |i| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.question_reasoning_effort = QuestionReasoningEffort::from_index(i);
            app.persist_and_push(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_set_lang_selected(move |lang| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.translate_lang_selected = lang.to_string();
            app.persist_and_push(&window);
        });
    }
    {
        window.on_call_qvpen(move || {
            if let Err(e) = auto_input::call_qvpen() {
                crate::log!("call_qvpen error: {}", e);
            }
        });
    }
    {
        let app = app.clone();
        window.on_update_button_clicked(move || {
            app.borrow_mut().on_update_button_clicked();
        });
    }

    // プリセット
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_select_preset(move |i| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            let id = usize::try_from(i)
                .ok()
                .and_then(|i| app.config.presets.get(i))
                .map(|p| p.id);
            if let Some(id) = id {
                app.select_preset(id);
                app.persist_and_push(&window);
            }
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_open_preset_edit(move |is_new| {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            let active = app.config.active_preset();
            app.editing_preset = (!is_new).then_some(active.id);
            window.set_preset_edit_is_new(is_new);
            if is_new {
                window.set_preset_edit_name(
                    format!("プリセット {}", app.config.presets.len() + 1).into(),
                );
                window.set_preset_edit_shortcut("".into());
            } else {
                window.set_preset_edit_name(active.name.into());
                window.set_preset_edit_shortcut(active.shortcut_key.into());
            }
            window.set_preset_edit_error("".into());
            window.set_preset_edit_confirm_delete(false);
            window.set_preset_can_delete(!is_new && app.config.presets.len() > 1);
            window.set_show_preset_edit(true);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_save_preset_edit(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            let name = window.get_preset_edit_name().trim().to_string();
            let key = window.get_preset_edit_shortcut().trim().to_string();
            if let Err(e) = check_preset_edit(&app.config.presets, app.editing_preset, &name, &key)
            {
                window.set_preset_edit_error(e.into());
                return;
            }
            match app.editing_preset {
                Some(id) => app.config.edit_preset(id, &name, &key),
                None => {
                    app.config.add_preset(&name, &key);
                }
            }
            app.register_shortcuts();
            app.persist_and_push(&window);
            window.set_show_preset_edit(false);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_delete_preset(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            if let Some(id) = app.editing_preset
                && app.config.delete_preset(id)
            {
                app.invalidate_photo_label();
                app.register_shortcuts();
                app.persist_and_push(&window);
            }
            window.set_show_preset_edit(false);
        });
    }

    // 設定ページ
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_start_calibration(move || {
            let Some(window) = weak.upgrade() else { return };
            app.borrow_mut().toggle_calibration(&window);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_open_settings(move || {
            let Some(window) = weak.upgrade() else { return };
            let app = app.borrow();
            // 保存前の書きかけを捨てて config の今の値を出す
            window.set_settings_api_key(app.config.xai_api_key.clone().into());
            window.set_device_index(app.selected_device_index as i32);
            window.set_silence_duration(app.config.silence_duration_secs);
            window.set_silence_threshold(app.config.silence_threshold);
            window.set_translate_format(app.config.translate_format.clone().into());
            window.set_question_format(app.config.question_format.clone().into());
            window.set_translate_pending_format(app.config.translate_pending_format.clone().into());
            window.set_question_pending_format(app.config.question_pending_format.clone().into());
            window.set_translate_langs_text(app.config.translate_langs.join("/").into());
            window.set_translate_model_index(app.config.translate_model.index() as i32);
            window.set_steamvr_preset_index(
                app.config
                    .presets
                    .iter()
                    .position(|p| p.id == app.config.steamvr_preset_id)
                    .unwrap_or(0) as i32,
            );
            window.set_vrchat_photo_dir(app.config.vrchat_photo_dir.clone().into());
            window.set_vrchat_photo_recent_secs(
                app.config.vrchat_photo_recent_secs.to_string().into(),
            );
            window.set_show_settings(true);
        });
    }
    {
        let app = app.clone();
        let weak = window.as_weak();
        window.on_save_settings(move || {
            let Some(window) = weak.upgrade() else { return };
            let mut app = app.borrow_mut();
            app.config.xai_api_key = window.get_settings_api_key().trim().to_string();
            let idx = window.get_device_index().max(0) as usize;
            app.selected_device_index = idx;
            app.config.input_device_name = if idx == 0 {
                None
            } else {
                app.available_devices.get(idx).cloned()
            };
            app.config.silence_duration_secs = window.get_silence_duration();
            app.config.silence_threshold = window.get_silence_threshold();
            app.config.translate_format = window.get_translate_format().to_string();
            app.config.question_format = window.get_question_format().to_string();
            app.config.translate_pending_format = window.get_translate_pending_format().to_string();
            app.config.question_pending_format = window.get_question_pending_format().to_string();
            app.config.translate_langs =
                crate::config::parse_translate_langs(&window.get_translate_langs_text());
            if !app
                .config
                .translate_langs
                .contains(&app.config.translate_lang_selected)
            {
                app.config.translate_lang_selected = app.config.translate_langs[0].clone();
            }
            app.config.translate_model =
                crate::config::TranslateModel::from_index(window.get_translate_model_index());
            let steamvr_index = window.get_steamvr_preset_index().max(0) as usize;
            if let Some(id) = app.config.presets.get(steamvr_index).map(|p| p.id) {
                app.config.steamvr_preset_id = id;
            }
            let photo_dir = window.get_vrchat_photo_dir().trim().to_string();
            app.config.vrchat_photo_dir = if photo_dir.is_empty() {
                crate::config::default_vrchat_photo_dir()
            } else {
                photo_dir
            };
            app.config.vrchat_photo_recent_secs = crate::config::parse_vrchat_photo_recent_secs(
                &window.get_vrchat_photo_recent_secs(),
            );
            app.invalidate_photo_label();
            if let Err(e) = app.config.save() {
                crate::log!("Failed to save config: {}", e);
            }
            app.push_steamvr_snapshot();
            app.sync_config_to_ui(&window);
            window.set_show_settings(false);
        });
    }
    {
        let weak = window.as_weak();
        window.on_cancel_settings(move || {
            if let Some(window) = weak.upgrade() {
                window.set_show_settings(false);
            }
        });
    }
    {
        let app = app.clone();
        window.on_open_avatar_settings(move || {
            let app_for_window = app.clone();
            app_for_window
                .borrow_mut()
                .open_avatar_window(app_for_window.clone());
        });
    }
    {
        let app = app.clone();
        window.on_open_bindings(move || {
            if let Some(overlay) = &app.borrow().steamvr_overlay {
                let _ = overlay
                    .command_tx
                    .send(steamvr::OverlayCommand::OpenBindingUi);
            }
        });
    }
}

/// 自動停止からこの時間は、開始/停止の操作で新しい録音を始めない
const LATE_STOP_WINDOW: std::time::Duration = std::time::Duration::from_secs(1);

fn within_late_stop(auto_stopped_at: Option<Instant>, now: Instant) -> bool {
    auto_stopped_at.is_some_and(|t| now.saturating_duration_since(t) < LATE_STOP_WINDOW)
}

fn preset_names(config: &Config) -> slint::ModelRc<slint::SharedString> {
    let names: Vec<slint::SharedString> = config
        .presets
        .iter()
        .map(|p| p.name.as_str().into())
        .collect();
    slint::ModelRc::new(slint::VecModel::from(names))
}

/// 選択中のプリセットの呼び出し方。メイン画面に出す
fn preset_triggers(preset: &Preset, by_steamvr: bool) -> String {
    let mut triggers: Vec<&str> = Vec::new();
    let key = preset.shortcut_key.trim();
    if !key.is_empty() {
        triggers.push(key);
    }
    if by_steamvr {
        triggers.push("SteamVR の録音ボタン");
    }
    if triggers.is_empty() {
        "呼び出しキーなし".to_string()
    } else {
        format!("呼び出し: {}", triggers.join(" / "))
    }
}

/// 編集ページの入力を確かめる。`editing` は編集中のプリセット(新規なら None)
fn check_preset_edit(
    presets: &[Preset],
    editing: Option<u32>,
    name: &str,
    shortcut_key: &str,
) -> Result<(), String> {
    if name.is_empty() {
        return Err("名前を入れてください".to_string());
    }
    let others = || presets.iter().filter(|p| Some(p.id) != editing);
    if others().any(|p| p.name == name) {
        return Err(format!("「{}」という名前はもうあります", name));
    }
    if shortcut_key.is_empty() {
        return Ok(());
    }
    let hotkey = HotKey::from_str(shortcut_key)
        .map_err(|_| format!("ショートカットキー {} を読み取れません", shortcut_key))?;
    // "ctrl+f9" と "Ctrl+F9" のような書き方の違いも同じキーとみなす
    if let Some(other) = others()
        .find(|p| HotKey::from_str(p.shortcut_key.trim()).is_ok_and(|h| h.id() == hotkey.id()))
    {
        return Err(format!(
            "ショートカットキー {} は「{}」で使っています",
            shortcut_key, other.name
        ));
    }
    Ok(())
}

/// 質問モード。最近の写真があれば付け、無ければテキストだけで聞く
fn question_with_optional_photo(
    client: &grok::GrokClient,
    source: &str,
    photo_dir: &str,
    recent_secs: u64,
    effort: crate::config::QuestionReasoningEffort,
    on_progress: impl FnMut(&str),
) -> Result<String, String> {
    if recent_secs == 0 {
        return client.question_with_progress(source, effort, on_progress);
    }
    match vrchat_photo::prepare_recent_photo(std::path::Path::new(photo_dir), recent_secs) {
        Ok(Some(photo)) => {
            crate::log!(
                "[Photo] {} QR={}枚",
                photo.path.display(),
                photo.qr_codes.len()
            );
            client.ask_with_photo_with_progress(
                source,
                &photo.data_url,
                &photo.qr_codes,
                effort,
                on_progress,
            )
        }
        Ok(None) => client.question_with_progress(source, effort, on_progress),
        Err(e) => {
            crate::log!(
                "[Photo] 最近の写真を読めないのでテキストだけで質問する: {}",
                e
            );
            client.question_with_progress(source, effort, on_progress)
        }
    }
}

/// `--photo-question "<prompt>"`: 設定を読み、最新写真を付けて Grok に聞き、結果を出す。
/// 秒数制限は見ない
fn run_photo_question_cli(prompt: &str) -> Result<(), String> {
    if prompt.trim().is_empty() {
        return Err("使い方: voxtype --photo-question \"これは何?\"".to_string());
    }
    let config = Config::load();
    if config.xai_api_key.is_empty() {
        return Err("xAI API key が設定されていない".to_string());
    }
    let photo = vrchat_photo::prepare_latest_photo(std::path::Path::new(&config.vrchat_photo_dir))?;
    println!("photo: {}", photo.path.display());
    println!("timestamp: {}", photo.timestamp_label);
    println!(
        "dimensions: {}x{} -> {}x{}",
        photo.original_dimensions.0,
        photo.original_dimensions.1,
        photo.resized_dimensions.0,
        photo.resized_dimensions.1
    );
    if photo.qr_codes.is_empty() {
        println!("qr: (none)");
    } else {
        for code in &photo.qr_codes {
            println!("qr: {}", code);
        }
    }
    let client = grok::GrokClient::new(config.xai_api_key);
    let answer = client.ask_with_photo_with_progress(
        prompt,
        &photo.data_url,
        &photo.qr_codes,
        config.question_reasoning_effort,
        |msg| eprintln!("{}", msg),
    )?;
    println!("answer: {}", answer);
    Ok(())
}

/// Config の A/B/X/Y 設定を Slint のモデルに変換する
fn rows_from_buttons(buttons: &[AvatarButton; 4]) -> slint::ModelRc<AvatarButtonData> {
    let rows: Vec<AvatarButtonData> = buttons
        .iter()
        .enumerate()
        .map(|(i, b)| AvatarButtonData {
            label: avatar_buttons::LABELS[i].into(),
            param: b.param.clone().into(),
            kind: b.kind.label().into(),
            on: b.on.clone().into(),
            off: b.off.clone().into(),
            error: "".into(),
        })
        .collect();
    slint::ModelRc::new(slint::VecModel::from(rows))
}

#[cfg(test)]
mod shortcut_tests {
    use crate::percentile;
    use global_hotkey::hotkey::HotKey;
    use std::str::FromStr;

    #[test]
    fn test_shortcut_key_parse() {
        assert!(HotKey::from_str("F9").is_ok());
        assert!(HotKey::from_str("Ctrl+Shift+F9").is_ok());
        assert!(HotKey::from_str("ctrl+shift+r").is_ok());
        assert!(HotKey::from_str("not a key").is_err());
    }

    fn presets() -> Vec<crate::config::Preset> {
        let mut config = crate::config::Config::default();
        let pc = config.active_preset_id;
        config.edit_preset(pc, "PC", "Ctrl+F9");
        config.add_preset("VR", "");
        config.presets
    }

    #[test]
    fn test_check_preset_edit() {
        use super::check_preset_edit;
        let presets = presets();
        let (pc, vr) = (presets[0].id, presets[1].id);
        assert!(check_preset_edit(&presets, None, "翻訳", "F10").is_ok());
        assert!(check_preset_edit(&presets, None, "翻訳", "").is_ok());
        // 自分自身の名前とキーはそのまま保存できる
        assert!(check_preset_edit(&presets, Some(pc), "PC", "Ctrl+F9").is_ok());
        assert!(check_preset_edit(&presets, None, "", "F10").is_err());
        assert!(check_preset_edit(&presets, None, "PC", "F10").is_err());
        assert!(check_preset_edit(&presets, Some(vr), "VR", "not a key").is_err());
        // 書き方が違っても同じキーなら重複
        let err = check_preset_edit(&presets, Some(vr), "VR", "ctrl+f9").unwrap_err();
        assert!(err.contains("「PC」"), "{err}");
    }

    #[test]
    fn test_toggle_right_after_auto_stop_is_a_late_stop() {
        use super::within_late_stop;
        use std::time::{Duration, Instant};
        let stopped = Instant::now();
        let after = |ms| stopped + Duration::from_millis(ms);
        // 実際にあった例: 自動停止の 0.1 秒後に押した
        assert!(within_late_stop(Some(stopped), after(104)));
        assert!(within_late_stop(Some(stopped), after(999)));
        assert!(!within_late_stop(Some(stopped), after(1000)));
        assert!(!within_late_stop(None, after(0)));
    }

    #[test]
    fn test_preset_triggers() {
        use super::preset_triggers;
        let presets = presets();
        assert_eq!(preset_triggers(&presets[0], false), "呼び出し: Ctrl+F9");
        assert_eq!(
            preset_triggers(&presets[0], true),
            "呼び出し: Ctrl+F9 / SteamVR の録音ボタン"
        );
        assert_eq!(
            preset_triggers(&presets[1], true),
            "呼び出し: SteamVR の録音ボタン"
        );
        assert_eq!(preset_triggers(&presets[1], false), "呼び出しキーなし");
    }

    #[test]
    fn test_percentile() {
        assert_eq!(percentile(&[], 0.5), 0.0);
        assert_eq!(percentile(&[0.1, 0.2, 0.3], 0.0), 0.1);
        assert_eq!(percentile(&[0.1, 0.2, 0.3], 0.5), 0.2);
        assert_eq!(percentile(&[0.1, 0.2, 0.3], 0.95), 0.3);
        // 幾何平均の推奨値が無音と発話の間に入る
        let noise = percentile(&[0.01; 100], 0.95);
        let speech = percentile(&[0.3; 100], 0.50);
        let t = (noise * speech).sqrt().clamp(0.001, 0.3);
        assert!(noise < t && t < speech);
    }

    #[test]
    fn test_question_paths_do_not_emit_fixed_opening_progress() {
        let src = include_str!("main.rs");
        let photo_fn = src
            .split("fn question_with_optional_photo")
            .nth(1)
            .unwrap()
            .split("fn run_photo_question_cli")
            .next()
            .unwrap();
        assert!(!photo_fn.contains("写真を準備中"));
        assert!(!photo_fn.contains("考えています"));
        assert!(!photo_fn.contains("on_progress("));
    }
}
