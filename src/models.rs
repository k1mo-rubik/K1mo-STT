use sha2::{Digest, Sha256};
use std::cell::Cell;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::Duration;
use tempfile::NamedTempFile;

const WHISPER_REPO: &str = "ggerganov/whisper.cpp";
const WHISPER_REVISION: &str = "5359861c739e955e79d9a303bcbc70fb988958b1";
const PARAKEET_REPO: &str = "csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8";
const PARAKEET_REVISION: &str = "ed5d745623472f97cfc2e6c2916ee248798fc5a8";

struct ModelFile {
    name: &'static str,
    bytes: u64,
    sha256: &'static str,
}

enum Package {
    Whisper(ModelFile),
    Parakeet(&'static [ModelFile]),
}

pub struct Model {
    pub id: &'static str,
    pub name: &'static str,
    pub detail: &'static str,
    pub use_case: &'static str,
    package: Package,
}

// The ONNX conversion and quantization are by the sherpa-onnx project.
// Original weights: https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3 (CC BY 4.0).
const PARAKEET_FILES: &[ModelFile] = &[
    ModelFile {
        name: "encoder.int8.onnx",
        bytes: 652_282_294,
        sha256: "1afbe69c1ffdabee94755f42e4daf1d93549131a3da11356bda84fcef0f2c479",
    },
    ModelFile {
        name: "decoder.int8.onnx",
        bytes: 11_845_274,
        sha256: "0222a86147299d4dee90edf95b6d13827edb42ad8b7c9cf0b2582f030937c0b5",
    },
    ModelFile {
        name: "joiner.int8.onnx",
        bytes: 6_355_277,
        sha256: "cbd02f3696e9944970111fb439d9c3fd365a80374565f13f2b9c7007d253fc98",
    },
    ModelFile {
        name: "tokens.txt",
        bytes: 93_939,
        sha256: "d58544679ea4bc6ac563d1f545eb7d474bd6cfa467f0a6e2c1dc1c7d37e3c35d",
    },
];

pub const MODELS: &[Model] = &[
    Model {
        id: "tiny",
        name: "Whisper Tiny",
        detail: "74 МиБ · Русский, английский и другие языки",
        use_case: "Короткие голосовые заметки на компьютере с небольшим объёмом памяти.",
        package: Package::Whisper(ModelFile {
            name: "ggml-tiny.bin",
            bytes: 77_691_713,
            sha256: "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
        }),
    },
    Model {
        id: "base",
        name: "Whisper Base",
        detail: "141 МиБ · Русский, английский и другие языки",
        use_case: "Повседневная диктовка сообщений и писем на нескольких языках.",
        package: Package::Whisper(ModelFile {
            name: "ggml-base.bin",
            bytes: 147_951_465,
            sha256: "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
        }),
    },
    Model {
        id: "base.en",
        name: "Whisper Base English",
        detail: "141 МиБ · Только английский",
        use_case: "Диктовка и расшифровка англоязычных заметок компактной моделью.",
        package: Package::Whisper(ModelFile {
            name: "ggml-base.en.bin",
            bytes: 147_964_211,
            sha256: "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
        }),
    },
    Model {
        id: "small",
        name: "Whisper Small",
        detail: "465 МиБ · Русский, английский и другие языки",
        use_case: "Интервью и рабочие разговоры, где небольшим моделям трудно разобрать слова.",
        package: Package::Whisper(ModelFile {
            name: "ggml-small.bin",
            bytes: 487_601_967,
            sha256: "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
        }),
    },
    Model {
        id: "parakeet-tdt-0.6b-v3-int8",
        name: "NVIDIA Parakeet TDT 0.6B v3 INT8",
        detail: "640 МиБ · 25 европейских языков, включая русский и английский",
        use_case: "Диктовка и расшифровка записей встреч с автоматической пунктуацией.",
        package: Package::Parakeet(PARAKEET_FILES),
    },
    Model {
        id: "large-v3-turbo-q5_0",
        name: "Whisper Large V3 Turbo Q5",
        detail: "547 МиБ · Русский, английский и другие языки",
        use_case: "Расшифровка лекций с квантованной Turbo при ограниченной памяти.",
        package: Package::Whisper(ModelFile {
            name: "ggml-large-v3-turbo-q5_0.bin",
            bytes: 574_041_195,
            sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
        }),
    },
    Model {
        id: "large-v3-turbo",
        name: "Whisper Large V3 Turbo",
        detail: "1,51 ГиБ · Русский, английский и другие языки",
        use_case: "Длинные записи и серии интервью, когда важно время обработки.",
        package: Package::Whisper(ModelFile {
            name: "ggml-large-v3-turbo.bin",
            bytes: 1_624_555_275,
            sha256: "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
        }),
    },
    Model {
        id: "large-v3",
        name: "Whisper Large V3",
        detail: "2,88 ГиБ · Русский, английский и другие языки",
        use_case: "Подробная расшифровка сложной речи, когда точность важнее скорости.",
        package: Package::Whisper(ModelFile {
            name: "ggml-large-v3.bin",
            bytes: 3_095_033_483,
            sha256: "64d182b440b98d5203c4f9bd541544d84c605196c4f7b845dfa11fb23594d1e2",
        }),
    },
];

pub(super) fn model(id: &str) -> Result<&'static Model, String> {
    MODELS
        .iter()
        .find(|m| m.id == id)
        .ok_or_else(|| "Неизвестная модель".into())
}

impl Model {
    pub fn is_parakeet(&self) -> bool {
        matches!(self.package, Package::Parakeet(_))
    }

    pub(super) fn filename(&self) -> &'static str {
        match &self.package {
            Package::Whisper(file) => file.name,
            Package::Parakeet(_) => self.id,
        }
    }

    pub(super) fn whisper_sha256(&self) -> Option<&'static str> {
        match &self.package {
            Package::Whisper(file) => Some(file.sha256),
            Package::Parakeet(_) => None,
        }
    }
}

fn right_size(path: &Path, file: &ModelFile) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == file.bytes)
}

pub fn is_ready(dir: &Path, id: &str) -> bool {
    model(id).is_ok_and(|model| {
        let path = dir.join(model.filename());
        match &model.package {
            Package::Whisper(file) => right_size(&path, file),
            Package::Parakeet(files) => {
                fs::read_to_string(path.join(".revision")).is_ok_and(|rev| rev == PARAKEET_REVISION)
                    && files.iter().all(|f| right_size(&path.join(f.name), f))
            }
        }
    })
}

pub(super) fn disk_error(e: io::Error) -> String {
    format!("Ошибка доступа к файлу модели: {e}")
}

fn verified(path: &Path, spec: &ModelFile) -> Result<bool, String> {
    if !right_size(path, spec) {
        return Ok(false);
    }
    let mut file = File::open(path).map_err(disk_error)?;
    let mut digest = Sha256::new();
    io::copy(&mut file, &mut digest).map_err(disk_error)?;
    Ok(format!("{:x}", digest.finalize()) == spec.sha256)
}

pub fn download(dir: &Path, id: &str, progress: impl Fn(u8)) -> Result<(), String> {
    let model = model(id)?;
    fs::create_dir_all(dir).map_err(disk_error)?;
    // Keep Whisper's original lock name so older app instances cooperate.
    let lock = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(format!("{}.lock", model.filename())))
        .map_err(disk_error)?;
    lock.lock().map_err(disk_error)?;
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(20)))
        .timeout_per_read(Some(Duration::from_secs(60)))
        .build()
        .into();
    let destination = dir.join(model.filename());
    let last = Cell::new(0);
    progress(0);
    let report = |received: u64, total: u64| {
        let percent = (received * 100 / total).min(99) as u8;
        if last.replace(percent) != percent {
            progress(percent);
        }
    };
    match &model.package {
        Package::Whisper(file) => {
            if !verified(&destination, file)? {
                let url = format!(
                    "https://huggingface.co/{WHISPER_REPO}/resolve/{WHISPER_REVISION}/{}",
                    file.name
                );
                fetch(&agent, &url, &destination, file, |bytes| {
                    report(bytes, file.bytes)
                })?;
            }
        }
        Package::Parakeet(files) => {
            let backup = dir.join(format!(".{}.previous", model.id));
            // Recover the directory swap if the previous process exited between renames.
            if backup.exists() && !destination.exists() {
                fs::rename(&backup, &destination).map_err(disk_error)?;
            }
            let mut complete = is_ready(dir, id);
            if complete {
                for file in *files {
                    if !verified(&destination.join(file.name), file)? {
                        complete = false;
                        break;
                    }
                }
            }
            if !complete {
                let staging = dir.join(format!(".{}.installing", model.id));
                fs::create_dir_all(&staging).map_err(disk_error)?;
                let total = files.iter().map(|f| f.bytes).sum();
                let mut completed = 0;
                for file in *files {
                    let path = staging.join(file.name);
                    // Retain completed, verified members across interrupted downloads.
                    if !verified(&path, file)? && !reuse_member(&destination, &path, file)? {
                        let url = format!(
                            "https://huggingface.co/{PARAKEET_REPO}/resolve/{PARAKEET_REVISION}/{}",
                            file.name
                        );
                        fetch(&agent, &url, &path, file, |bytes| {
                            report(completed + bytes, total)
                        })?;
                    }
                    completed += file.bytes;
                    report(completed, total);
                }
                fs::write(staging.join(".revision"), PARAKEET_REVISION).map_err(disk_error)?;
                publish_bundle(&staging, &destination, &backup)?;
            }
            // A successful activation can also finish cleanup after a previous crash.
            if backup.is_dir() {
                let _ = fs::remove_dir_all(backup);
            }
        }
    }
    progress(100);
    Ok(())
}

fn reuse_member(bundle: &Path, staged: &Path, spec: &ModelFile) -> Result<bool, String> {
    let installed = bundle.join(spec.name);
    if !right_size(&installed, spec) {
        return Ok(false);
    }
    // Copy into a fresh file: an interrupted repair must leave the active
    // bundle intact, and a partial copy must never be published as a member.
    let mut temporary = NamedTempFile::new_in(staged.parent().unwrap()).map_err(disk_error)?;
    let mut source = File::open(installed).map_err(disk_error)?;
    io::copy(&mut source, temporary.as_file_mut()).map_err(disk_error)?;
    if !verified(temporary.path(), spec)? {
        return Ok(false);
    }
    temporary.as_file().sync_all().map_err(disk_error)?;
    temporary.persist(staged).map_err(|e| disk_error(e.error))?;
    match fs::remove_file(staged.with_extension("part")) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(disk_error(e)),
        _ => Ok(true),
    }
}

fn publish_bundle(staging: &Path, destination: &Path, backup: &Path) -> Result<(), String> {
    let replacing = destination.exists();
    if replacing {
        if backup.is_dir() {
            fs::remove_dir_all(backup).map_err(disk_error)?;
        }
        fs::rename(destination, backup).map_err(disk_error)?;
    }
    if let Err(error) = fs::rename(staging, destination) {
        if replacing {
            fs::rename(backup, destination).map_err(disk_error)?;
        }
        return Err(disk_error(error));
    }
    Ok(())
}

fn fetch(
    agent: &ureq::Agent,
    url: &str,
    destination: &Path,
    file: &ModelFile,
    progress: impl Fn(u64),
) -> Result<(), String> {
    fetch_with_retries(
        agent,
        url,
        destination,
        file,
        progress,
        3,
        Duration::from_secs(1),
    )
}

enum TransferError {
    Retry(String),
    RetryWithoutRange(String),
    Stop(String),
}

impl From<io::Error> for TransferError {
    fn from(error: io::Error) -> Self {
        Self::Stop(disk_error(error))
    }
}

fn fetch_with_retries(
    agent: &ureq::Agent,
    url: &str,
    destination: &Path,
    spec: &ModelFile,
    progress: impl Fn(u64),
    max_retries: u32,
    backoff: Duration,
) -> Result<(), String> {
    let partial = destination.with_extension("part");
    // download() holds the per-model lock throughout staging and publication.
    let mut output = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&partial)
        .map_err(disk_error)?;
    let mut retries = 0;
    let mut full_request = false;
    let mut inherited_prefix = output.metadata().map_err(disk_error)?.len() > 0;
    loop {
        let mut offset = output.metadata().map_err(disk_error)?.len();
        if offset >= spec.bytes {
            if offset == spec.bytes && verified(&partial, spec)? {
                output.sync_all().map_err(disk_error)?;
                drop(output);
                return fs::rename(&partial, destination).map_err(disk_error);
            }
            output.set_len(0).map_err(disk_error)?;
            offset = 0;
            progress(0);
            if !inherited_prefix {
                return Err(format!(
                    "Файл {} не прошёл проверку размера или SHA-256.",
                    spec.name
                ));
            }
            // A prefix left by another run can be corrupt. Start this file
            // once from scratch, never modifying the installed version.
            inherited_prefix = false;
        }
        progress(offset);
        output.seek(SeekFrom::Start(offset)).map_err(disk_error)?;
        let requested = if full_request { 0 } else { offset };
        let reason = match receive(agent, url, spec, &mut output, requested, offset, &progress) {
            Ok(()) => continue,
            Err(TransferError::Stop(reason)) => return Err(reason),
            Err(TransferError::Retry(reason)) => reason,
            Err(TransferError::RetryWithoutRange(reason)) => {
                full_request = true;
                reason
            }
        };
        if retries == max_retries {
            let saved = output.metadata().map_err(disk_error)?.len();
            return Err(format!(
                "Загрузка {} прервалась: {reason}. Сохранено {saved} из {} байт для продолжения.",
                spec.name, spec.bytes
            ));
        }
        std::thread::sleep(backoff * (1 << retries));
        retries += 1;
    }
}

fn receive(
    agent: &ureq::Agent,
    url: &str,
    spec: &ModelFile,
    output: &mut File,
    requested: u64,
    saved: u64,
    progress: &impl Fn(u64),
) -> Result<(), TransferError> {
    let mut request = agent.get(url).header("Accept-Encoding", "identity");
    if requested > 0 {
        request = request.header("Range", format!("bytes={requested}-"));
    }
    let mut response = request.call().map_err(|error| match error {
        ureq::Error::StatusCode(416) if requested > 0 => {
            TransferError::RetryWithoutRange(error.to_string())
        }
        ureq::Error::StatusCode(408 | 429 | 500..=599)
        | ureq::Error::Protocol(_)
        | ureq::Error::Io(_)
        | ureq::Error::Timeout(_)
        | ureq::Error::HostNotFound
        | ureq::Error::ConnectionFailed => TransferError::Retry(error.to_string()),
        _ => TransferError::Stop(format!("Не удалось скачать {}: {error}", spec.name)),
    })?;
    let headers = response.headers();
    if let Some(value) = headers.get("Content-Encoding")
        && !value.as_bytes().eq_ignore_ascii_case(b"identity")
    {
        return Err(TransferError::Stop(
            "Сервер изменил кодирование файла модели.".into(),
        ));
    }
    let range = match response.status().as_u16() {
        200 if !headers.contains_key("Content-Range") => 0..spec.bytes,
        206 => headers
            .get("Content-Range")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| content_range(v, requested, spec.bytes))
            .ok_or_else(|| {
                TransferError::RetryWithoutRange("Некорректный Content-Range сервера".into())
            })?,
        status => {
            return Err(TransferError::Stop(format!(
                "Неожиданный HTTP-ответ {status} для {}.",
                spec.name
            )));
        }
    };
    if let Some(length) = headers.get("Content-Length")
        && length.to_str().ok().and_then(|v| v.parse::<u64>().ok()) != Some(range.end - range.start)
    {
        return Err(TransferError::Stop(format!(
            "Сервер указал неверный размер {}.",
            spec.name
        )));
    }
    // When the origin ignores Range, skip the already saved prefix in its
    // full response. A second interruption before that point costs no progress.
    let mut position = range.start;
    let mut reader = response.body_mut().as_reader();
    let mut buffer = vec![0_u8; 64 * 1024];
    loop {
        let count = reader
            .read(&mut buffer)
            .map_err(|e| TransferError::Retry(e.to_string()))?;
        if count == 0 {
            break;
        }
        let end = position + count as u64;
        if end > range.end {
            output.set_len(saved)?;
            return Err(TransferError::Stop(format!(
                "Ответ для {} превышает объявленный размер.",
                spec.name
            )));
        }
        let skip = saved.saturating_sub(position).min(count as u64) as usize;
        if skip < count {
            output.write_all(&buffer[skip..count])?;
            progress(end);
        }
        position = end;
    }
    if position != range.end {
        return Err(TransferError::Retry(
            "Ответ сервера закончился раньше ожидаемого".into(),
        ));
    }
    if position <= saved {
        return Err(TransferError::Stop(
            "Сервер не передал оставшуюся часть модели.".into(),
        ));
    }
    Ok(())
}

fn content_range(header: &str, requested: u64, expected: u64) -> Option<std::ops::Range<u64>> {
    let (unit, numbers) = header.trim().split_once(' ')?;
    let (bounds, total) = numbers.split_once('/')?;
    let (start, end) = bounds.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if !unit.eq_ignore_ascii_case("bytes")
        || start != requested
        || end < start
        || end >= expected
        || total.parse::<u64>().ok()? != expected
    {
        return None;
    }
    Some(start..end + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_swap_restores_previous_directory_if_publication_fails() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("model");
        let staging = dir.path().join("staging");
        let backup = dir.path().join("backup");
        fs::create_dir(&destination).unwrap();
        fs::write(destination.join("tokens.txt"), "old").unwrap();

        assert!(publish_bundle(&staging, &destination, &backup).is_err());
        assert_eq!(fs::read(destination.join("tokens.txt")).unwrap(), b"old");
        assert!(!backup.exists());

        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("tokens.txt"), "updated").unwrap();
        publish_bundle(&staging, &destination, &backup).unwrap();
        assert_eq!(
            fs::read(destination.join("tokens.txt")).unwrap(),
            b"updated"
        );
        assert_eq!(fs::read(backup.join("tokens.txt")).unwrap(), b"old");
    }

    const ABC: ModelFile = ModelFile {
        name: "model.bin",
        bytes: 3,
        sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
    };

    fn serve(
        replies: Vec<(Option<&'static str>, &'static str)>,
    ) -> (String, std::thread::JoinHandle<()>) {
        use std::io::BufRead;
        use std::net::TcpListener;
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/model.bin", listener.local_addr().unwrap());
        let worker = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            for (expected_range, response) in replies {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                let mut client = loop {
                    match listener.accept() {
                        Ok((client, _)) => break client,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("Expected a request for {expected_range:?}: {e}"),
                    }
                };
                client.set_nonblocking(false).unwrap();
                client
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let headers: Vec<_> = io::BufReader::new(&client)
                    .lines()
                    .map(Result::unwrap)
                    .take_while(|line| !line.is_empty())
                    .collect();
                let range = headers
                    .iter()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(key, _)| key.eq_ignore_ascii_case("Range"))
                    .map(|(_, value)| value.trim());
                assert_eq!(range, expected_range);
                client.write_all(response.as_bytes()).unwrap();
            }
        });
        (url, worker)
    }

    fn fetch_mock(
        destination: &Path,
        retries: u32,
        responses: Vec<(Option<&'static str>, &'static str)>,
    ) -> Result<(), String> {
        let agent = ureq::Agent::config_builder().proxy(None).build().into();
        let (url, server) = serve(responses);
        let result = fetch_with_retries(
            &agent,
            &url,
            destination,
            &ABC,
            |_| {},
            retries,
            Duration::ZERO,
        );
        server.join().unwrap();
        result
    }

    const FULL: &str = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nabc";
    const BROKEN: &str = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nab";
    const TAIL: &str = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-2/3\r\nContent-Length: 1\r\nConnection: close\r\n\r\nc";

    #[test]
    fn interrupted_download_can_resume_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("model.bin");
        fs::write(&destination, b"old").unwrap();
        assert!(fetch_mock(&destination, 0, vec![(None, BROKEN)]).is_err());
        assert_eq!(fs::read(destination.with_extension("part")).unwrap(), b"ab");
        assert_eq!(fs::read(&destination).unwrap(), b"old");
        fetch_mock(&destination, 0, vec![(Some("bytes=2-"), TAIL)]).unwrap();
        assert!(verified(&destination, &ABC).unwrap());
        assert!(!destination.with_extension("part").exists());
    }

    #[test]
    fn a_read_timeout_leaves_the_partial_available() {
        use std::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(ABC.name);
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let url = format!("http://{}/slow", listener.local_addr().unwrap());
        let (done, release) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut client, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            assert!(client.read(&mut request).unwrap() > 0);
            client.write_all(BROKEN.as_bytes()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        });
        let agent = ureq::Agent::config_builder()
            .proxy(None)
            .timeout_per_read(Some(Duration::from_millis(400)))
            .build()
            .into();
        let failure =
            fetch_with_retries(&agent, &url, &destination, &ABC, |_| {}, 0, Duration::ZERO);
        done.send(()).unwrap();
        server.join().unwrap();
        assert!(failure.is_err());
        assert_eq!(fs::read(destination.with_extension("part")).unwrap(), b"ab");
        assert!(!destination.exists());
    }

    #[test]
    fn retries_an_interrupted_request_and_handles_range_ignored_by_origin() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(ABC.name);
        let shorter_full = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\na";
        fetch_mock(
            &destination,
            2,
            vec![
                (None, BROKEN),
                (Some("bytes=2-"), shorter_full),
                (Some("bytes=2-"), FULL),
            ],
        )
        .unwrap();
        assert!(verified(&destination, &ABC).unwrap());
    }

    #[test]
    fn invalid_range_cannot_contribute_bytes_and_triggers_full_request() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(ABC.name);
        fs::write(destination.with_extension("part"), b"ab").unwrap();
        let wrong = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 1-2/3\r\nContent-Length: 2\r\nConnection: close\r\n\r\nxx";
        fetch_mock(
            &destination,
            1,
            vec![(Some("bytes=2-"), wrong), (None, FULL)],
        )
        .unwrap();
        assert!(verified(&destination, &ABC).unwrap());
        for invalid in [
            "bytes 2-2/4",
            "bytes 2-3/3",
            "bits 2-2/3",
            "bytes 2-1/3",
            "bytes */3",
        ] {
            assert!(content_range(invalid, 2, 3).is_none());
        }
    }

    #[test]
    fn corrupt_prefix_restarts_cleanly_and_bad_download_never_replaces_installed_file() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(ABC.name);
        fs::write(&destination, b"abc").unwrap();
        let bad = "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad";
        assert!(fetch_mock(&destination, 0, vec![(None, bad)]).is_err());
        assert!(verified(&destination, &ABC).unwrap());
        fs::write(destination.with_extension("part"), b"zz").unwrap();
        fetch_mock(
            &destination,
            0,
            vec![(Some("bytes=2-"), TAIL), (None, FULL)],
        )
        .unwrap();
        assert!(verified(&destination, &ABC).unwrap());
    }

    #[test]
    fn complete_partial_is_verified_and_published_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join(ABC.name);
        fs::write(destination.with_extension("part"), b"abc").unwrap();
        fetch_mock(&destination, 0, vec![]).unwrap();
        assert!(verified(&destination, &ABC).unwrap());
    }

    #[test]
    fn bundle_repair_reuses_an_intact_installed_member() {
        let dir = tempfile::tempdir().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let installed = dir.path().join(ABC.name);
        let staged = staging.path().join(ABC.name);
        fs::write(&installed, b"abc").unwrap();
        fs::write(staged.with_extension("part"), b"a").unwrap();
        assert!(reuse_member(dir.path(), &staged, &ABC).unwrap());
        assert!(verified(&staged, &ABC).unwrap());
        assert!(verified(&installed, &ABC).unwrap());
        assert!(!staged.with_extension("part").exists());
    }
}
