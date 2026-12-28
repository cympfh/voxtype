//! 録音の開始・終了を知らせる通知音。
//!
//! デスクトップ窓がトレイに隠れていたり背面にあったりすると、F9 で録音が
//! 始まったかどうかが status_message の文字では分からない。音で合図する。
//!
//! 以前は Win32 の `Beep()` を使っていたが、初回呼び出しにサウンドサブシステムの
//! 初期化で遅延があり、録音開始からすぐ停止すると終了側の音が開始側の再生に
//! 割り込まれて消えることがあった。事前に生成した WAV を実行ファイルへ埋め込み、
//! `PlaySoundW` (SND_MEMORY) でメモリから直接再生することで両方を解消する。

#[cfg_attr(not(windows), allow(dead_code))]
const SOUND_START: &[u8] = include_bytes!("../../assets/sound_start.wav");
#[cfg_attr(not(windows), allow(dead_code))]
const SOUND_STOP: &[u8] = include_bytes!("../../assets/sound_stop.wav");

#[cfg(windows)]
pub fn play_start() {
    play(SOUND_START);
}

#[cfg(windows)]
pub fn play_stop() {
    play(SOUND_STOP);
}

#[cfg(windows)]
fn play(wav: &'static [u8]) {
    use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_MEMORY};
    std::thread::spawn(move || unsafe {
        PlaySoundW(
            wav.as_ptr() as *const u16,
            std::ptr::null_mut(),
            SND_MEMORY | SND_ASYNC,
        );
    });
}

#[cfg(not(windows))]
pub fn play_start() {}

#[cfg(not(windows))]
pub fn play_stop() {}
