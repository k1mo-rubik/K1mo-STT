use std::env;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use windows_sys::Win32::System::IO::DeviceIoControl;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Ready,
    Missing,
    Incompatible,
    Error,
    Unchecked,
}

#[derive(Clone, Debug)]
pub struct Dependency {
    pub state: State,
    pub detail: String,
}

impl Dependency {
    fn new(state: State, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: detail.into(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct Report {
    pub ffmpeg: Dependency,
    pub python: Dependency,
    pub sherpa: Dependency,
    pub directml: Dependency,
}

const SHERPA_VERSION: &str = "2.0.3";

fn on_path(name: &OsStr, usable: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    env::split_paths(&env::var_os("PATH")?)
        .filter(|folder| !folder.as_os_str().is_empty())
        .map(|folder| folder.join(name))
        .find(|path| usable(path))
}

pub(crate) fn ffmpeg_executable() -> Result<PathBuf, String> {
    env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("ffmpeg.exe"))
        .filter(|path| path.is_file())
        .or_else(|| on_path(OsStr::new("ffmpeg.exe"), Path::is_file))
        .ok_or_else(|| "Поместите ffmpeg.exe рядом с k1mo-stt.exe или добавьте его в PATH.".into())
}

fn usable_python(path: &Path) -> bool {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return false;
    };
    if metadata.is_dir() {
        return false;
    }
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT == 0 {
        return true;
    }
    // App Installer's Store shortcut and a working packaged interpreter can both
    // be zero-byte AppExecLink files. Inspect the redirector's package identity.
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    let link = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path);
    let Ok(link) = link else {
        return path.is_file();
    };
    const FSCTL_GET_REPARSE_POINT: u32 = 0x900a8;
    let mut buffer = [0u8; 16_384];
    let mut used = 0;
    let ok = unsafe {
        DeviceIoControl(
            link.as_raw_handle(),
            FSCTL_GET_REPARSE_POINT,
            std::ptr::null(),
            0,
            buffer.as_mut_ptr().cast(),
            buffer.len() as u32,
            &mut used,
            std::ptr::null_mut(),
        )
    };
    // Windows reparse header (8 bytes), AppExecLink version (4), UTF-16 fields.
    const IO_REPARSE_TAG_APPEXECLINK: u32 = 0x8000_001b;
    if ok == 0 || used < 12 || !buffer.starts_with(&IO_REPARSE_TAG_APPEXECLINK.to_le_bytes()) {
        return path.is_file();
    }
    let fields: Vec<u16> = buffer[12..used as usize]
        .chunks_exact(2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .collect();
    !String::from_utf16_lossy(&fields)
        .to_ascii_lowercase()
        .contains("microsoft.desktopappinstaller_")
}

pub(crate) fn python_executable() -> Result<PathBuf, String> {
    if let Some(configured) = env::var_os("K1MO_PYTHON") {
        let mut path = PathBuf::from(configured);
        if !path.as_os_str().is_empty() && path.extension().is_none() {
            path.set_extension("exe");
        }
        if path.is_absolute() || path.components().count() > 1 {
            if usable_python(&path) {
                return Ok(path);
            }
        } else if let Some(found) = on_path(path.as_os_str(), usable_python) {
            return Ok(found);
        }
        return Err(format!("Проверьте путь K1MO_PYTHON: {}", path.display()));
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let embedded = dir.join("python").join("python.exe");
        if usable_python(&embedded) { return Ok(embedded); }
    }
    on_path(OsStr::new("python.exe"), usable_python).ok_or_else(|| {
        "Добавьте 64-разрядный Python в PATH или задайте путь к python.exe в K1MO_PYTHON.".into()
    })
}

fn read_output(mut output: File) -> std::io::Result<String> {
    output.rewind()?;
    let mut bytes = Vec::new();
    output.take(16 * 1024).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

// Redirect to anonymous temporary files so a full pipe or a child process
// inheriting a pipe cannot block the deadline or the reading thread.
fn probe(path: &Path, args: &[&str], seconds: u64) -> Result<String, Dependency> {
    let error =
        |err: std::io::Error| Dependency::new(State::Error, format!("{} · {err}", path.display()));
    let stdout = tempfile::tempfile().map_err(error)?;
    let stderr = tempfile::tempfile().map_err(error)?;
    let mut child = Command::new(path)
        .args(args)
        .creation_flags(0x0800_0000)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone().map_err(error)?)
        .stderr(stderr.try_clone().map_err(error)?)
        .spawn()
        .map_err(error)?;
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return read_output(stdout).map_err(error),
            Ok(Some(status)) => {
                let log = read_output(stderr).map_err(error)?;
                let message: String = log
                    .lines()
                    .next_back()
                    .unwrap_or("")
                    .chars()
                    .take(300)
                    .collect();
                return Err(Dependency::new(
                    State::Error,
                    format!("{} · {status} {message}", path.display()),
                ));
            }
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(40)),
            result => {
                let _ = child.kill();
                return Err(match result {
                    Err(err) => error(err),
                    _ => Dependency::new(
                        State::Error,
                        format!("{} · Нет ответа за {seconds} с.", path.display()),
                    ),
                });
            }
        }
    }
}

fn inspect_ffmpeg() -> Dependency {
    let path = match ffmpeg_executable() {
        Ok(path) => path,
        Err(detail) => return Dependency::new(State::Missing, detail),
    };
    let output = match probe(&path, &["-version"], 5) {
        Ok(output) => output,
        Err(failure) => return failure,
    };
    let version = output
        .lines()
        .find_map(|line| line.strip_prefix("ffmpeg version "))
        .and_then(|line| line.split_whitespace().next());
    match version {
        Some(version) => Dependency::new(State::Ready, format!("{version} · {}", path.display())),
        None => Dependency::new(
            State::Incompatible,
            format!("{} · Не удалось определить версию FFmpeg.", path.display()),
        ),
    }
}

const PYTHON_INFO: &str =
    "import json, struct, sys; print(json.dumps([sys.version_info[:3], struct.calcsize('P') * 8]))";

const SHERPA_INFO: &str = r#"
import json
from importlib import metadata
try:
    version = metadata.version('sherpa-onnx')
except metadata.PackageNotFoundError:
    print(json.dumps(['missing', '', '']))
else:
    try:
        from sherpa_onnx import (
            OfflineRecognizer,
            OfflineSpeakerDiarization, OfflineSpeakerDiarizationConfig,
            OfflineSpeakerSegmentationModelConfig, OfflineSpeakerSegmentationPyannoteModelConfig,
            SpeakerEmbeddingExtractorConfig, FastClusteringConfig,
        )
        if not callable(getattr(OfflineRecognizer, 'from_transducer', None)):
            raise ImportError("Отсутствует OfflineRecognizer.from_transducer для Parakeet.")
    except Exception as error:
        print(json.dumps(['broken', version, str(error)[:300]]))
    else:
        print(json.dumps(['ready', version, '']))
"#;

fn inspect_sherpa(path: &Path) -> Dependency {
    let output = match probe(path, &["-X", "utf8", "-c", SHERPA_INFO], 15) {
        Ok(output) => output,
        Err(failure) => return failure,
    };
    let line = output.lines().next_back().unwrap_or("");
    let Ok([state, version, detail]) = serde_json::from_str::<[String; 3]>(line) else {
        return Dependency::new(State::Error, "Не удалось прочитать версию sherpa-onnx.");
    };
    match state.as_str() {
        "ready" if version == SHERPA_VERSION => Dependency::new(State::Ready, version),
        "ready" => Dependency::new(
            State::Ready,
            format!("{version} · Рекомендуемая версия {SHERPA_VERSION}."),
        ),
        "missing" => Dependency::new(State::Missing, "Пакет отсутствует в выбранном Python."),
        _ => Dependency::new(
            State::Incompatible,
            format!("{version} · Ошибка импорта: {detail}"),
        ),
    }
}

const DIRECTML_INFO: &str = r#"
import json
try:
    import onnxruntime as ort
    import kaldi_native_fbank
except ImportError as error:
    print(json.dumps(["missing", str(error)]))
else:
    available = "DmlExecutionProvider" in ort.get_available_providers()
    print(json.dumps(["ready" if available else "incompatible", ort.__version__]))
"#;

fn inspect_directml(path: &Path) -> Dependency {
    let output = match probe(path, &["-X", "utf8", "-c", DIRECTML_INFO], 15) {
        Ok(output) => output,
        Err(error) => return error,
    };
    match serde_json::from_str::<[String; 2]>(output.lines().last().unwrap_or("")) {
        Ok([state, version]) if state == "ready" => Dependency::new(State::Ready, version),
        Ok([state, detail]) if state == "missing" => Dependency::new(State::Missing, detail),
        Ok([_, version]) => Dependency::new(
            State::Incompatible,
            format!("ONNX Runtime {version} без DirectML."),
        ),
        Err(_) => Dependency::new(State::Error, "Не удалось определить поддержку DirectML."),
    }
}

fn inspect_python() -> (Dependency, Dependency, Dependency) {
    let unchecked = Dependency::new(State::Unchecked, "Для проверки нужен совместимый Python.");
    let path = match python_executable() {
        Ok(path) => path,
        Err(detail) => {
            return (
                Dependency::new(State::Missing, detail),
                unchecked.clone(),
                unchecked,
            );
        }
    };
    let output = match probe(&path, &["-c", PYTHON_INFO], 5) {
        Ok(output) => output,
        Err(failure) => return (failure, unchecked.clone(), unchecked),
    };
    let line = output.lines().next_back().unwrap_or("");
    let Ok(([major, minor, patch], bits)) = serde_json::from_str::<([u16; 3], u16)>(line) else {
        let detail = format!("{} · Версия Python не определена.", path.display());
        return (
            Dependency::new(State::Incompatible, detail),
            unchecked.clone(),
            unchecked,
        );
    };
    let detail = format!("{major}.{minor}.{patch} · {bits}-бит · {}", path.display());
    if bits != 64 || major != 3 || minor < 8 {
        let reason = format!("{detail}. Нужен 64-разрядный Python 3.8 или новее.");
        return (
            Dependency::new(State::Incompatible, reason),
            unchecked.clone(),
            unchecked,
        );
    }
    (
        Dependency::new(State::Ready, detail),
        inspect_sherpa(&path),
        inspect_directml(&path),
    )
}

pub fn inspect() -> Report {
    let ffmpeg = inspect_ffmpeg();
    let (python, sherpa, directml) = inspect_python();
    Report {
        ffmpeg,
        python,
        sherpa,
        directml,
    }
}
