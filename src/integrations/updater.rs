//! GitHub Releases をポーリングして新しい voxtype.exe を取得する、手動トリガーの自己アップデート。
//! 自動では動かない(設定画面のボタンを押したときだけ)。

use serde::Deserialize;
use std::path::{Path, PathBuf};

const REPO: &str = "cympfh/voxtype";
const ASSET_NAME: &str = "voxtype.exe";
const USER_AGENT: &str = "voxtype-updater";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseInfo {
    pub version: String,
    pub download_url: String,
}

#[derive(Deserialize)]
struct ReleaseResponse {
    tag_name: String,
    assets: Vec<ReleaseAsset>,
}

#[derive(Deserialize)]
struct ReleaseAsset {
    name: String,
    browser_download_url: String,
}

/// GitHub Releases API のレスポンス本文から、voxtype.exe アセットの情報だけ取り出す
fn parse_release_json(body: &str) -> Result<ReleaseInfo, String> {
    let response: ReleaseResponse =
        serde_json::from_str(body).map_err(|e| format!("リリース情報の解析に失敗: {}", e))?;
    let asset = response
        .assets
        .into_iter()
        .find(|a| a.name == ASSET_NAME)
        .ok_or_else(|| format!("リリースに {} が見つかりません", ASSET_NAME))?;
    Ok(ReleaseInfo {
        version: response.tag_name,
        download_url: asset.browser_download_url,
    })
}

/// 最新リリースを取得する。ネットワーク疎通や GitHub 側の都合でも Err になりうる
pub fn fetch_latest_release() -> Result<ReleaseInfo, String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| format!("HTTP クライアントの作成に失敗: {}", e))?;

    let response = client
        .get(format!(
            "https://api.github.com/repos/{}/releases/latest",
            REPO
        ))
        .header("User-Agent", USER_AGENT)
        .header("Accept", "application/vnd.github+json")
        .send()
        .map_err(|e| format!("GitHub への接続に失敗: {}", e))?;

    let status = response.status();
    let body = response
        .text()
        .map_err(|e| format!("GitHub の応答の読み取りに失敗: {}", e))?;
    if !status.is_success() {
        return Err(format!("GitHub HTTP {}", status));
    }
    parse_release_json(&body)
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let s = s.trim_start_matches(['v', 'V']);
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

/// latest が current より新しいか。どちらかパースできなければ安全側で false
pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_version(current), parse_version(latest)) {
        (Some(c), Some(l)) => l > c,
        _ => false,
    }
}

/// 新しい voxtype.exe を dest にダウンロードする
pub fn download_exe(url: &str, dest: &Path) -> Result<(), String> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("HTTP クライアントの作成に失敗: {}", e))?;

    let response = client
        .get(url)
        .header("User-Agent", USER_AGENT)
        .send()
        .map_err(|e| format!("ダウンロードに失敗: {}", e))?;

    let status = response.status();
    if !status.is_success() {
        return Err(format!("ダウンロード HTTP {}", status));
    }
    let bytes = response
        .bytes()
        .map_err(|e| format!("ダウンロードした内容の読み取りに失敗: {}", e))?;
    std::fs::write(dest, bytes).map_err(|e| format!("ファイルの保存に失敗: {}", e))
}

/// 更新後の exe に渡す引数。次に更新前のプロセス ID が続く
const UPDATED_FROM_ARG: &str = "--updated-from";

/// 更新前の exe の退避先
fn backup_path(current_exe: &Path) -> PathBuf {
    let mut name = current_exe.as_os_str().to_os_string();
    name.push(".old");
    PathBuf::from(name)
}

/// current_exe を退避して new_exe をその場所に置く。
/// Windows では実行中の exe を上書きできないが、同じフォルダ内での rename はできる。
/// 置けなかったときは元に戻す
fn swap_exe(current_exe: &Path, new_exe: &Path) -> Result<(), String> {
    if !new_exe.is_file() {
        return Err(format!(
            "新しい exe が見つかりません: {}",
            new_exe.display()
        ));
    }
    let backup = backup_path(current_exe);
    std::fs::rename(current_exe, &backup).map_err(|e| format!("現在の exe の退避に失敗: {}", e))?;
    if let Err(e) = std::fs::rename(new_exe, current_exe) {
        let restored = std::fs::rename(&backup, current_exe);
        return Err(match restored {
            Ok(()) => format!("新しい exe の配置に失敗: {}", e),
            Err(e2) => format!(
                "新しい exe の配置に失敗: {} (元の exe も戻せません: {}。{} に残っています)",
                e,
                e2,
                backup.display()
            ),
        });
    }
    Ok(())
}

/// exe を差し替えて新しい方を起動する。成功したら、呼び出し側はすぐに終了すること
/// (起動した側が wait_for_previous_process でこのプロセスの終了を待つ)。
/// cmd.exe は使わない: Rust が引数の `"` を `\"` に変え、cmd.exe がそれを解釈できない (#35)
pub fn apply_update_and_restart(current_exe: &Path, new_exe: &Path) -> Result<(), String> {
    swap_exe(current_exe, new_exe)?;
    let spawned = std::process::Command::new(current_exe)
        .arg(UPDATED_FROM_ARG)
        .arg(std::process::id().to_string())
        .spawn();
    if let Err(e) = spawned {
        // 起動できない exe を残さない
        let restored = std::fs::rename(current_exe, new_exe)
            .and_then(|_| std::fs::rename(backup_path(current_exe), current_exe));
        return Err(match restored {
            Ok(()) => format!("新しい exe の起動に失敗: {}", e),
            Err(e2) => format!(
                "新しい exe の起動に失敗: {} (元の exe も戻せません: {})",
                e, e2
            ),
        });
    }
    Ok(())
}

/// 更新直後の起動なら、更新前のプロセス ID を返す
fn updated_from_pid(args: &[String]) -> Option<u32> {
    let i = args.iter().position(|a| a == UPDATED_FROM_ARG)?;
    args.get(i + 1)?.parse().ok()
}

/// 更新直後の起動なら、更新前のプロセスの終了を待って、退避した exe を消す。
/// 先に進むと、ショートカットキーや SteamVR のオーバーレイを更新前のプロセスと取り合う
pub fn finish_update(args: &[String]) {
    let Some(pid) = updated_from_pid(args) else {
        return;
    };
    wait_for_previous_process(pid);
    if let Ok(current_exe) = std::env::current_exe() {
        // 消せなくても次の更新で上書きされる
        let _ = std::fs::remove_file(backup_path(&current_exe));
    }
}

#[cfg(windows)]
fn wait_for_previous_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };
    const TIMEOUT_MS: u32 = 10_000;
    // SAFETY: OpenProcess が返したハンドルだけを使い、最後に閉じる
    unsafe {
        let handle = OpenProcess(PROCESS_SYNCHRONIZE, 0, pid);
        // すでに終了していれば開けない
        if !handle.is_null() {
            WaitForSingleObject(handle, TIMEOUT_MS);
            CloseHandle(handle);
        }
    }
}

#[cfg(not(windows))]
fn wait_for_previous_process(_pid: u32) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_accepts_v_prefix() {
        assert_eq!(parse_version("v0.12.0"), Some((0, 12, 0)));
        assert_eq!(parse_version("0.12.0"), Some((0, 12, 0)));
    }

    #[test]
    fn parse_version_rejects_garbage() {
        assert_eq!(parse_version("not-a-version"), None);
        assert_eq!(parse_version("v1.2"), None);
    }

    #[test]
    fn is_newer_detects_newer_patch_and_minor() {
        assert!(is_newer("0.12.0", "v0.12.1"));
        assert!(is_newer("0.12.0", "v0.13.0"));
        assert!(is_newer("0.12.0", "v1.0.0"));
    }

    #[test]
    fn is_newer_false_for_same_or_older() {
        assert!(!is_newer("0.12.0", "v0.12.0"));
        assert!(!is_newer("0.12.0", "v0.11.0"));
    }

    #[test]
    fn is_newer_false_when_unparseable() {
        assert!(!is_newer("0.12.0", "garbage"));
        assert!(!is_newer("garbage", "v0.12.0"));
    }

    #[test]
    fn parse_release_json_picks_voxtype_exe_asset() {
        let body = r#"{
            "tag_name": "v0.13.0",
            "assets": [
                {"name": "SHA256SUMS", "browser_download_url": "https://example.com/SHA256SUMS"},
                {"name": "voxtype.exe", "browser_download_url": "https://example.com/voxtype.exe"}
            ]
        }"#;
        let release = parse_release_json(body).unwrap();
        assert_eq!(release.version, "v0.13.0");
        assert_eq!(release.download_url, "https://example.com/voxtype.exe");
    }

    #[test]
    fn parse_release_json_errors_when_asset_missing() {
        let body = r#"{"tag_name": "v0.13.0", "assets": []}"#;
        assert!(parse_release_json(body).is_err());
    }

    #[test]
    fn parse_release_json_errors_on_invalid_json() {
        assert!(parse_release_json("not json").is_err());
    }

    /// 空白・`&`・日本語を含むフォルダでも動くことを確かめるため、名前にわざと入れる
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "voxtype updater & テスト {} {}",
            tag,
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn swap_exe_replaces_current_and_keeps_backup() {
        let dir = temp_dir("swap");
        let current = dir.join("voxtype.exe");
        let new = dir.join("voxtype.exe.update");
        std::fs::write(&current, "old").unwrap();
        std::fs::write(&new, "new").unwrap();
        // 前回の更新の残りがあっても成功する
        std::fs::write(backup_path(&current), "older").unwrap();

        swap_exe(&current, &new).unwrap();

        assert_eq!(std::fs::read_to_string(&current).unwrap(), "new");
        assert_eq!(
            std::fs::read_to_string(dir.join("voxtype.exe.old")).unwrap(),
            "old"
        );
        assert!(!new.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn swap_exe_leaves_current_untouched_when_new_is_missing() {
        let dir = temp_dir("missing");
        let current = dir.join("voxtype.exe");
        std::fs::write(&current, "old").unwrap();

        assert!(swap_exe(&current, &dir.join("voxtype.exe.update")).is_err());

        assert_eq!(std::fs::read_to_string(&current).unwrap(), "old");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apply_update_rolls_back_when_new_exe_cannot_start() {
        let dir = temp_dir("rollback");
        let current = dir.join("voxtype.exe");
        let new = dir.join("voxtype.exe.update");
        std::fs::write(&current, "old").unwrap();
        std::fs::write(&new, "not an executable").unwrap();

        assert!(apply_update_and_restart(&current, &new).is_err());

        assert_eq!(std::fs::read_to_string(&current).unwrap(), "old");
        assert!(new.exists());
        assert!(!backup_path(&current).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn updated_from_pid_reads_only_valid_argument() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            updated_from_pid(&args(&["voxtype.exe", "--updated-from", "123"])),
            Some(123)
        );
        assert_eq!(updated_from_pid(&args(&["voxtype.exe"])), None);
        assert_eq!(
            updated_from_pid(&args(&["voxtype.exe", "--updated-from"])),
            None
        );
        assert_eq!(
            updated_from_pid(&args(&["voxtype.exe", "--updated-from", "x"])),
            None
        );
    }

    /// 実行中の exe を本当に差し替えて起動できるか、Windows の小さな exe で確かめる
    #[cfg(windows)]
    #[test]
    fn apply_update_replaces_running_exe_and_starts_new_one() {
        use std::process::{Command, Stdio};
        let system32 = PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32");
        let dir = temp_dir("running");
        let current = dir.join("voxtype.exe");
        let new = dir.join("voxtype.exe.update");
        std::fs::copy(system32.join("ping.exe"), &current).unwrap();
        std::fs::copy(system32.join("hostname.exe"), &new).unwrap();
        let new_bytes = std::fs::read(&new).unwrap();
        let mut running = Command::new(&current)
            .args(["127.0.0.1", "-n", "30"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();

        let result = apply_update_and_restart(&current, &new);
        let still_running = running.try_wait().unwrap().is_none();
        let _ = running.kill();
        let _ = running.wait();

        result.unwrap();
        assert!(still_running);
        assert_eq!(std::fs::read(&current).unwrap(), new_bytes);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn wait_for_previous_process_blocks_until_exit() {
        use std::process::{Command, Stdio};
        let mut child = Command::new("ping.exe")
            .args(["127.0.0.1", "-n", "3"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        wait_for_previous_process(child.id());
        assert!(child.try_wait().unwrap().is_some());
    }
}
