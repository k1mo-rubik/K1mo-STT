use crate::{BackgroundQuery, panel, title};
use eframe::egui;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::windows::{fs::OpenOptionsExt, process::CommandExt},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Deserialize)]
struct Channel {
    url: String,
}

#[derive(Clone, Deserialize)]
struct Release {
    version: String,
    sha256: String,
    bytes: u64,
}

fn version_parts(text: &str) -> Result<[u16; 4], String> {
    let parts: Vec<_> = text.split('.').collect();
    let mut values = [0; 4];
    if !(3..=4).contains(&parts.len()) {
        return Err("Некорректная версия релиза.".into());
    }
    for (slot, part) in values.iter_mut().zip(parts) {
        if !part.bytes().all(|n| n.is_ascii_digit()) {
            return Err("Некорректная версия релиза.".into());
        }
        *slot = part.parse().map_err(|_| "Некорректная версия релиза.")?;
    }
    Ok(values)
}

fn installer_name(version: &str) -> String {
    format!("K1mo-STT-{version}-Windows-x64-Setup.exe")
}

fn client() -> ureq::Agent {
    ureq::Agent::config_builder()
        .https_only(true)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_per_read(Some(Duration::from_secs(45)))
        .timeout_global(Some(Duration::from_secs(1800)))
        .build()
        .into()
}

fn message(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn read_channel() -> Result<Option<String>, String> {
    let exe = std::env::current_exe().map_err(message)?;
    let dir = exe
        .parent()
        .ok_or("Не удалось определить папку приложения.")?;
    if dir.join("portable.flag").exists() {
        return Ok(None);
    }
    let bytes = match fs::read(dir.join("update-channel.json")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other.map_err(message)?,
    };
    let channel: Channel = serde_json::from_slice(&bytes).map_err(message)?;
    if !channel.url.starts_with("https://") || !channel.url.ends_with("/latest.json") {
        return Err("Неверный адрес канала обновлений.".into());
    }
    Ok(Some(channel.url))
}

fn check(feed: &str) -> Result<Option<Release>, String> {
    let mut response = client().get(feed).call().map_err(message)?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(16 * 1024)
        .read_to_vec()
        .map_err(message)?;
    parse_offer(&bytes)
}

fn parse_offer(bytes: &[u8]) -> Result<Option<Release>, String> {
    let release: Release = serde_json::from_slice(bytes).map_err(message)?;
    if version_parts(&release.version)? <= version_parts(VERSION)? {
        return Ok(None);
    }
    if release.bytes == 0
        || release.bytes > 2 * 1024 * 1024 * 1024
        || release.sha256.len() != 64
        || !release.sha256.bytes().all(|c| c.is_ascii_hexdigit())
    {
        return Err("В описании обновления неверный размер или SHA-256.".into());
    }
    Ok(Some(release))
}

fn verify_publisher(path: &Path, app: &Path, version: &str) -> Result<(), String> {
    let shell = PathBuf::from(std::env::var_os("SystemRoot").ok_or("Отсутствует SystemRoot.")?)
        .join("System32/WindowsPowerShell/v1.0/powershell.exe");
    let result = Command::new(shell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            include_str!("verify-update.ps1"),
        ])
        .env("K1MO_UPDATE_EXE", path)
        .env("K1MO_APP_EXE", app)
        .env("K1MO_UPDATE_VERSION", version)
        .creation_flags(0x08000000)
        .output()
        .map_err(message)?;
    if result.status.success() {
        Ok(())
    } else {
        Err(
            "Windows не подтвердила доверенную подпись издателя K1mo STT или версию установщика."
                .into(),
        )
    }
}

struct Verified {
    path: PathBuf,
    // The same file stays locked against replacement from verification to launch.
    _guard: File,
}

fn cache_dir() -> Result<PathBuf, String> {
    Ok(
        PathBuf::from(std::env::var_os("LOCALAPPDATA").ok_or("Отсутствует LocalAppData.")?)
            .join("K1mo-STT/updates"),
    )
}

fn download(feed: &str, release: &Release) -> Result<Verified, String> {
    let name = installer_name(&release.version);
    let base = feed
        .strip_suffix("latest.json")
        .ok_or("Неверный адрес обновлений.")?;
    let mut response = client()
        .get(format!("{base}{name}"))
        .call()
        .map_err(message)?;
    let dir = cache_dir()?;
    fs::create_dir_all(&dir).map_err(message)?;
    let mut tmp = tempfile::Builder::new()
        .prefix("candidate-")
        .suffix(".exe")
        .tempfile_in(&dir)
        .map_err(message)?;
    let size = io::copy(
        &mut response.body_mut().as_reader().take(release.bytes + 1),
        tmp.as_file_mut(),
    )
    .map_err(message)?;
    if size != release.bytes {
        return Err("Размер загруженного обновления не совпал.".into());
    }
    let candidate = tmp.into_temp_path();
    let guard = lock_matching_file(&candidate, &release.sha256)?;
    verify_publisher(
        &candidate,
        &std::env::current_exe().map_err(message)?,
        &release.version,
    )?;
    drop(guard);
    let path = dir.join(name);
    candidate.persist(&path).map_err(message)?;
    // Recheck after the rename, then keep this exact file locked for launch.
    let guard = lock_matching_file(&path, &release.sha256)?;
    Ok(Verified {
        path,
        _guard: guard,
    })
}

fn lock_matching_file(path: &Path, digest: &str) -> Result<File, String> {
    let mut guard = OpenOptions::new()
        .read(true)
        .share_mode(1)
        .open(path)
        .map_err(message)?;
    let mut hash = Sha256::new();
    io::copy(&mut guard, &mut hash).map_err(message)?;
    if !format!("{:x}", hash.finalize()).eq_ignore_ascii_case(digest) {
        return Err("Контрольная сумма обновления не совпала.".into());
    }
    Ok(guard)
}

pub struct Updates {
    channel: Result<Option<String>, String>,
    available: BackgroundQuery<Option<Release>>,
    verified: BackgroundQuery<Verified>,
    launch_error: Option<String>,
}

impl Default for Updates {
    fn default() -> Self {
        let channel = read_channel();
        if matches!(channel, Ok(Some(_)))
            && let Ok(dir) = cache_dir()
        {
            // A completed upgrade no longer needs its downloaded installer.
            let _ = fs::remove_file(dir.join(installer_name(VERSION)));
        }
        Self {
            channel,
            available: BackgroundQuery::NotStarted,
            verified: BackgroundQuery::NotStarted,
            launch_error: None,
        }
    }
}

impl Updates {
    fn check_now(&mut self, ctx: &egui::Context) {
        if let Ok(Some(url)) = self.channel.clone() {
            self.verified = BackgroundQuery::NotStarted;
            self.launch_error = None;
            self.available.start(ctx, move || check(&url));
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        if matches!(self.available, BackgroundQuery::NotStarted) {
            self.check_now(ctx);
        }
        self.available.poll();
        self.verified.poll();
    }

    pub fn offered(&self) -> bool {
        matches!(self.available, BackgroundQuery::Ready(Some(_)))
    }

    pub fn show(&mut self, ui: &mut egui::Ui, idle: bool) {
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Обновления", 20.));
            ui.label(format!("Текущая версия · {VERSION}"));
            let url = match &self.channel {
                Ok(Some(url)) => url.clone(),
                Ok(None) => {
                    ui.label("Канал обновлений в этой сборке не подключён.");
                    return;
                }
                Err(e) => {
                    ui.label(e);
                    return;
                }
            };
            match &self.available {
                BackgroundQuery::Running(_) => {
                    ui.label("Проверяем версию…");
                }
                BackgroundQuery::Failed(e) => {
                    ui.label(format!("Не удалось проверить обновления. {e}"));
                }
                BackgroundQuery::Ready(None) => {
                    ui.label("Установлена актуальная версия.");
                }
                BackgroundQuery::Ready(Some(r)) => {
                    ui.strong(format!("Доступна версия {}", r.version));
                }
                _ => {}
            }
            match &self.verified {
                BackgroundQuery::Running(_) => {
                    ui.label("Скачиваем установщик и проверяем подпись…");
                }
                BackgroundQuery::Failed(e) => {
                    ui.label(e);
                }
                BackgroundQuery::Ready(file) => {
                    ui.label("Подпись проверена. Сохраните правки перед закрытием приложения.");
                    if ui
                        .add_enabled(
                            idle,
                            egui::Button::new("Закрыть приложение и открыть установщик"),
                        )
                        .clicked()
                    {
                        match Command::new(&file.path).arg("/NORESTART").spawn() {
                            Ok(_) => ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close),
                            Err(e) => self.launch_error = Some(e.to_string()),
                        }
                    }
                }
                _ => {}
            }
            if let Some(e) = &self.launch_error {
                ui.label(e);
            }
            if let BackgroundQuery::Ready(Some(release)) = &self.available
                && matches!(
                    self.verified,
                    BackgroundQuery::NotStarted | BackgroundQuery::Failed(_)
                )
                && ui.button("Скачать и проверить").clicked()
            {
                let release = release.clone();
                self.verified
                    .start(ui.ctx(), move || download(&url, &release));
            }
            if !matches!(self.available, BackgroundQuery::Running(_))
                && !matches!(self.verified, BackgroundQuery::Running(_))
                && ui.button("Проверить обновления").clicked()
            {
                self.check_now(ui.ctx());
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn update_order_matches_windows_resource_versions() {
        assert!(version_parts("0.12.0").unwrap() > version_parts("0.2.9").unwrap());
        assert_eq!(version_parts("1.0.0"), version_parts("1.0.0.0"));
        for input in ["-1.0.0", "3/4.0.0", "1.0", "1.0.65536"] {
            assert!(version_parts(input).is_err());
        }
    }
    #[test]
    fn unsigned_installer_is_rejected_by_windows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("unsigned.exe");
        fs::write(&path, b"unsigned fixture").unwrap();
        assert!(verify_publisher(&path, &std::env::current_exe().unwrap(), "1.0.0").is_err());
    }

    #[test]
    fn accepts_newer_manifests_and_rejects_invalid_downloads() {
        let offer = |version: &str, bytes: u64, hash: &str| {
            parse_offer(
                serde_json::json!({"version":version, "sha256":hash, "bytes":bytes})
                    .to_string()
                    .as_bytes(),
            )
        };
        let sha = "a".repeat(64);
        assert!(offer(VERSION, 10, &sha).unwrap().is_none());
        assert!(offer("9.0.0", 10, &sha).unwrap().is_some());
        assert!(offer("9.0.0", 0, &sha).is_err());
        assert!(offer("9.0.0", 10, "wrong").is_err());
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("payload");
        fs::write(&file, b"test").unwrap();
        assert!(lock_matching_file(&file, &sha).is_err());
        let guard = lock_matching_file(&file, &format!("{:x}", Sha256::digest(b"test"))).unwrap();
        assert!(fs::write(&file, b"changed").is_err());
        drop(guard);
    }
}
