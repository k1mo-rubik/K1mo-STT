use sha2::{Digest, Sha256};
#[cfg(not(windows))]
use std::fs;
#[cfg(windows)]
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use whisper_rs::{
    FullParams, SamplingStrategy, WhisperContext, WhisperContextParameters, WhisperState,
};

use crate::vocabulary::{Entry, Matcher};

#[path = "acceleration.rs"]
mod acceleration;
pub use acceleration::{
    AccelerationStatus, Backend, DevicePreference, acceleration_status, clear_device_status,
    request_device_inventory,
};

#[path = "models.rs"]
mod models;
pub use models::{MODELS, Model, download, is_ready};
use models::{disk_error, model};

#[derive(Clone)]
pub struct ResidentModel {
    pub name: &'static str,
    pub device: Option<String>,
}

// Only one set of weights is kept. Track its lifetime even while recognition
// holds the cache mutex, without making the settings window wait for inference.
static RESIDENT: Mutex<Option<ResidentModel>> = Mutex::new(None);

struct Residency;

impl Residency {
    fn new(model: &Model, device: Option<String>) -> Self {
        *RESIDENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(ResidentModel {
            name: model.name,
            device,
        });
        Self
    }
}

impl Drop for Residency {
    fn drop(&mut self) {
        RESIDENT.lock().unwrap_or_else(|e| e.into_inner()).take();
    }
}

pub fn resident_model() -> Option<ResidentModel> {
    // A Parakeet process may exit externally between requests.
    if let Ok(mut cache) = CACHE.try_lock()
        && cache
            .parakeet
            .as_mut()
            .is_some_and(|loaded| !loaded.worker.is_alive())
    {
        cache.parakeet = None;
        clear_device_status();
    }
    RESIDENT.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

// Keep the selected model in memory across recordings. Each utterance gets
// its own decoder state, and a model switch releases the old weights.
struct LoadedModel {
    path: PathBuf,
    preference: DevicePreference,
    context: WhisperContext,
    // Only a fresh state is retained; no previous utterance or callback can leak into dictation.
    ready_state: Option<WhisperState>,
    device: Option<&'static acceleration::Device>,
    fallback: Option<String>,
    _residency: Residency,
}

#[path = "parakeet.rs"]
mod parakeet;

struct LoadedParakeet {
    path: PathBuf,
    preference: DevicePreference,
    backend: Backend,
    detail: String,
    worker: parakeet::Worker,
    _residency: Residency,
}

struct ModelCache {
    whisper: Option<LoadedModel>,
    parakeet: Option<LoadedParakeet>,
}

static CACHE: Mutex<ModelCache> = Mutex::new(ModelCache {
    whisper: None,
    parakeet: None,
});

// The session calls this only between recognition jobs or after joining the worker.
pub fn unload_models() -> bool {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let whisper = cache.whisper.take().is_some();
    let parakeet = cache.parakeet.take().is_some();
    clear_device_status();
    whisper || parakeet
}

pub fn expire_model(id: &str) {
    if unload_models()
        && let Ok(model) = model(id)
    {
        acceleration::report(
            model.id,
            None,
            "Модель выгружена после простоя. Следующее распознавание загрузит её снова.",
        );
    }
}

pub fn check_runtime(id: &str) -> Result<(), String> {
    if model(id)?.is_parakeet() {
        crate::dependencies::python_executable()?;
    }
    Ok(())
}

pub fn preload(
    dir: &Path,
    id: &str,
    preference: &DevicePreference,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let selected = model(id)?;
    if selected.is_parakeet() {
        return with_parakeet(dir, selected, Some(cancel), preference, |_| Ok(()))
            .inspect_err(|e| acceleration::report(selected.id, None, e.as_str()));
    }
    with_whisper(dir, selected, Some(cancel), preference, |loaded, state| {
        loaded.ready_state = Some(state);
        Ok(())
    })
}

#[path = "voice_commands.rs"]
mod voice_commands;

pub struct RecognitionOptions {
    pub voice_commands: bool,
    pub device: DevicePreference,
    pub vocabulary: Arc<[Entry]>,
}

#[derive(Clone, Debug)]
pub struct Segment {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

fn quiet(samples: &[f32]) -> bool {
    samples.iter().all(|s| s.abs() < 0.0001)
}

pub fn transcribe(
    dir: &Path,
    id: &str,
    samples: Vec<f32>,
    options: &RecognitionOptions,
    cancel: Arc<AtomicBool>,
) -> Result<String, String> {
    let selected = model(id)?;
    if quiet(&samples) {
        return Err("Голос не обнаружен. Проверьте микрофон и повторите запись.".into());
    }
    let segments = recognize(dir, selected, samples, false, Some(cancel), options)?;
    dictation_text(segments, selected.is_parakeet(), &options.vocabulary, options.voice_commands)
}

fn dictation_text(
    segments: Vec<Segment>,
    parakeet: bool,
    entries: &[Entry],
    commands: bool,
) -> Result<String, String> {
    let mut text = String::new();
    for segment in segments {
        if parakeet && !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&segment.text);
    }
    let text = text.trim();
    if text.is_empty() {
        return Err("Речь в записи не распознана".into());
    }
    let matcher = Matcher::new(entries);
    Ok(if commands { voice_commands::apply(text, &matcher) } else { matcher.replace(text) })
}

/// File transcription applies pronunciations after attributing these segments to
/// speakers, so phrases may span neighboring rows spoken by the same person.
pub fn segments(
    dir: &Path,
    id: &str,
    samples: Vec<f32>,
    short_segments: bool,
    cancel: Arc<AtomicBool>,
    options: &RecognitionOptions,
) -> Result<Vec<Segment>, String> {
    let selected = model(id)?;
    check_cancel(Some(&cancel))?;
    if quiet(&samples) {
        return Ok(Vec::new());
    }
    let mut result = recognize(
        dir,
        selected,
        samples,
        short_segments,
        Some(cancel),
        options,
    )?;
    for item in &mut result {
        item.text = item.text.trim().to_owned();
    }
    Ok(result)
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("Расшифровка отменена".into());
    }
    Ok(())
}

fn load_model(
    path: &Path,
    selected: &Model,
    cancel: Option<&AtomicBool>,
    preference: &DevicePreference,
    mut device: Option<&'static acceleration::Device>,
    mut fallback: Option<String>,
) -> Result<LoadedModel, String> {
    #[cfg(windows)]
    let file = {
        use std::os::windows::fs::OpenOptionsExt;

        // FILE_SHARE_READ | FILE_SHARE_DELETE permits atomic cache replacement
        // while excluding writers to the file object used by the mapping.
        File::options()
            .read(true)
            .share_mode(0x1 | 0x4)
            .open(path)
            .map_err(disk_error)?
    };
    #[cfg(windows)]
    // SAFETY: file stays open until after bytes is dropped. Windows denies
    // writes and truncation of this file object even if the path is replaced.
    let bytes = unsafe { memmap2::Mmap::map(&file) }.map_err(disk_error)?;
    #[cfg(not(windows))]
    let bytes = fs::read(path).map_err(disk_error)?;

    let mut digest = Sha256::new();
    for chunk in bytes.chunks(4 * 1024 * 1024) {
        check_cancel(cancel)?;
        digest.update(chunk);
    }
    let actual_hash = format!("{:x}", digest.finalize());
    if selected.whisper_sha256() != Some(actual_hash.as_str()) {
        return Err(format!(
            "Файл модели повреждён. Удалите {} и скачайте модель заново.",
            path.display()
        ));
    }
    check_cancel(cancel)?;
    let initialize = |device: Option<&acceleration::Device>| -> Result<_, String> {
        let mut params = WhisperContextParameters::default();
        params.use_gpu(device.is_some());
        if let Some(gpu) = device {
            params.gpu_device(gpu.whisper_index);
        }
        let context = WhisperContext::new_from_buffer_with_params(&bytes, params)
            .map_err(|e| format!("Ошибка загрузки весов Whisper: {e}"))?;
        check_cancel(cancel)?;
        let state = acceleration::create_state(&context, device)?;
        check_cancel(cancel)?;
        Ok((context, state))
    };
    let (context, state) = match initialize(device) {
        Ok(ready) => ready,
        Err(e) if device.is_some() && *preference == DevicePreference::Auto => {
            check_cancel(cancel)?;
            fallback = Some(format!("Vulkan не смог подготовить модель ({e})"));
            acceleration::report(selected.id, None, "Повторная загрузка модели на CPU");
            device = None;
            initialize(None).map_err(|cpu| {
                format!("Не удалось подготовить модель на Vulkan ({e}) и на CPU ({cpu})")
            })?
        }
        Err(e) => {
            check_cancel(cancel)?;
            return Err(format!(
                "Не удалось подготовить модель на {}: {e}",
                device.map_or("CPU", |gpu| &gpu.name)
            ));
        }
    };
    check_cancel(cancel)?;
    Ok(LoadedModel {
        path: path.to_owned(),
        preference: preference.clone(),
        context,
        ready_state: Some(state),
        device,
        fallback,
        _residency: Residency::new(
            selected,
            Some(device.map_or_else(|| "CPU".to_owned(), |gpu| format!("Vulkan · {}", gpu.name))),
        ),
    })
}

unsafe extern "C" fn abort_if_cancelled(user_data: *mut std::ffi::c_void) -> bool {
    // SAFETY: recognize owns the Arc until the synchronous decoder and its
    // state are dropped. Whisper workers only read the atomic through this pointer.
    unsafe { &*user_data.cast::<AtomicBool>() }.load(Ordering::Relaxed)
}

fn with_parakeet<T>(
    dir: &Path,
    model: &Model,
    cancel: Option<&AtomicBool>,
    preference: &DevicePreference,
    mut use_worker: impl FnMut(&mut parakeet::Worker) -> Result<T, String>,
) -> Result<T, String> {
    let id = model.id;
    let path = dir.join(id);
    check_cancel(cancel)?;
    if !is_ready(dir, id) {
        return Err("Сначала скачайте выбранную модель".into());
    }
    let mut models = CACHE.lock().map_err(|_| "Ошибка состояния Parakeet")?;
    check_cancel(cancel)?;
    models.whisper = None;
    let cache = &mut models.parakeet;
    if cache
        .as_mut()
        .is_some_and(|m| m.path != path || m.preference != *preference || !m.worker.is_alive())
    {
        *cache = None;
    }
    let mut gpu_failure = None;
    loop {
        check_cancel(cancel)?;
        if cache.is_none() {
            let gpu = if gpu_failure.is_some() {
                None
            } else {
                match preference.resolve_parakeet() {
                    Ok(adapter) => adapter,
                    Err(e) if *preference == DevicePreference::Auto => {
                        gpu_failure = Some(e);
                        None
                    }
                    Err(e) => return Err(e),
                }
            };
            let (backend, detail) = match &gpu {
                Some((_, name)) => (Backend::DirectMl, format!("DirectML · {name}")),
                None => (
                    Backend::Cpu,
                    gpu_failure
                        .as_ref()
                        .map_or_else(|| "CPU".to_owned(), |error| format!("CPU · {error}")),
                ),
            };
            acceleration::report(id, None, format!("Загрузка Parakeet · {detail}"));
            match parakeet::Worker::start(&path, gpu.as_ref().map(|(index, _)| *index), cancel) {
                Ok(worker) => {
                    check_cancel(cancel)?;
                    let device = gpu.map_or_else(
                        || "CPU".to_owned(),
                        |(_, name)| format!("DirectML · {name}"),
                    );
                    *cache = Some(LoadedParakeet {
                        path: path.clone(),
                        preference: preference.clone(),
                        backend,
                        detail,
                        worker,
                        _residency: Residency::new(model, Some(device)),
                    });
                }
                Err(e) if backend == Backend::DirectMl && *preference == DevicePreference::Auto => {
                    gpu_failure = Some(format!("Ошибка загрузки на {detail}: {e}"));
                    continue;
                }
                Err(e) => return Err(format!("Parakeet · {detail}. {e}")),
            }
        }
        let loaded = cache.as_mut().ok_or("Модель Parakeet не загружена")?;
        acceleration::report(id, Some(loaded.backend), loaded.detail.as_str());
        match use_worker(&mut loaded.worker) {
            Ok(value) => return Ok(value),
            Err(e) => {
                let retry_cpu =
                    *preference == DevicePreference::Auto && loaded.backend == Backend::DirectMl;
                let message = format!("Ошибка распознавания на {}: {e}", loaded.detail);
                *cache = None;
                check_cancel(cancel)?;
                if !retry_cpu {
                    return Err(message);
                }
                gpu_failure = Some(message);
            }
        }
    }
}

fn recognize(
    dir: &Path,
    selected: &Model,
    mut samples: Vec<f32>,
    short_segments: bool,
    cancel: Option<Arc<AtomicBool>>,
    options: &RecognitionOptions,
) -> Result<Vec<Segment>, String> {
    if selected.is_parakeet() {
        return with_parakeet(
            dir,
            selected,
            cancel.as_deref(),
            &options.device,
            |worker| worker.recognize(&samples, short_segments, cancel.as_deref()),
        )
        .inspect_err(|e| acceleration::report(selected.id, None, e.as_str()));
    }
    let duration_ms = samples.len() as u64 / 16;
    // Leave room for the decoder's analysis window on very short utterances.
    if samples.len() < 16_000 {
        samples.resize(16_000, 0.0);
    }
    let utterance = Utterance {
        samples: &samples,
        duration_ms,
        short_segments,
        cancel: cancel.as_deref(),
        terms: &options.vocabulary,
    };
    with_whisper(
        dir,
        selected,
        utterance.cancel,
        &options.device,
        |loaded, state| decode(loaded, selected.id, state, &utterance),
    )
}

fn with_whisper<T>(
    dir: &Path,
    selected: &Model,
    cancel: Option<&AtomicBool>,
    preference: &DevicePreference,
    mut use_state: impl FnMut(&mut LoadedModel, WhisperState) -> Result<T, String>,
) -> Result<T, String> {
    let path = dir.join(selected.filename());
    let mut models = CACHE.lock().map_err(|_| "Ошибка состояния распознавателя")?;
    check_cancel(cancel)?;
    let needs_load = models.whisper
        .as_ref()
        .is_none_or(|current| current.path != path || current.preference != *preference);
    if needs_load {
        acceleration::report(selected.id, None, "Подготовка модели");
        if !is_ready(dir, selected.id) {
            acceleration::report(selected.id, None, "Модель ещё не скачана");
            return Err("Сначала скачайте выбранную модель".into());
        }
        models.parakeet = None;
        models.whisper = None;
        let device = preference
            .resolve()
            .inspect_err(|e| acceleration::report(selected.id, None, e.as_str()))?;
        let context = load_model(
            &path,
            selected,
            cancel,
            preference,
            device,
            None,
        )
        .inspect_err(|e| acceleration::report(selected.id, None, e.as_str()))?;
        models.whisper = Some(context);
    }
    let loaded = &mut models.whisper;
    loop {
        check_cancel(cancel)?;
        let current = loaded.as_mut().ok_or("Модель не загружена")?;
        let prepared = match current.ready_state.take() {
            Some(state) => Ok(state),
            None => acceleration::create_state(&current.context, current.device),
        };
        let result = prepared.and_then(|state| {
            check_cancel(cancel)?;
            report_whisper_device(current, selected.id);
            use_state(current, state)
        });
        let failure = match result {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        // Do not retry a cancelled job on a different processor.
        check_cancel(cancel)?;
        if current.device.is_none() || *preference != DevicePreference::Auto {
            let error = match &current.fallback {
                Some(gpu) => format!("{gpu}. Повтор на CPU: {failure}"),
                None => match current.device {
                    Some(gpu) => format!(
                        "Ошибка распознавания на {}: {failure}. Проверьте выбор устройства в настройках.",
                        gpu.name
                    ),
                    None => failure,
                },
            };
            acceleration::report(selected.id, None, &*error);
            *loaded = None;
            return Err(error);
        }
        *loaded = None; // release GPU weights before loading the CPU copy
        acceleration::report(
            selected.id,
            None,
            "Повтор распознавания на CPU после ошибки Vulkan",
        );
        let cpu = load_model(
            &path,
            selected,
            cancel,
            preference,
            None,
            Some(failure.clone()),
        )
        .map_err(|e| format!("{failure}. Повтор на CPU: {e}"))
        .inspect_err(|e| acceleration::report(selected.id, None, e.as_str()))?;
        *loaded = Some(cpu);
    }
}

struct Utterance<'a> {
    samples: &'a [f32],
    duration_ms: u64,
    short_segments: bool,
    cancel: Option<&'a AtomicBool>,
    terms: &'a [Entry],
}

fn glossary_tokens(context: &WhisperContext, terms: &[Entry]) -> Vec<i32> {
    let budget = (context.n_text_ctx() / 2 - 1).clamp(0, 200) as usize;
    let mut tokens = Vec::new();
    for term in terms.iter().map(|t| t.written.trim()).filter(|t| !t.is_empty()) {
        if term.contains('\0') {
            continue;
        }
        if term.len() > 4096 || tokens.len() == budget {
            break;
        }
        let separator = if tokens.is_empty() { " " } else { ", " };
        let word = format!("{separator}{term}");
        // Each token consumes at least one input byte. This capacity covers the
        // whole term even when the remaining glossary budget is much smaller.
        let Ok(part) = context.tokenize(&word, word.len()) else {
            continue;
        };
        if tokens.len() + part.len() > budget {
            break;
        }
        tokens.extend(part);
    }
    tokens
}

fn report_whisper_device(loaded: &LoadedModel, model_id: &'static str) {
    match loaded.device {
        Some(gpu) => {
            let label = format!("Vulkan · {}", gpu.name);
            acceleration::report(model_id, Some(Backend::Vulkan), label);
        }
        None => {
            let detail = loaded
                .fallback
                .as_ref()
                .map_or_else(|| "CPU".to_owned(), |reason| format!("CPU · {reason}"));
            acceleration::report(model_id, Some(Backend::Cpu), detail);
        }
    }
}

fn decode(
    loaded: &LoadedModel,
    model_id: &'static str,
    mut state: WhisperState,
    utterance: &Utterance<'_>,
) -> Result<Vec<Segment>, String> {
    let tokens = glossary_tokens(&loaded.context, utterance.terms);
    let mut params = FullParams::new(SamplingStrategy::Greedy { best_of: 1 });
    if !tokens.is_empty() {
        params.set_tokens(&tokens);
    }
    params.set_language(model_id.ends_with(".en").then_some("en"));
    params.set_translate(false);
    params.set_no_context(true);
    params.set_print_progress(false);
    params.set_print_realtime(false);
    params.set_print_special(false);
    params.set_print_timestamps(false);
    params.set_suppress_nst(true);
    if utterance.short_segments {
        params.set_token_timestamps(true);
        params.set_split_on_word(true);
        params.set_max_len(32);
    }
    if let Some(flag) = utterance.cancel {
        // SAFETY: the Arc passed into recognize is kept alive through full()
        // and state destruction. No ownership is transferred to the callback.
        unsafe {
            params.set_abort_callback_user_data(std::ptr::from_ref(flag).cast_mut().cast());
            params.set_abort_callback(Some(abort_if_cancelled));
        }
    }
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    params.set_n_threads(threads as i32);
    let decoded = state.full(params, utterance.samples);
    check_cancel(utterance.cancel)?;
    decoded.map_err(|e| format!("Не удалось распознать речь: {e}"))?;
    // Whisper timestamps are in centiseconds, relative to the input buffer.
    let millis = |t: i64| {
        (t.max(0) as u64)
            .saturating_mul(10)
            .min(utterance.duration_ms)
    };
    let mut result = Vec::new();
    for segment in state.as_iter() {
        let text = segment
            .to_str_lossy()
            .map_err(|e| format!("Не удалось получить текст сегмента: {e}"))?
            .into_owned();
        if !text.trim().is_empty() {
            let start_ms = millis(segment.start_timestamp());
            let end_ms = millis(segment.end_timestamp()).max(start_ms);
            result.push(Segment {
                start_ms,
                end_ms,
                text,
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod vocabulary_tests {
    use super::*;

    #[test]
    fn dictation_canonicalizes_whisper_and_parakeet_across_segment_boundaries() {
        let entries = [Entry {
            written: "OpenAI".into(),
            pronunciations: vec!["опен эй ай".into()],
        }];
        for parakeet in [true, false] {
            let second = if parakeet { "эй ай!" } else { " эй ай!" };
            let segments = ["Открой опен", second]
                .into_iter()
                .map(|text| Segment {
                    start_ms: 0,
                    end_ms: 0,
                    text: text.into(),
                })
                .collect();
            assert_eq!(
                dictation_text(segments, parakeet, &entries, false).unwrap(),
                "Открой OpenAI!"
            );
        }
    }

    #[test]
    fn voice_commands_in_both_engines_are_optional_and_keep_command_only_newlines() {
        for parakeet in [true, false] {
            let segment = || vec![Segment { start_ms:0, end_ms:1000, text:"Новая строка.".into() }];
            assert_eq!(dictation_text(segment(), parakeet, &[], false).unwrap(), "Новая строка.");
            assert_eq!(dictation_text(segment(), parakeet, &[], true).unwrap(), "\n");
        }
    }
}
