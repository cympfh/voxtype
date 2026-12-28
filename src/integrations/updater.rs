//! GitHub Releases をポーリングして新しい voxtype.exe を取得する、手動トリガーの自己アップデート。
//! 自動では動かない(設定画面のボタンを押したときだけ)。

use serde::Deserialize;
use std::path::Path;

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

/// 自分を再起動して新しい exe に差し替えるヘルパースクリプト。
/// 実行中の exe は直接上書きできないので、別プロセスに
/// 「少し待つ → 新しい exe を現在の exe の場所へ move → 起動」をやらせる。
/// Windows 専用の apply_update_and_restart からのみ呼ばれるため、
/// non-Windows host build では dead_code になる
#[cfg_attr(not(windows), allow(dead_code))]
fn build_restart_script(new_exe: &str, current_exe: &str) -> String {
    format!(
        "ping 127.0.0.1 -n 2 > nul & move /Y \"{new_exe}\" \"{current_exe}\" & start \"\" \"{current_exe}\"",
        new_exe = new_exe,
        current_exe = current_exe,
    )
}

#[cfg(windows)]
pub fn apply_update_and_restart(current_exe: &Path, new_exe: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = build_restart_script(
        &new_exe.display().to_string(),
        &current_exe.display().to_string(),
    );
    std::process::Command::new("cmd.exe")
        .args(["/C", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("再起動ヘルパーの起動に失敗: {}", e))?;
    Ok(())
}

#[cfg(not(windows))]
pub fn apply_update_and_restart(_current_exe: &Path, _new_exe: &Path) -> Result<(), String> {
    Err("自己アップデートは Windows でのみサポートしています".to_string())
}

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

    #[test]
    fn restart_script_moves_new_exe_over_current_then_starts_it() {
        let script = build_restart_script(r"C:\apps\voxtype.exe.update", r"C:\apps\voxtype.exe");
        assert!(script.contains(r#"move /Y "C:\apps\voxtype.exe.update" "C:\apps\voxtype.exe""#));
        assert!(script.contains(r#"start "" "C:\apps\voxtype.exe""#));
    }
}
