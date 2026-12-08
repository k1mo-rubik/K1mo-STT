use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::audio::{Microphone, Recorder};
use crate::desktop::{CancelBinding, Desktop, GlobalShortcut, Hotkey, Indicator, PendingInsertion, ShortcutEvent, Target};
use crate::media::{self, Transcript};
use crate::history::{Filter as HistoryFilter, History, Page};
use crate::profiles::{Configuration, Profile};
use crate::speech;

pub const DEFAULT_HOTKEY: &str = "Ctrl+Alt+Space";

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DictationMode {
    #[default]
    Toggle,
    Hold,
}

fn default_cancel_hotkey() -> String {
    "Esc".into()
}

fn default_repeat_hotkey() -> String {
    "Ctrl+Alt+V".into()
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Retention {
    Immediate,
    OneMinute,
    #[default]
    FiveMinutes,
    FifteenMinutes,
    ThirtyMinutes,
    UntilExit,
}

impl Retention {
    pub const OPTIONS: [Self; 6] = [
        Self::Immediate,
        Self::OneMinute,
        Self::FiveMinutes,
        Self::FifteenMinutes,
        Self::ThirtyMinutes,
        Self::UntilExit,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Immediate => "Сразу после распознавания",
            Self::OneMinute => "Через 1 минуту",
            Self::FiveMinutes => "Через 5 минут",
            Self::FifteenMinutes => "Через 15 минут",
            Self::ThirtyMinutes => "Через 30 минут",
            Self::UntilExit => "Держать до закрытия",
        }
    }

    fn timeout(self) -> Option<Duration> {
        let minutes = match self {
            Self::Immediate => 0,
            Self::OneMinute => 1,
            Self::FiveMinutes => 5,
            Self::FifteenMinutes => 15,
            Self::ThirtyMinutes => 30,
            Self::UntilExit => return None,
        };
        Some(Duration::from_secs(minutes * 60))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Settings {
    model: String,
    hotkey: String,
    #[serde(default)]
    dictation_mode: DictationMode,
    #[serde(default = "default_cancel_hotkey")]
    cancel_hotkey: String,
    #[serde(default = "default_repeat_hotkey")]
    repeat_hotkey: String,
    #[serde(default)]
    vocabulary: Vec<crate::vocabulary::Entry>,
    #[serde(default)]
    profiles: Vec<Profile>,
    #[serde(default)]
    voice_commands: bool,
    #[serde(default)]
    device: speech::DevicePreference,
    #[serde(default)]
    parakeet_device: Option<speech::DevicePreference>,
    #[serde(default)]
    retention: Retention,
    #[serde(default)]
    microphone: Option<Microphone>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: "base".into(),
            hotkey: DEFAULT_HOTKEY.into(),
            dictation_mode: DictationMode::default(),
            cancel_hotkey: default_cancel_hotkey(),
            repeat_hotkey: default_repeat_hotkey(),
            vocabulary: Vec::new(),
            profiles: Vec::new(),
            voice_commands: false,
            device: speech::DevicePreference::Auto,
            parakeet_device: None,
            retention: Retention::default(),
            microphone: None,
        }
    }
}

impl Settings {
    fn profile_config(&self) -> Configuration {
        Configuration { applications: self.profiles.clone(), global_vocabulary: self.vocabulary.clone(), global_commands: self.voice_commands }
    }

    fn repeat_binding(&self) -> Result<Hotkey, String> {
        let repeat = Hotkey::parse(&self.repeat_hotkey)?;
        if repeat.conflicts(Hotkey::parse(&self.hotkey)?)
            || repeat.conflicts(Hotkey::parse(&self.cancel_hotkey)?)
            || repeat.conflicts(self.cancel_binding()?)
        {
            return Err("Для повторной вставки выберите сочетание, отличное от диктовки и отмены.".into());
        }
        Ok(repeat)
    }

    fn cancel_binding(&self) -> Result<Hotkey, String> {
        Hotkey::cancellation(&self.hotkey, &self.cancel_hotkey, self.dictation_mode == DictationMode::Hold)
    }

    fn is_parakeet(&self) -> bool {
        speech::MODELS
            .iter()
            .any(|m| m.id == self.model && m.is_parakeet())
    }

    fn active_device(&self) -> &speech::DevicePreference {
        if self.is_parakeet() {
            self.parakeet_device.as_ref().unwrap_or(&self.device)
        } else {
            &self.device
        }
    }

    fn save(&self, dir: &Path) -> Result<(), String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        serde_json::to_writer_pretty(&mut file, self).map_err(|e| e.to_string())?;
        file.persist(dir.join("settings.json"))
            .map_err(|e| e.to_string())?;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction { Dictation, Cancel, Repeat }

impl ShortcutAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Dictation => "Диктовка",
            Self::Cancel => "Отмена записи",
            Self::Repeat => "Повторная вставка",
        }
    }
}

pub enum Command {
    HistoryPage(u64, HistoryFilter),
    FavoriteEntry(i64, bool),
    HistoryInsertion(Option<i64>),
    RemoveEntry(i64),
    PreloadModel,
    UnloadModel,
    Retention(Retention),
    Microphone(Option<Microphone>),
    Device(speech::DevicePreference),
    Profiles(Configuration),
    Model(String),
    AssignShortcut(ShortcutAction, String, Sender<Result<(), String>>),
    DictationMode(DictationMode),
    File(PathBuf, bool),
    CancelFile,
    Quit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Idle,
    Preloading,
    Downloading(u8),
    Recording { started: Instant, loading_model: bool },
    WaitingForModel,
    Processing,
    File(&'static str, u8),
}

impl Phase {
    pub fn can_assign_shortcuts(self) -> bool {
        !matches!(self, Self::Recording { .. } | Self::WaitingForModel | Self::Processing)
    }

    pub fn can_unload_model(self) -> bool {
        matches!(self, Self::Idle | Self::Downloading(_))
    }
}

#[derive(Clone)]
pub struct Status {
    pub history: Arc<Page>,
    pub history_error: Option<String>,
    pub history_insert: HistoryInsert,
    idle_since: Option<IdleSince>,
    pub retention: Retention,
    pub microphone: Option<Microphone>,
    pub device: speech::DevicePreference,
    pub profiles: Arc<Configuration>,
    pub last_executable: Option<String>,
    pub last_profile: Option<String>,
    pub dictation_cleared: bool,
    pub phase: Phase,
    pub model: String,
    pub installed: Vec<&'static str>,
    pub hotkey: String,
    pub dictation_mode: DictationMode,
    pub cancel_hotkey: String,
    pub repeat_hotkey: String,
    pub repeat_registered: bool,
    pub registered: bool,
    pub error: Option<String>,
    pub transcript: String,
    pub inserted: bool,
    pub file_result: Option<Arc<Transcript>>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub enum HistoryInsert {
    #[default]
    Idle,
    Armed(i64),
    Inserting(i64),
    Done,
    Failed(String),
}

enum RepeatSource {
    LastDictation,
    History(i64),
    Wait,
}

impl HistoryInsert {
    fn repeat(&mut self, external: bool) -> RepeatSource {
        match *self {
            Self::Armed(id) if external => {
                *self = Self::Inserting(id);
                RepeatSource::History(id)
            }
            Self::Armed(_) | Self::Inserting(_) => RepeatSource::Wait,
            _ => RepeatSource::LastDictation,
        }
    }

    fn finish(&mut self, id: i64, result: Result<(), String>) {
        if *self == Self::Inserting(id) {
            *self = result.map_or_else(Self::Failed, |()| Self::Done);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InsertionSource {
    Dictation(Option<i64>),
    History(i64),
}

#[derive(Clone, Copy)]
enum IdleSince {
    Preload(Instant),
    Recognition(Instant),
}

impl Status {
    pub fn holds_until_first_use(&self) -> bool {
        self.phase.can_unload_model()
            && self.retention == Retention::Immediate
            && matches!(self.idle_since, Some(IdleSince::Preload(_)))
    }

    pub fn unload_at(&self) -> Option<Instant> {
        if !self.phase.can_unload_model() || self.holds_until_first_use() {
            return None;
        }
        let (IdleSince::Preload(since) | IdleSince::Recognition(since)) = self.idle_since?;
        since.checked_add(self.retention.timeout()?)
    }
}

impl Default for Status {
    fn default() -> Self {
        let settings = Settings::default();
        Self {
            idle_since: None,
            history: Arc::default(),
            history_error: None,
            history_insert: HistoryInsert::Idle,
            phase: Phase::Idle,
            retention: settings.retention,
            device: settings.device,
            microphone: settings.microphone,
            profiles: Arc::default(),
            last_executable: None,
            last_profile: None,
            dictation_cleared: false,
            model: settings.model,
            hotkey: settings.hotkey,
            dictation_mode: settings.dictation_mode,
            cancel_hotkey: settings.cancel_hotkey,
            repeat_hotkey: settings.repeat_hotkey,
            repeat_registered: false,
            installed: vec![],
            registered: false,
            error: None,
            transcript: String::new(),
            inserted: false,
            file_result: None,
        }
    }
}

enum Job {
    Progress(u8),
    Downloaded(String, Result<(), String>),
    RecognitionStarted,
    Recognized(Target, u64, Result<String, String>),
    FileProgress(&'static str, u8),
    FileFinished(Result<Transcript, String>),
}

struct Preparation {
    cancel: Arc<AtomicBool>,
    worker: JoinHandle<Result<(), String>>,
}

impl Preparation {
    fn finish(self) -> Result<(), String> {
        self.worker
            .join()
            .map_err(|_| "Загрузка модели в память прервалась.".to_owned())?
    }
}

struct Recording {
    recorder: Recorder,
    options: speech::RecognitionOptions,
    target: Target,
    shortcut_id: Instant,
}

struct Session {
    history: Option<History>,
    latest_dictation_id: Option<i64>,
    latest_file_id: Option<i64>,
    dir: PathBuf,
    models: PathBuf,
    settings: Settings,
    desktop: Desktop,
    recording: Option<Recording>,
    insertions: VecDeque<(InsertionSource, PendingInsertion)>,
    status: Status,
    jobs: Sender<Job>,
    recognition_worker: Option<(Arc<AtomicBool>, JoinHandle<()>)>,
    preparation: Option<Preparation>,
}

impl Session {
    fn new(dir: PathBuf, jobs: Sender<Job>) -> Result<Self, String> {
        let mut warning = None;
        let mut settings: Settings = match fs::read(dir.join("settings.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                warning = Some("Настройки повреждены. Восстановлены значения по умолчанию.".into());
                Settings::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Settings::default(),
            Err(e) => {
                warning = Some(format!("Не удалось прочитать настройки: {e}"));
                Settings::default()
            }
        };
        if !speech::MODELS.iter().any(|m| m.id == settings.model) {
            settings.model = Settings::default().model;
        }
        let models = dir.join("models");
        let installed = speech::MODELS
            .iter()
            .filter(|m| speech::is_ready(&models, m.id))
            .map(|m| m.id)
            .collect();
        let desktop = Desktop::new()?;
        // Older settings could already use Esc as the dictation key.
        if settings.cancel_hotkey == "Esc"
            && ["Esc", "Escape"].iter().any(|s| settings.hotkey.eq_ignore_ascii_case(s))
        {
            settings.cancel_hotkey = "F9".into();
        }
        let registration = Hotkey::parse(&settings.hotkey)
            .and_then(|key| desktop.set_hotkey(GlobalShortcut::Dictation, key));
        let repeat_registration = settings.repeat_binding()
            .and_then(|key| desktop.set_hotkey(GlobalShortcut::Repeat, key));
        let history = fs::create_dir_all(&dir).map_err(|e| e.to_string())
            .and_then(|()| History::open(&dir.join("history.sqlite")).map_err(|e| e.to_string()));
        let mut status = Status {
            microphone: settings.microphone.clone(),
            device: settings.active_device().clone(),
            retention: settings.retention,
            profiles: Arc::new(settings.profile_config()),
            registered: registration.is_ok(),
            repeat_registered: repeat_registration.is_ok(),
            error: registration.err().or_else(|| repeat_registration.err()
                .map(|e| format!("Повторная вставка недоступна. {e}"))).or(warning),
            installed,
            model: settings.model.clone(),
            hotkey: settings.hotkey.clone(),
            dictation_mode: settings.dictation_mode,
            cancel_hotkey: settings.cancel_hotkey.clone(),
            repeat_hotkey: settings.repeat_hotkey.clone(),
            ..Status::default()
        };
        let history = match history {
            Ok(mut db) => {
                match db.page(0, &HistoryFilter::default()) {
                    Ok(page) => status.history = Arc::new(page),
                    Err(e) => status.history_error = Some(e.to_string()),
                }
                Some(db)
            }
            Err(e) => { status.history_error = Some(e); None }
        };
        Ok(Self {
            history,
            latest_dictation_id: None,
            latest_file_id: None,
            dir,
            models,
            settings,
            desktop,
            status,
            jobs,
            recording: None,
            insertions: VecDeque::new(),
            recognition_worker: None,
            preparation: None,
        })
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save(&self.dir) {
            self.status.error = Some(format!("Не удалось сохранить настройки: {e}"));
        }
    }

    fn command(&mut self, command: Command) {
        if let Command::HistoryPage(page, filter) = command {
            self.load_history(page, &filter);
            return;
        }
        if let Command::FavoriteEntry(id, favorite) = command {
            if let Some(db) = &self.history {
                match db.set_favorite(id, favorite) {
                    Ok(()) => self.refresh_history(self.status.history.number),
                    Err(e) => self.status.history_error = Some(e.to_string()),
                }
            }
            return;
        }
        if let Command::HistoryInsertion(selection) = command {
            if !matches!(self.status.history_insert, HistoryInsert::Inserting(_)) {
                self.status.history_insert = match selection {
                    Some(_) if !self.status.repeat_registered => HistoryInsert::Failed(
                        "Назначьте сочетание повторной вставки в настройках.".into()
                    ),
                    Some(id) => HistoryInsert::Armed(id),
                    None => HistoryInsert::Idle,
                };
            }
            return;
        }
        if let Command::RemoveEntry(id) = command {
            if let Some(db) = &self.history {
                if let Err(e) = db.remove(id) {
                    self.status.history_error = Some(e.to_string());
                    return;
                }
                self.insertions.retain(|(source, _)| *source != InsertionSource::Dictation(Some(id)) && *source != InsertionSource::History(id));
                if matches!(self.status.history_insert, HistoryInsert::Armed(current) | HistoryInsert::Inserting(current) if current == id) {
                    self.status.history_insert = HistoryInsert::Idle;
                }
                if self.latest_dictation_id == Some(id) {
                    self.status.transcript.clear();
                    self.status.inserted = false;
                    self.latest_dictation_id = None;
                }
                if self.latest_file_id == Some(id) {
                    self.status.file_result = None;
                    self.latest_file_id = None;
                }
                self.refresh_history(self.status.history.number);
            }
            return;
        }
        if let Command::AssignShortcut(action, key, reply) = command {
            let result = if self.status.phase.can_assign_shortcuts() {
                self.assign_shortcut(action, &key)
            } else {
                Err("Завершите диктовку перед назначением клавиш.".into())
            };
            self.status.error = result.as_ref().err().cloned();
            let _ = reply.send(result);
            return;
        }
        if let Command::DictationMode(mode) = command {
            if self.status.phase.can_assign_shortcuts() {
                let mut next = self.settings.clone();
                next.dictation_mode = mode;
                self.save_dictation_controls(next);
            }
            return;
        }
        if let Command::Profiles(config) = command {
            let config = match config.validated() {
                Ok(config) => config,
                Err(error) => { self.status.error = Some(error); return; }
            };
            let mut next = self.settings.clone();
            next.vocabulary = config.global_vocabulary.clone();
            next.voice_commands = config.global_commands;
            next.profiles = config.applications.clone();
            match next.save(&self.dir) {
                Ok(()) => {
                    self.status.profiles = Arc::new(config);
                    self.settings = next;
                    self.status.error = None;
                }
                Err(e) => self.status.error = Some(format!("Не удалось сохранить профили: {e}")),
            }
            return;
        }
        if matches!(command, Command::CancelFile) {
            if matches!(self.status.phase, Phase::File(_, _))
                && let Some((flag, _)) = &self.recognition_worker
            {
                flag.store(true, Ordering::Relaxed);
                self.status.phase = Phase::File("Отмена", u8::MAX);
            }
            return;
        }
        if matches!(command, Command::UnloadModel) {
            if self.status.phase.can_unload_model() {
                self.release_model();
            }
            return;
        }
        if self.status.phase != Phase::Idle {
            return;
        }
        self.status.error = None;
        match command {
            Command::PreloadModel => {
                if !self
                    .status
                    .installed
                    .contains(&self.settings.model.as_str())
                {
                    self.status.error =
                        Some("Сначала скачайте и выберите модель распознавания.".into());
                } else if let Err(e) = self.start_preload() {
                    self.status.error = Some(e);
                } else if self.preparation.is_some() {
                    self.status.phase = Phase::Preloading;
                }
            }
            Command::Retention(retention) => {
                let mut next = self.settings.clone();
                next.retention = retention;
                match next.save(&self.dir) {
                    Ok(()) => {
                        self.status.retention = retention;
                        self.settings = next;
                        self.expire_idle_model();
                    }
                    Err(e) => {
                        self.status.error =
                            Some(format!("Не удалось сохранить время выгрузки: {e}"))
                    }
                }
            }
            Command::Microphone(microphone) => {
                let mut next = self.settings.clone();
                next.microphone = microphone;
                match next.save(&self.dir) {
                    Ok(()) => {
                        self.status.microphone = next.microphone.clone();
                        self.settings = next;
                    }
                    Err(e) => {
                        self.status.error = Some(format!("Не удалось сохранить микрофон: {e}"))
                    }
                }
            }
            Command::Device(device) => {
                let mut next = self.settings.clone();
                if next.is_parakeet() {
                    next.parakeet_device = Some(device);
                } else {
                    next.device = device;
                }
                match next.save(&self.dir) {
                    Ok(()) => {
                        self.release_model();
                        self.status.device = next.active_device().clone();
                        self.settings = next;
                    }
                    Err(e) => {
                        self.status.error = Some(format!("Не удалось сохранить устройство: {e}"))
                    }
                }
            }
            Command::Model(id) => {
                if !speech::MODELS.iter().any(|m| m.id == id) {
                    return;
                }
                let jobs = self.jobs.clone();
                let models = self.models.clone();
                self.status.phase = Phase::Downloading(0);
                self.status.model = id.clone();
                std::thread::spawn(move || {
                    let result = speech::download(&models, &id, |p| {
                        let _ = jobs.send(Job::Progress(p));
                    });
                    let _ = jobs.send(Job::Downloaded(id, result));
                });
            }
            Command::File(path, speakers) => {
                if !speech::is_ready(&self.models, &self.settings.model) {
                    self.status.error =
                        Some("Сначала скачайте и выберите модель распознавания.".into());
                    return;
                }
                if let Err(error) = speech::check_runtime(&self.settings.model) {
                    self.status.error = Some(error);
                    return;
                }
                let jobs = self.jobs.clone();
                let models = self.models.clone();
                let model = self.settings.model.clone();
                let options = self.recognition_options();
                let cancel = Arc::new(AtomicBool::new(false));
                let flag = Arc::clone(&cancel);
                self.status.phase = Phase::File("Подготовка файла", u8::MAX);
                let worker = std::thread::spawn(move || {
                    let result = media::transcribe(
                        &path,
                        &models,
                        &model,
                        speakers,
                        &options,
                        flag,
                        |stage, percent| {
                            let _ = jobs.send(Job::FileProgress(stage, percent));
                        },
                    );
                    let _ = jobs.send(Job::FileFinished(result));
                });
                self.recognition_worker = Some((cancel, worker));
            }
            Command::HistoryPage(..) | Command::FavoriteEntry(..) | Command::HistoryInsertion(_) | Command::RemoveEntry(_) | Command::DictationMode(_) | Command::AssignShortcut(..) | Command::Profiles(_) | Command::UnloadModel | Command::CancelFile | Command::Quit => {
            }
        }
    }

    fn assign_shortcut(&mut self, action: ShortcutAction, text: &str) -> Result<(), String> {
        let key = Hotkey::parse(text)?;
        let mut next = self.settings.clone();
        let new_text = key.to_string();
        let global = match action {
            ShortcutAction::Dictation => {
                next.hotkey = new_text;
                Some((GlobalShortcut::Dictation, self.status.registered, self.settings.hotkey.as_str()))
            }
            ShortcutAction::Repeat => {
                next.repeat_hotkey = new_text;
                Some((GlobalShortcut::Repeat, self.status.repeat_registered, self.settings.repeat_hotkey.as_str()))
            }
            ShortcutAction::Cancel => { next.cancel_hotkey = new_text; None }
        };
        // Verify even temporarily unavailable bindings so a saved collision cannot
        // reappear on restart. Validate the effective hold-mode cancel chord too.
        next.repeat_binding()?;
        let cancel = next.cancel_binding()?;
        if let Some((global, _, _)) = global { self.desktop.set_hotkey(global, key)?; }
        let saved = (|| {
            if action != ShortcutAction::Repeat { self.desktop.bind_cancel(cancel, CancelBinding::Check)?; }
            next.save(&self.dir).map_err(|e| format!("Не удалось сохранить сочетание. {e}"))
        })();
        if let Err(error) = saved {
            if let Some((global, was_active, old_text)) = global {
                let old_key = if was_active { Hotkey::parse(old_text).ok() } else { None };
                if let Err(restore) = self.desktop.bind_hotkey(global, old_key) {
                    let _ = self.desktop.bind_hotkey(global, None);
                    match global {
                        GlobalShortcut::Dictation => self.status.registered = false,
                        GlobalShortcut::Repeat => self.status.repeat_registered = false,
                    }
                    return Err(format!("{error} Не удалось восстановить прежнее сочетание. {restore}"));
                }
            }
            return Err(error);
        }
        self.status.hotkey = next.hotkey.clone();
        self.status.repeat_hotkey = next.repeat_hotkey.clone();
        self.status.cancel_hotkey = next.cancel_hotkey.clone();
        if action == ShortcutAction::Dictation { self.status.registered = true; }
        if action == ShortcutAction::Repeat { self.status.repeat_registered = true; }
        self.settings = next;
        Ok(())
    }

    fn save_dictation_controls(&mut self, next: Settings) {
        let result = next.repeat_binding().and_then(|_| next.cancel_binding())
            .and_then(|key| self.desktop.bind_cancel(key, CancelBinding::Check))
            .and_then(|()| next.save(&self.dir));
        match result {
            Ok(()) => {
                self.status.error = None;
                self.status.dictation_mode = next.dictation_mode;
                self.status.cancel_hotkey = next.cancel_hotkey.clone();
                self.settings = next;
            }
            Err(error) => self.status.error = Some(error),
        }
    }

    fn shortcut(&mut self, event: ShortcutEvent) {
        let current_id = self.recording.as_ref().map(|r| r.shortcut_id);
        match event {
            ShortcutEvent::Repeat(target) => {
                match self.status.history_insert.repeat(target.is_external_field()) {
                    RepeatSource::History(id) => {
                        let text = self.history.as_ref().ok_or_else(|| "Локальная история недоступна.".to_owned())
                            .and_then(|db| db.text(id).map_err(|e| format!("Не удалось прочитать выбранную запись. {e}")));
                        match text {
                            Ok(text) => self.insertions.push_back((InsertionSource::History(id), PendingInsertion::new(target, &text))),
                            Err(e) => self.status.history_insert = HistoryInsert::Failed(e),
                        }
                    }
                    RepeatSource::LastDictation if self.status.transcript.is_empty() => {
                        self.status.error = Some("Для повторной вставки сначала продиктуйте фразу или выберите запись в истории.".into());
                    }
                    RepeatSource::LastDictation => self.queue_insertion(target),
                    RepeatSource::Wait => {}
                }
            }
            ShortcutEvent::Dictate(target) => match self.status.phase {
                Phase::Idle | Phase::Preloading => self.start_recording(target),
                // Windows suppresses repeats. A second press in hold mode means
                // the user released and re-pressed between release timer ticks.
                Phase::Recording { .. } => self.finish_recording(),
                _ => {}
            },
            ShortcutEvent::Released(id) if current_id == Some(id) => {
                self.finish_recording();
            }
            ShortcutEvent::Cancel(id) if current_id == Some(id) => {
                self.discard_recording();
                self.status.error = None;
            }
            _ => {}
        }
    }

    fn start_recording(&mut self, target: Target) {
        if !self
            .status
            .installed
            .contains(&self.settings.model.as_str())
        {
            self.status.error = Some("Сначала скачайте модель в окне диктовки.".into());
            return;
        }
        let shortcut_id = Instant::now();
        let binding = CancelBinding::Record {
            id: shortcut_id,
            hold: self.settings.dictation_mode == DictationMode::Hold,
        };
        if let Err(error) = self.settings.cancel_binding()
            .and_then(|key| self.desktop.bind_cancel(key, binding))
        {
            self.status.error = Some(format!("Не удалось включить отмену записи. Проверьте сочетание в настройках. {error}"));
            return;
        }
        match Recorder::start(self.settings.microphone.as_ref()) {
            Ok(recorder) => {
                let executable = target.executable();
                let profile = self.status.profiles.for_window(executable.as_deref());
                let options = speech::RecognitionOptions {
                    device: self.settings.active_device().clone(),
                    vocabulary: profile.vocabulary,
                    voice_commands: profile.voice_commands,
                };
                self.status.last_profile = Some(profile.label);
                self.status.last_executable = executable;
                self.recording = Some(Recording { recorder, options, target, shortcut_id });
                let started = Instant::now();
                // The microphone is live before we schedule background preparation.
                self.status.error = self.start_preload().err();
                self.show_recording(started, self.preparation_pending());
            }
            Err(e) => {
                self.desktop.release_cancel();
                self.status.error = Some(e);
            }
        }
    }

    fn queue_insertion(&mut self, target: Target) {
        self.insertions.push_back((InsertionSource::Dictation(self.latest_dictation_id), PendingInsertion::new(target, &self.status.transcript)));
    }

    fn refresh_history(&mut self, number: u64) {
        let filter = self.status.history.filter.clone();
        self.load_history(number, &filter);
    }

    fn load_history(&mut self, number: u64, filter: &HistoryFilter) {
        if let Some(db) = &mut self.history {
            match db.page(number, filter) {
                Ok(page) => {
                    self.status.history = Arc::new(page);
                    self.status.history_error = None;
                }
                Err(e) => self.status.history_error = Some(e.to_string()),
            }
        }
    }

    fn store_recognition(&mut self, text: &str, audio_ms: u64, file: Option<&str>) -> Option<i64> {
        match self.history.as_mut()?.record(text, audio_ms, file) {
            Ok(id) => { self.refresh_history(0); Some(id) }
            Err(e) => { self.status.history_error = Some(e.to_string()); None }
        }
    }

    fn poll_insertions(&mut self) -> bool {
        let Some(&(source, ref pending)) = self.insertions.front() else { return false };
        let Some(result) = pending.poll() else { return false };
        match source {
            InsertionSource::History(id) => self.status.history_insert.finish(id, result),
            InsertionSource::Dictation(id) if self.latest_dictation_id == id && pending.text == self.status.transcript => {
                self.status.inserted = result.is_ok();
                self.status.error = result.err().map(|e| format!("{e} Текст можно скопировать ниже."));
            }
            _ => {}
        }
        self.insertions.pop_front();
        true
    }

    fn finish_recording(&mut self) {
        let Some(Recording { recorder, options, target, .. }) = self.recording.take() else {
            return;
        };
        self.desktop.release_cancel();
        match recorder.finish() {
            Ok(samples) => {
                let audio_ms = samples.len() as u64 * 1000 / u64::from(crate::audio::OUTPUT_RATE);
                if let Some(done) = self.preparation.take_if(|p| p.worker.is_finished())
                    && let Err(error) = done.finish()
                {
                    self.fail(error);
                    return;
                }
                let preparation = self.preparation.take();
                if preparation.is_some() {
                    self.status.phase = Phase::WaitingForModel;
                    self.desktop.show(Indicator::WaitingForModel);
                } else {
                    self.recognition_started();
                }
                let jobs = self.jobs.clone();
                let models = self.models.clone();
                let model = self.settings.model.clone();
                let cancel = preparation.as_ref().map_or_else(
                    || Arc::new(AtomicBool::new(false)),
                    |p| Arc::clone(&p.cancel),
                );
                let flag = Arc::clone(&cancel);
                let worker = std::thread::spawn(move || {
                    // Keep the complete recording and its original paste target while
                    // the same preparation finishes, without blocking the session.
                    let ready = preparation.map_or(Ok(()), |p| {
                        p.finish()?;
                        let _ = jobs.send(Job::RecognitionStarted);
                        Ok(())
                    });
                    let result = ready.and_then(|()| {
                        speech::transcribe(&models, &model, samples, &options, flag)
                    });
                    let _ = jobs.send(Job::Recognized(target, audio_ms, result));
                });
                self.recognition_worker = Some((cancel, worker));
            }
            Err(e) => self.fail(e),
        }
    }

    fn show_recording(&mut self, started: Instant, loading_model: bool) {
        if let Some(recording) = &self.recording {
            self.status.phase = Phase::Recording { started, loading_model };
            self.desktop.show(Indicator::Recording {
                started,
                loading_model,
                level: recording.recorder.level.clone(),
            });
        }
    }

    fn recognition_started(&mut self) {
        self.status.phase = Phase::Processing;
        self.desktop.show(Indicator::Processing);
    }

    fn discard_recording(&mut self) {
        if self.recording.take().is_some() {
            self.desktop.release_cancel();
        }
        self.desktop.hide();
        self.status.phase = if self.preparation.is_some() {
            Phase::Preloading
        } else {
            Phase::Idle
        };
    }

    fn fail(&mut self, error: String) {
        self.discard_recording();
        self.status.error = Some(error);
    }

    fn start_preload(&mut self) -> Result<(), String> {
        if self.preparation.is_some()
            || speech::resident_model().is_some_and(|m| m.device.is_some())
        {
            return Ok(());
        }
        let dir = self.models.clone();
        let model = self.settings.model.clone();
        let device = self.settings.active_device().clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let worker = std::thread::Builder::new()
            .name("model-preload".into())
            .spawn(move || speech::preload(&dir, &model, &device, &flag))
            .map_err(|e| format!("Не удалось начать загрузку модели в память: {e}"))?;
        self.preparation = Some(Preparation { cancel, worker });
        Ok(())
    }

    fn preparation_pending(&self) -> bool {
        self.preparation.as_ref().is_some_and(|p| !p.worker.is_finished())
    }

    fn poll_preload(&mut self) -> bool {
        if let Phase::Recording { started, loading_model: true } = self.status.phase
            && !self.preparation_pending()
        {
            // Keep the worker result for the stop-recording path, including any error.
            self.show_recording(started, false);
            return true;
        }
        if self.status.phase != Phase::Preloading
            || !self
                .preparation
                .as_ref()
                .is_some_and(|p| p.worker.is_finished())
        {
            return false;
        }
        if let Some(p) = self.preparation.take() {
            self.status.phase = Phase::Idle;
            match p.finish() {
                Ok(()) => self.status.idle_since = Some(IdleSince::Preload(Instant::now())),
                Err(e) => self.status.error = Some(e),
            }
        }
        true
    }

    fn recognition_options(&self) -> speech::RecognitionOptions {
        speech::RecognitionOptions {
            device: self.settings.active_device().clone(),
            vocabulary: Arc::from(self.status.profiles.global_vocabulary.as_slice()),
            voice_commands: false,
        }
    }

    fn release_model(&mut self) {
        speech::unload_models();
        self.status.idle_since = None;
    }

    fn expire_idle_model(&mut self) -> bool {
        if self
            .status
            .unload_at()
            .is_some_and(|at| Instant::now() >= at)
        {
            self.status.idle_since = None;
            speech::expire_model(&self.settings.model);
            return true;
        }
        false
    }

    fn job(&mut self, job: Job) {
        match job {
            Job::FileProgress(stage, percent) => {
                if self
                    .recognition_worker
                    .as_ref()
                    .is_some_and(|(flag, _)| !flag.load(Ordering::Relaxed))
                {
                    self.status.phase = Phase::File(stage, percent);
                }
            }
            Job::FileFinished(result) => {
                self.status.phase = Phase::Idle;
                self.status.idle_since = Some(IdleSince::Recognition(Instant::now()));
                if let Some((flag, worker)) = self.recognition_worker.take() {
                    let _ = worker.join();
                    if flag.load(Ordering::Relaxed) {
                        return;
                    }
                }
                match result {
                    Ok(transcript) => {
                        self.latest_file_id = self.store_recognition(&transcript.text, 0, Some(&transcript.name));
                        self.status.error = transcript.warning.clone();
                        self.status.file_result = Some(Arc::new(transcript));
                    }
                    Err(e) => self.status.error = Some(e),
                }
            }
            Job::Progress(p) => self.status.phase = Phase::Downloading(p),
            Job::Downloaded(id, result) => {
                self.status.phase = Phase::Idle;
                if let Err(e) = result {
                    self.status.model = self.settings.model.clone();
                    self.status.error = Some(e);
                } else {
                    if id != self.settings.model {
                        self.release_model();
                    }
                    self.settings.model = id;
                    self.status.device = self.settings.active_device().clone();
                    self.status.installed = speech::MODELS
                        .iter()
                        .filter(|m| speech::is_ready(&self.models, m.id))
                        .map(|m| m.id)
                        .collect();
                    self.save();
                }
            }
            Job::RecognitionStarted => self.recognition_started(),
            Job::Recognized(target, audio_ms, result) => {
                if let Some((_, worker)) = self.recognition_worker.take() {
                    let _ = worker.join();
                }
                self.status.idle_since = Some(IdleSince::Recognition(Instant::now()));
                self.desktop.hide();
                self.status.phase = Phase::Idle;
                match result {
                    Ok(text) if !text.is_empty() => {
                        self.status.dictation_cleared = false;
                        self.latest_dictation_id = self.store_recognition(&text, audio_ms, None);
                        self.status.transcript = text;
                        self.status.inserted = false;
                        self.queue_insertion(target);
                    }
                    Ok(_) => {
                        // A spoken delete command may intentionally erase the entire utterance.
                        self.latest_dictation_id = None;
                        self.status.transcript.clear();
                        self.status.inserted = false;
                        self.status.dictation_cleared = true;
                        self.status.error = None;
                    }
                    Err(e) => self.status.error = Some(e),
                }
            }
        }
    }
}

fn data_directory() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    if let Some(dir) = exe.parent()
        && dir.join("portable.flag").is_file()
    {
        return Ok(dir.join("data"));
    }
    std::env::var_os("LOCALAPPDATA").map(|dir| PathBuf::from(dir).join("K1mo-STT"))
        .ok_or_else(|| "Windows не сообщила путь к LocalAppData.".to_owned())
}

pub fn start(ctx: egui::Context) -> (Sender<Command>, Receiver<Status>, JoinHandle<()>) {
    let (commands, input) = mpsc::channel();
    let (output, status) = mpsc::channel();
    let controller = std::thread::spawn(move || {
        let (jobs, results) = mpsc::channel();
        let session = data_directory().and_then(|dir| Session::new(dir, jobs));
        let mut session = match session {
            Ok(s) => s,
            Err(e) => {
                let _ = output.send(Status {
                    error: Some(e),
                    ..Status::default()
                });
                ctx.request_repaint();
                return;
            }
        };
        let mut changed = true;
        loop {
            if changed {
                if output.send(session.status.clone()).is_err() {
                    break;
                }
                ctx.request_repaint();
                changed = false;
            }
            match input.recv_timeout(Duration::from_millis(20)) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(command) => {
                    session.command(command);
                    changed = true;
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            while let Some(event) = session.desktop.poll() {
                session.shortcut(event);
                changed = true;
            }
            while let Ok(job) = results.try_recv() {
                session.job(job);
                changed = true;
            }
            changed |= session.poll_insertions();
            changed |= session.poll_preload();
            changed |= session.expire_idle_model();
            if let Some(e) = session.recording.as_ref().and_then(|r| r.recorder.error()) {
                session.fail(e);
                changed = true;
            } else if session.recording.as_ref().is_some_and(|r| r.recorder.at_limit()) {
                session.finish_recording();
                changed = true;
            }
        }
        if let Some((flag, worker)) = session.recognition_worker.take() {
            flag.store(true, Ordering::Relaxed);
            let _ = worker.join();
        }
        if let Some(preparation) = session.preparation.take() {
            preparation.cancel.store(true, Ordering::Relaxed);
            let _ = preparation.finish();
        }
        session.release_model();
    });
    (commands, status, controller)
}

#[cfg(test)]
mod history_insert_tests {
    use super::{HistoryInsert, RepeatSource};

    #[test]
    fn selected_record_is_consumed_only_once_in_an_external_field() {
        let mut state = HistoryInsert::Armed(42);
        assert!(matches!(state.repeat(false), RepeatSource::Wait));
        assert!(matches!(state.repeat(true), RepeatSource::History(42)));
        assert!(matches!(state.repeat(true), RepeatSource::Wait));
        state.finish(41, Ok(()));
        assert!(matches!(state.repeat(true), RepeatSource::Wait));
        state.finish(42, Ok(()));
        assert!(matches!(state.repeat(true), RepeatSource::LastDictation));
        state = HistoryInsert::Idle;
        assert!(matches!(state.repeat(true), RepeatSource::LastDictation));
    }
}

#[cfg(test)]
mod vocabulary_settings_tests {
    use super::Settings;

    #[test]
    fn saving_a_legacy_dictionary_preserves_settings_and_added_pronunciations() {
        let previous = r#"{"model":"tiny","hotkey":"F9","vocabulary":["Rust","OpenAI"]}"#;
        let mut settings: Settings = serde_json::from_str(previous).unwrap();
        assert!(settings.profiles.is_empty() && !settings.voice_commands);
        settings.profiles.push(crate::profiles::Profile {
            name: "Код".into(), executable: "Code.exe".into(), voice_commands: true,
            vocabulary: vec![crate::vocabulary::Entry { written: "SQL".into(), pronunciations: vec!["эс кью эл".into()] }],
        });
        assert!(settings.vocabulary[0].pronunciations.is_empty());
        settings.vocabulary[1].pronunciations.push("опен эй ай".into());
        let dir = tempfile::tempdir().unwrap();
        settings.save(dir.path()).unwrap();
        let saved = std::fs::read(dir.path().join("settings.json")).unwrap();
        let reloaded: Settings = serde_json::from_slice(&saved).unwrap();
        assert_eq!(reloaded.model, "tiny");
        assert_eq!(reloaded.hotkey, "F9");
        assert_eq!(reloaded.vocabulary, settings.vocabulary);
        assert_eq!(reloaded.profiles, settings.profiles);
        assert!(reloaded.profile_config().for_window(Some("code.exe")).voice_commands);
    }
}
