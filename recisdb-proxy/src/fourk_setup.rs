//! Windows セットアップの純粋ロジックと配布物取得(tsreplace)。
//!
//! UIから切り離して、リリースJSONと7z展開を単体テストできる形にする。
//! 実際のダウンロードとファイル配置は、GUIのワーカースレッドからだけ呼び出す。
//!
//! 4K/8K(BS4K)は変換器なしでサーバーが MMT/TLV を直接読み取るため、
//! ここでは扱わない。BonDriver の選択と `mmttlv` への登録は GUI 側で行う。

use std::path::{Path, PathBuf};

pub const TSREPLACE_RELEASE_API: &str =
    "https://api.github.com/repos/rigaya/tsreplace/releases/latest";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseAsset {
    pub name: String,
    pub url: String,
}

/// `tsreplace_1.2.3_x64.7z` だけを採用する。
pub fn select_tsreplace_asset(json: &str) -> Option<ReleaseAsset> {
    let value: serde_json::Value = serde_json::from_str(json).ok()?;
    let assets = value.get("assets")?.as_array()?;
    assets.iter().find_map(|asset| {
        let name = asset.get("name")?.as_str()?;
        let url = asset.get("browser_download_url")?.as_str()?;
        is_tsreplace_x64_asset(name).then(|| ReleaseAsset {
            name: name.to_owned(),
            url: url.to_owned(),
        })
    })
}

fn is_tsreplace_x64_asset(name: &str) -> bool {
    let Some(version) = name
        .strip_prefix("tsreplace_")
        .and_then(|s| s.strip_suffix("_x64.7z"))
    else {
        return false;
    };
    !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

#[cfg(feature = "webhook")]
fn http_client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent("recisdb-proxy-setup")
        .build()
        .map_err(|e| e.to_string())
}

#[cfg(feature = "webhook")]
fn get_json(url: &str) -> Result<String, String> {
    let response = http_client()?
        .get(url)
        .send()
        .map_err(|e| format!("GitHubへの問い合わせに失敗しました: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "GitHubへの問い合わせに失敗しました (HTTP {})",
            response.status()
        ));
    }
    response.text().map_err(|e| e.to_string())
}

#[cfg(feature = "webhook")]
fn download_file(url: &str, path: &Path) -> Result<(), String> {
    let mut response = http_client()?
        .get(url)
        .send()
        .map_err(|e| format!("ダウンロードに失敗しました: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "ダウンロードに失敗しました (HTTP {})",
            response.status()
        ));
    }
    let mut file = std::fs::File::create(path).map_err(|e| e.to_string())?;
    response.copy_to(&mut file).map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(feature = "webhook")]
fn extract_seven_z(archive: &Path, destination: &Path) -> Result<(), String> {
    sevenz_rust2::decompress_file(archive, destination)
        .map_err(|e| format!("7zの展開に失敗しました: {e}"))
}

#[cfg(feature = "webhook")]
fn find_file_recursive(root: &Path, file_name: &str) -> Option<PathBuf> {
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(dir).ok()?.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path.file_name().and_then(|n| n.to_str()) == Some(file_name) {
                return Some(path);
            }
        }
    }
    None
}

#[cfg(feature = "webhook")]
fn ensure_tsreplace_package(
    install_dir: &Path,
    on_progress: &mut impl FnMut(&str),
) -> Result<PathBuf, String> {
    let destination = install_dir.join("thirdparty").join("tsreplace");
    std::fs::create_dir_all(&destination).map_err(|e| e.to_string())?;
    if let Some(path) = find_file_recursive(&destination, "tsreplace.exe") {
        return Ok(path);
    }

    on_progress("tsreplaceの最新版を確認しています…");
    let release = get_json(TSREPLACE_RELEASE_API)?;
    let asset = select_tsreplace_asset(&release)
        .ok_or_else(|| "x64版tsreplaceの配布ファイルが見つかりませんでした".to_owned())?;
    let archive = destination.join(&asset.name);
    on_progress(&format!("{}をダウンロードしています…", asset.name));
    download_file(&asset.url, &archive)?;
    on_progress("tsreplaceを展開しています…");
    extract_seven_z(&archive, &destination)?;
    find_file_recursive(&destination, "tsreplace.exe")
        .ok_or_else(|| "展開後にtsreplace.exeが見つかりませんでした".to_owned())
}

#[cfg(not(feature = "webhook"))]
fn ensure_tsreplace_package(
    _install_dir: &Path,
    _on_progress: &mut impl FnMut(&str),
) -> Result<PathBuf, String> {
    Err("tsreplaceの自動取得にはwebhookフィーチャーが必要です".to_owned())
}

/// 管理フォルダまたはPATHからtsreplaceを得る。Windowsでは未検出時に自動取得。
pub fn ensure_tsreplace(
    install_dir: &Path,
    on_progress: &mut impl FnMut(&str),
) -> Result<PathBuf, String> {
    let exe_name = if cfg!(windows) {
        "tsreplace.exe"
    } else {
        "tsreplace"
    };
    let managed = install_dir
        .join("thirdparty")
        .join("tsreplace")
        .join(exe_name);
    if managed.is_file() {
        return Ok(managed);
    }
    if let Some(path) = std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|dir| dir.join(exe_name))
            .find(|path| path.is_file())
    }) {
        return Ok(path);
    }
    if cfg!(all(windows, target_pointer_width = "64")) {
        ensure_tsreplace_package(install_dir, on_progress)
    } else {
        Err("tsreplaceの自動取得はWindows x64専用です。PATHへ配置してください".to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_only_versioned_tsreplace_x64_asset() {
        let json = r#"{"assets":[
            {"name":"tsreplace_1.2_x64.7z","browser_download_url":"a"},
            {"name":"tsreplace_latest_x64.7z","browser_download_url":"b"},
            {"name":"tsreplace_1.2.3_x86.7z","browser_download_url":"c"},
            {"name":"tsreplace_1.2.3_x64.7z","browser_download_url":"d"}
        ]}"#;
        assert_eq!(
            select_tsreplace_asset(json).unwrap().name,
            "tsreplace_1.2_x64.7z"
        );
    }
}
