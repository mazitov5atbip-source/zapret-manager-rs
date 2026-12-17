//! Самообновление Rust-версии менеджера через GitHub Releases.
//!
//! Пока релизы Rust-версии не опубликованы, проверка вернёт понятную ошибку
//! (HTTP 404). Когда появится репозиторий с релизами и ассетом ZapretManagerRS.exe,
//! обновление заработает без изменений кода.

use std::fs;
use std::path::Path;

use crate::net;
use crate::util;

pub const OWNER: &str = "mazitov5atbip-source";
pub const REPO: &str = "zapret-manager-rs";
pub const ASSET_NAME: &str = "ZapretManagerRS.exe";
const UA: &str = concat!("ZapretManagerRS/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Debug)]
pub struct ManagerRelease {
    pub tag: String,
    pub page_url: String,
    pub asset_url: String,
    pub size: u64,
    pub digest: String,
}

pub fn fetch_latest() -> Result<ManagerRelease, String> {
    let api = format!(
        "https://api.github.com/repos/{}/{}/releases/latest",
        OWNER, REPO
    );
    let data = net::fetch_json(&api, UA).map_err(|e| {
        if e.contains("404") {
            format!(
                "релизы Rust-версии пока не опубликованы (GitHub: {}/{})",
                OWNER, REPO
            )
        } else {
            format!("Не удалось проверить обновления менеджера: {}", e)
        }
    })?;
    let tag = data
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut asset_url = String::new();
    let mut size = 0u64;
    let mut digest = String::new();
    if let Some(assets) = data.get("assets").and_then(|v| v.as_array()) {
        for asset in assets {
            let name = asset.get("name").and_then(|v| v.as_str()).unwrap_or("");
            if name.eq_ignore_ascii_case(ASSET_NAME) {
                asset_url = asset
                    .get("browser_download_url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                size = asset.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
                digest = asset
                    .get("digest")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                break;
            }
        }
    }
    if tag.is_empty() || asset_url.is_empty() {
        return Err(format!("В последнем релизе нет {}", ASSET_NAME));
    }
    Ok(ManagerRelease {
        tag,
        page_url: data
            .get("html_url")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        asset_url,
        size,
        digest,
    })
}

pub fn download(
    release: &ManagerRelease,
    destination: &Path,
    progress: &mut dyn FnMut(u64, u64) -> bool,
) -> Result<(), String> {
    let mut last_error = String::new();
    for _attempt in 0..2 {
        match net::download_file(&release.asset_url, destination, UA, 900, progress) {
            Ok(size) => {
                if size < 1_000_000 {
                    last_error = "скачанный exe слишком мал".to_string();
                } else if !util::file_starts_with(destination, b"MZ") {
                    last_error = "скачанный файл не является exe".to_string();
                } else {
                    let actual = util::sha256_file(destination)?;
                    if !release.digest.is_empty() {
                        let expected = release
                            .digest
                            .to_lowercase()
                            .trim_start_matches("sha256:")
                            .to_string();
                        if actual != expected {
                            last_error = "SHA-256 exe не совпадает с GitHub".to_string();
                            std::thread::sleep(std::time::Duration::from_secs(1));
                            continue;
                        }
                    }
                    return Ok(());
                }
            }
            Err(e) => {
                if e == "Скачивание отменено" {
                    return Err(e);
                }
                last_error = e;
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    Err(format!(
        "Не удалось скачать обновление менеджера: {}",
        last_error
    ))
}

/// Запускает скрытый PowerShell-скрипт, который после выхода приложения
/// заменит exe и запустит новую версию.
pub fn launch_update(new_exe: &Path, target_exe: &Path) -> Result<(), String> {
    let dir = new_exe
        .parent()
        .ok_or_else(|| "нет папки для обновления".to_string())?;
    let script = dir.join("zm-selfupdate.ps1");
    let script_text = r#"param([int]$WaitPid,[string]$NewExe,[string]$TargetExe,[string]$LogPath)
$ErrorActionPreference = 'SilentlyContinue'
function Write-Log([string]$Text) { Add-Content -LiteralPath $LogPath -Value ((Get-Date -Format o) + ' ' + $Text) -Encoding utf8 }
try { Wait-Process -Id $WaitPid -Timeout 120 -ErrorAction SilentlyContinue } catch {}
for ($i = 0; $i -lt 60; $i++) {
  try { $s = [System.IO.File]::Open($TargetExe, 'Open', 'ReadWrite', 'None'); $s.Close(); break } catch { Start-Sleep -Milliseconds 500 }
}
$oldExe = $TargetExe + '.old'
Copy-Item -LiteralPath $TargetExe -Destination $oldExe -Force
$copied = $false
for ($i = 0; $i -lt 30; $i++) {
  try { Copy-Item -LiteralPath $NewExe -Destination $TargetExe -Force -ErrorAction Stop; $copied = $true; break } catch { Start-Sleep -Milliseconds 500 }
}
if ($copied) { Write-Log 'update copied' } else { Write-Log 'UPDATE FAILED: target file is still locked' }
Start-Process -FilePath $TargetExe
Start-Sleep -Seconds 2
Remove-Item -LiteralPath $PSCommandPath -Force
"#;
    fs::write(&script, script_text).map_err(|e| e.to_string())?;
    let log_path = dir.join("selfupdate.log");
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    std::process::Command::new("powershell")
        .args([
            "-NoProfile",
            "-ExecutionPolicy",
            "Bypass",
            "-WindowStyle",
            "Hidden",
            "-File",
        ])
        .arg(&script)
        .arg("-WaitPid")
        .arg(std::process::id().to_string())
        .arg("-NewExe")
        .arg(new_exe)
        .arg("-TargetExe")
        .arg(target_exe)
        .arg("-LogPath")
        .arg(&log_path)
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("Не удалось запустить скрипт обновления: {}", e))?;
    Ok(())
}
