//! 録音の開始・終了を知らせる通知音(Windows の MessageBeep)。
//!
//! デスクトップ窓がトレイに隠れていたり背面にあったりすると、F9 で録音が
//! 始まったかどうかが status_message の文字では分からない。音で合図する。

#[cfg(windows)]
pub fn play_start() {
    spawn_beep(880, 80);
}

#[cfg(windows)]
pub fn play_stop() {
    spawn_beep(440, 80);
}

#[cfg(windows)]
fn spawn_beep(freq: u32, duration_ms: u32) {
    use windows_sys::Win32::System::Diagnostics::Debug::Beep;
    std::thread::spawn(move || unsafe {
        Beep(freq, duration_ms);
    });
}

#[cfg(not(windows))]
pub fn play_start() {}

#[cfg(not(windows))]
pub fn play_stop() {}
