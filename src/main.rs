#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod dependencies;
mod desktop;
mod file_picker;
mod history;
mod media;
mod profiles;
mod session;
mod speech;
mod updater;
mod vocabulary;

use eframe::egui::{self, Color32, FontFamily, FontId, Margin, RichText, Stroke, Vec2};
use session::{Command, DictationMode, Phase, ShortcutAction, Status};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

const PAPER: Color32 = Color32::from_rgb(242, 245, 244);
const INK: Color32 = Color32::from_rgb(22, 44, 39);
const MUTED: Color32 = Color32::from_rgb(69, 91, 83);
const BORDER: Color32 = Color32::from_rgb(202, 215, 208);
const DEEP: Color32 = Color32::from_rgb(22, 69, 57);
const MINT: Color32 = Color32::from_rgb(198, 245, 185);
const RAIL: Color32 = Color32::from_rgb(23, 45, 40);

fn main() -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("K1mo STT")
            .with_inner_size([920.0, 730.0])
            .with_min_inner_size([460.0, 420.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "K1mo STT",
        options,
        Box::new(|cc| Ok(Box::new(App::new(cc)))),
    )
}

struct ShortcutEditor {
    action: ShortcutAction,
    stage: CaptureStage,
    preview: String,
}

enum CaptureStage {
    Listening(desktop::KeyCapture),
    Saving(Receiver<Result<(), String>>),
    Error(String),
}

impl ShortcutEditor {
    fn new(action: ShortcutAction) -> Self {
        let stage = desktop::KeyCapture::begin()
            .map(CaptureStage::Listening)
            .unwrap_or_else(CaptureStage::Error);
        Self { action, stage, preview: String::new() }
    }

    fn show(&mut self, ctx: &egui::Context, commands: &Sender<Command>) -> bool {
        match &mut self.stage {
            CaptureStage::Listening(capture) => match capture.poll(ctx) {
                desktop::CaptureFrame::Listening(chord) => self.preview = chord,
                desktop::CaptureFrame::Finished(Err(error)) => self.stage = CaptureStage::Error(error),
                desktop::CaptureFrame::Finished(Ok(key)) => {
                    self.preview.clone_from(&key);
                    let (reply, result) = std::sync::mpsc::channel();
                    self.stage = CaptureStage::Saving(result);
                    if commands.send(Command::AssignShortcut(self.action, key, reply)).is_err() {
                        self.stage = CaptureStage::Error("Служба горячих клавиш недоступна.".into());
                    }
                }
            },
            CaptureStage::Saving(result) => match result.try_recv() {
                Ok(Ok(())) => return true,
                Ok(Err(error)) => self.stage = CaptureStage::Error(error),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.stage = CaptureStage::Error("Служба горячих клавиш недоступна.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            },
            CaptureStage::Error(_) => {}
        }
        let mut close = false;
        let frame = egui::Frame::popup(&ctx.style()).inner_margin(Margin::same(18));
        egui::Modal::new(egui::Id::new("assign-shortcut")).frame(frame).show(ctx, |ui| {
            ui.set_max_width((ctx.content_rect().width() - 66.).clamp(190., 380.));
            ui.label(title(self.action.label(), 23.));
            match &self.stage {
                CaptureStage::Listening(_) => {
                    ui.label("Нажмите нужные клавиши вместе и отпустите все, чтобы сохранить сочетание.");
                    ui.add_space(8.);
                    let current = if self.preview.is_empty() { "Ожидание клавиш…" } else { &self.preview };
                    ui.label(title(current, 21.).color(DEEP));
                    ui.add_space(8.);
                    ui.small("При сочетании нескольких обычных клавиш их также получит активное приложение.");
                    close = ui.button("Отменить назначение").clicked();
                }
                CaptureStage::Saving(_) => { ui.label(format!("Сохраняем {}…", self.preview)); }
                CaptureStage::Error(error) => {
                    if !self.preview.is_empty() { ui.strong(&self.preview); }
                    ui.label(error);
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Назначить ещё раз").clicked() { *self = Self::new(self.action); }
                        close = ui.button("Закрыть").clicked();
                    });
                }
            }
        });
        if !matches!(self.stage, CaptureStage::Error(_)) {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
        close
    }
}

struct App {
    updater: updater::Updates,
    commands: Sender<Command>,
    updates: Receiver<Status>,
    worker: Option<std::thread::JoinHandle<()>>,
    status: Status,
    choice: String,
    edit: Option<ShortcutEditor>,
    connected: bool,
    tab: Tab,
    file: Option<PathBuf>,
    speakers: bool,
    picker_error: Option<String>,
    export_result: Option<Result<PathBuf, String>>,
    cancelling: bool,
    dependency_check: BackgroundQuery<dependencies::Report>,
    microphones: BackgroundQuery<Vec<audio::Microphone>>,
    profile_editor: profiles::Editor,
    confirm_removal: Option<i64>,
    history_filter: history::Filter,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Dictation,
    File,
    Vocabulary,
    History,
    Statistics,
    Settings,
}

impl Tab {
    fn label(self) -> &'static str {
        match self {
            Self::Dictation => "Диктовка",
            Self::File => "Файл",
            Self::Vocabulary => "Словарик",
            Self::History => "История",
            Self::Statistics => "Статистика",
            Self::Settings => "Настройки",
        }
    }

    fn icon(self, ui: &egui::Ui, center: egui::Pos2, color: Color32) {
        let p = ui.painter();
        let stroke = Stroke::new(1.75, color);
        let pt = |x: f32, y: f32| center + Vec2::new(x - 12., y - 12.);
        let line = |from: (f32, f32), to: (f32, f32)| {
            p.line_segment([pt(from.0, from.1), pt(to.0, to.1)], stroke);
        };
        let path = |coords: &[(f32, f32)]| {
            p.add(egui::Shape::line(coords.iter().map(|&(x, y)| pt(x, y)).collect(), stroke));
        };
        match self {
            Self::Dictation => {
                let capsule = egui::Rect::from_min_max(pt(8.5, 2.), pt(15.5, 14.5));
                p.rect_stroke(capsule, 4., stroke, egui::StrokeKind::Middle);
                path(&[(5., 11.), (5.3, 13.8), (6.8, 16.2), (9., 17.8), (12., 18.4),
                    (15., 17.8), (17.2, 16.2), (18.7, 13.8), (19., 11.)]);
                line((12., 18.4), (12., 22.));
                line((8.5, 22.), (15.5, 22.));
            }
            Self::File => {
                path(&[(5., 2.), (14., 2.), (19., 7.), (19., 22.), (5., 22.), (5., 2.)]);
                path(&[(14., 2.), (14., 7.), (19., 7.)]);
                line((8., 12.), (16., 12.));
                line((8., 16.), (14., 16.));
            }
            Self::Vocabulary => {
                path(&[(12., 6.), (8., 4.), (2., 4.), (2., 19.), (8., 19.), (12., 21.),
                    (16., 19.), (22., 19.), (22., 4.), (16., 4.), (12., 6.), (12., 21.)]);
            }
            Self::Settings => {
                for (y, x) in [(5., 8.), (12., 16.), (19., 10.)] {
                    line((3., y), (x - 2.8, y));
                    line((x + 2.8, y), (21., y));
                    p.circle_stroke(pt(x, y), 2.6, stroke);
                }
            }
            Self::History => {
                p.circle_stroke(pt(12., 12.), 9., stroke);
                path(&[(12., 6.), (12., 12.), (16., 15.)]);
            }
            Self::Statistics => {
                path(&[(3., 3.), (3., 21.), (22., 21.)]);
                for (x,y) in [(8., 15.), (13., 10.), (18., 5.)] { line((x, y), (x, 18.)); }
            }
        }
    }
}

enum BackgroundQuery<T> {
    NotStarted,
    Running(Receiver<Result<T, String>>),
    Ready(T),
    Failed(String),
}

impl<T: Send + 'static> BackgroundQuery<T> {
    fn start(
        &mut self,
        ctx: &egui::Context,
        query: impl FnOnce() -> Result<T, String> + Send + 'static,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = ctx.clone();
        *self = match std::thread::Builder::new().spawn(move || {
            let _ = tx.send(query());
            ctx.request_repaint();
        }) {
            Ok(_) => Self::Running(rx),
            Err(e) => Self::Failed(e.to_string()),
        };
    }

    fn poll(&mut self) {
        if let Self::Running(rx) = self {
            match rx.try_recv() {
                Ok(Ok(value)) => *self = Self::Ready(value),
                Ok(Err(error)) => *self = Self::Failed(error),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    *self = Self::Failed("Проверка прервалась.".into());
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }
}

fn title(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).font(FontId::new(size, FontFamily::Name("heading".into())))
}

fn theme(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    let sys =
        std::path::PathBuf::from(std::env::var_os("WINDIR").unwrap_or_else(|| "C:/Windows".into()))
            .join("Fonts");
    for (family, name, file) in [
        (FontFamily::Proportional, "Segoe", "segoeui.ttf"),
        (
            FontFamily::Name("heading".into()),
            "Segoe semibold",
            "seguisb.ttf",
        ),
        (FontFamily::Monospace, "Consolas", "consola.ttf"),
    ] {
        let mut fallback = fonts.families.get(&family)
            .unwrap_or(&fonts.families[&FontFamily::Proportional]).clone();
        if let Ok(bytes) = std::fs::read(sys.join(file)) {
            fonts
                .font_data
                .insert(name.into(), egui::FontData::from_owned(bytes).into());
            fallback.insert(0, name.into());
        }
        fonts.families.insert(family, fallback);
    }
    ctx.set_fonts(fonts);
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::light();
    style.visuals.override_text_color = Some(INK);
    style.visuals.panel_fill = PAPER;
    style.visuals.window_fill = Color32::WHITE;
    style.visuals.selection.bg_fill = Color32::from_rgb(180, 220, 196);
    style.visuals.selection.stroke = Stroke::new(1., DEEP);
    style.visuals.hyperlink_color = DEEP;
    style.visuals.disabled_alpha = 0.78;
    let widgets = &mut style.visuals.widgets;
    for (state, fill) in [
        (&mut widgets.inactive, Color32::from_rgb(236, 241, 238)),
        (&mut widgets.hovered, Color32::from_rgb(217, 232, 223)),
        (&mut widgets.active, Color32::from_rgb(197, 221, 204)),
    ] {
        state.weak_bg_fill = fill;
        state.bg_fill = fill;
        state.bg_stroke = Stroke::new(1., BORDER);
        state.fg_stroke = Stroke::new(1.5, INK);
        state.corner_radius = egui::CornerRadius::same(6);
    }
    style.spacing.item_spacing = egui::vec2(9., 7.);
    style.spacing.button_padding = egui::vec2(12., 6.);
    style.spacing.interact_size.y = 31.;
    style.spacing.scroll.bar_width = 9.;
    for (text_style, font) in [
        (egui::TextStyle::Body, FontId::proportional(16.)),
        (egui::TextStyle::Button, FontId::proportional(15.)),
        (egui::TextStyle::Small, FontId::proportional(13.)),
        (egui::TextStyle::Monospace, FontId::monospace(14.)),
    ] {
        style.text_styles.insert(text_style, font);
    }
    ctx.set_style(style);
}

fn panel() -> egui::Frame {
    egui::Frame::new()
        .fill(Color32::WHITE)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(10)
        .inner_margin(Margin::symmetric(18, 15))
}

fn primary_action(ui: &mut egui::Ui, enabled: bool, label: &str) -> egui::Response {
    let (fill, text) = if enabled {
        (DEEP, Color32::WHITE)
    } else {
        (Color32::from_rgb(224, 232, 226), Color32::from_rgb(44, 65, 56))
    };
    ui.add_enabled(enabled, egui::Button::new(RichText::new(label).color(text)).fill(fill))
}

fn progress_meter(ui: &mut egui::Ui, stage: &str, percent: u8) {
    let percent = percent.min(100);
    ui.horizontal(|ui| {
        ui.label(RichText::new(stage).color(INK));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(title(format!("{percent}%"), 16.).color(DEEP));
        });
    });
    let (track, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.), egui::Sense::hover());
    ui.painter().rect_filled(track, 4., Color32::from_rgb(220, 230, 223));
    if percent > 0 {
        let fill = egui::Rect::from_min_size(track.min, Vec2::new(track.width() * f32::from(percent) / 100., track.height()));
        ui.painter().rect_filled(fill, 4., DEEP);
    }
}

fn official_page_button(ui: &mut egui::Ui, label: &str, url: &str) {
    if ui.button(label).on_hover_text(url).clicked() {
        ui.ctx().open_url(egui::OpenUrl::new_tab(url));
    }
}

fn dependency_heading(
    ui: &mut egui::Ui,
    name: &str,
    item: Option<&dependencies::Dependency>,
    checking: bool,
) {
    use dependencies::State;
    ui.horizontal_wrapped(|ui| {
        ui.label(title(name, 20.));
        let (label, color) = match item.map(|d| d.state) {
            Some(State::Ready) => ("Установлено", DEEP),
            Some(State::Missing) => ("Нужно установить", Color32::from_rgb(138, 64, 29)),
            Some(State::Incompatible) => ("Несовместимая версия", Color32::from_rgb(138, 64, 29)),
            Some(State::Error) => ("Ошибка проверки", Color32::from_rgb(138, 64, 29)),
            Some(State::Unchecked) => ("Проверка недоступна", MUTED),
            None if checking => ("Проверяется…", MUTED),
            None => ("Нет данных", MUTED),
        };
        ui.colored_label(color, label);
    });
    if let Some(item) = item {
        ui.label(RichText::new(&item.detail).size(13.).color(MUTED));
    }
}

fn model_in_memory(ui: &mut egui::Ui, status: &Status, connected: bool) -> Option<Command> {
    let resident = speech::resident_model();
    let selected_name = speech::MODELS
        .iter()
        .find(|m| m.id == status.model)
        .map_or(status.model.as_str(), |m| m.name);
    let installed = status.installed.contains(&status.model.as_str());
    let can_load = connected
        && status.phase == Phase::Idle
        && installed
        && resident.as_ref().is_none_or(|m| m.device.is_none());
    let can_unload = connected && resident.is_some() && status.phase.can_unload_model();
    let command = ui
        .horizontal_wrapped(|ui| {
            ui.strong("Модель в памяти");
            let load = ui
                .add_enabled(can_load, egui::Button::new("Загрузить в память"))
                .on_hover_text(format!("{selected_name} · {}", status.device.label()));
            let unload = ui.add_enabled(can_unload, egui::Button::new("Выгрузить сейчас"));
            if load.clicked() {
                Some(Command::PreloadModel)
            } else if unload.clicked() {
                Some(Command::UnloadModel)
            } else {
                None
            }
        })
        .inner;
    if let Some(model) = resident {
        ui.label(format!(
            "{} · {}",
            model.name,
            model.device.as_deref().unwrap_or("Устройство уточняется…")
        ));
        if status.retention == session::Retention::UntilExit {
            ui.label("Автовыгрузка отключена");
        } else if status.holds_until_first_use() {
            ui.label("Модель останется в памяти до первого распознавания.");
        } else if let Some(deadline) = status.unload_at() {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
            ui.label(format!(
                "До выгрузки — {}:{:02}",
                seconds / 60,
                seconds % 60
            ));
        } else {
            ui.label("Отсчёт начнётся после завершения текущей операции.");
        }
        // Refresh the countdown and detect an idle Parakeet worker exiting.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
    } else if !installed {
        ui.label("Для загрузки в память сначала скачайте и выберите модель.");
    } else if status.phase != Phase::Preloading {
        ui.label("В памяти нет загруженной модели.");
    }
    if status.phase == Phase::Preloading {
        ui.label(format!(
            "Идёт подготовка {selected_name}. Уже можно начать запись горячей клавишей."
        ));
    }
    command
}

fn settings(
    ui: &mut egui::Ui,
    check: &mut BackgroundQuery<dependencies::Report>,
    engine: &speech::AccelerationStatus,
    status: &Status,
    connected: bool,
) -> Option<Command> {
    use speech::DevicePreference;
    let can_change = connected && status.phase == Phase::Idle;
    let saved = &status.device;
    let mut choice = saved.clone();
    let mut retention = status.retention;
    let parakeet = speech::MODELS
        .iter()
        .any(|m| m.id == status.model && m.is_parakeet());
    if matches!(check, BackgroundQuery::NotStarted) {
        check.start(ui.ctx(), || Ok(dependencies::inspect()));
    }
    speech::request_device_inventory(&status.model);
    let checking = matches!(check, BackgroundQuery::Running(_));
    let report = match &*check {
        BackgroundQuery::Ready(report) => Some(report),
        _ => None,
    };
    ui.add_space(8.);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        ui.label(title(
            if parakeet {
                "Устройство для Parakeet"
            } else {
                "Устройство для Whisper"
            },
            20.,
        ));
        ui.add_enabled_ui(can_change, |ui| {
            egui::ComboBox::from_id_salt("recognition-device")
                .selected_text(saved.label())
                .width(ui.available_width())
                .truncate()
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut choice, DevicePreference::Auto, "Автоматически");
                    ui.selectable_value(&mut choice, DevicePreference::Cpu, "CPU");
                    for gpu in engine.devices.iter().flatten() {
                        ui.selectable_value(&mut choice, gpu.clone(), gpu.label());
                    }
                });
        });
        ui.label(&engine.detail);
        if engine.gpu_supported && engine.devices.is_none() {
            ui.label(RichText::new("Поиск видеокарт…").size(13.).color(MUTED));
            ui.ctx().request_repaint_after(Duration::from_millis(450));
        }
    });
    ui.add_space(8.);
    let memory_command = panel()
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Выгрузка модели из памяти", 20.));
            ui.add_enabled_ui(can_change, |ui| {
                egui::ComboBox::from_id_salt("model-retention")
                    .selected_text(retention.label())
                    .width(ui.available_width())
                    .show_ui(ui, |ui| {
                        for option in session::Retention::OPTIONS {
                            ui.selectable_value(&mut retention, option, option.label());
                        }
                    });
            });
            ui.separator();
            model_in_memory(ui, status, connected)
        })
        .inner;
    ui.add_space(14.);
    let refresh = ui.horizontal_wrapped(|ui| {
        ui.label(title("Дополнения", 20.));
        ui.add_enabled(!checking, egui::Button::new(if checking { "Проверяем…" } else { "Проверить ещё раз" })).clicked()
    }).inner;
    if let BackgroundQuery::Failed(error) = &*check {
        ui.label(error.as_str());
    }
    ui.add_space(2.);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        dependency_heading(ui, "FFmpeg", report.map(|r| &r.ffmpeg), checking);
        ui.label("Для чтения аудио и видео. Поместите ffmpeg.exe рядом с приложением или добавьте его в PATH.");
        official_page_button(ui, "Загрузки FFmpeg для Windows", "https://ffmpeg.org/download.html#build-windows");
    });
    ui.add_space(8.);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        dependency_heading(ui, "Python", report.map(|r| &r.python), checking);
        ui.label("Parakeet и функция «Различать говорящих» используют 64-разрядный Python. Добавьте python.exe в PATH или задайте путь через K1MO_PYTHON.");
        official_page_button(ui, "Загрузки Python для Windows", "https://www.python.org/downloads/windows/");
    });
    ui.add_space(8.);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        dependency_heading(ui, "sherpa-onnx", report.map(|r| &r.sherpa), checking);
        ui.label("Для Parakeet на CPU и разделения по говорящим.");
        python_package(
            ui,
            "sherpa-onnx==2.0.3",
            "https://pypi.org/project/sherpa-onnx/2.0.3/",
        );
    });
    ui.add_space(8.);
    panel().show(ui, |ui| {
        ui.set_min_width(ui.available_width());
        dependency_heading(ui, "ONNX Runtime с DirectML", report.map(|r| &r.directml), checking);
        ui.label("Энкодер Parakeet обрабатывает звук на выбранной видеокарте DirectX 12. Пакеты для Python 3.11–3.14 (Windows x64) устанавливаются одной командой.");
        python_package(ui, "onnxruntime-directml==1.24.4 kaldi-native-fbank==1.23.3", "https://pypi.org/project/onnxruntime-directml/1.24.4/");
    });
    if refresh {
        check.start(ui.ctx(), || Ok(dependencies::inspect()));
    }
    if memory_command.is_some() {
        memory_command
    } else if choice != *saved {
        Some(Command::Device(choice))
    } else if retention != status.retention {
        Some(Command::Retention(retention))
    } else {
        None
    }
}

fn python_package(ui: &mut egui::Ui, packages: &str, url: &str) {
    let python = if std::env::var_os("K1MO_PYTHON").is_some() {
        "& $env:K1MO_PYTHON"
    } else {
        "python"
    };
    let command = format!("{python} -m pip install {packages}");
    ui.monospace(&command);
    ui.horizontal_wrapped(|ui| {
        if ui.button("Скопировать команду").clicked() {
            ui.ctx().copy_text(command);
        }
        official_page_button(ui, "Открыть пакет на PyPI", url);
    });
}

fn wave(ui: &egui::Ui, center: egui::Pos2, color: Color32, unit: f32) {
    for (i, height) in [3., 7., 12., 6., 10., 4., 2.].iter().enumerate() {
        let x = center.x + (i as f32 - 3.0) * 4.5 * unit;
        let dy = height * unit;
        ui.painter().line_segment(
            [egui::pos2(x, center.y - dy), egui::pos2(x, center.y + dy)],
            Stroke::new(2.6 * unit, color),
        );
    }
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        theme(&cc.egui_ctx);
        let (commands, updates, worker) = session::start(cc.egui_ctx.clone());
        Self {
            updater: updater::Updates::default(),
            commands,
            updates,
            worker: Some(worker),
            status: Status::default(),
            choice: Status::default().model,
            edit: None,
            connected: false,
            tab: Tab::Dictation,
            file: None,
            speakers: false,
            picker_error: None,
            export_result: None,
            cancelling: false,
            dependency_check: BackgroundQuery::NotStarted,
            microphones: BackgroundQuery::NotStarted,
            profile_editor: profiles::Editor::default(),
            confirm_removal: None,
            history_filter: history::Filter::default(),
        }
    }

    fn send(&mut self, command: Command) {
        if self.commands.send(command).is_err() {
            self.status.error =
                Some("Служба диктовки остановилась. Перезапустите приложение.".into());
        }
    }

    fn dictation_settings(&mut self, ui: &mut egui::Ui) {
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Управление диктовкой", 20.));
            ui.add_enabled_ui(self.connected && self.status.phase.can_assign_shortcuts(), |ui| {
                let mut mode = self.status.dictation_mode;
                ui.radio_value(&mut mode, DictationMode::Toggle, "Первое нажатие — начать, второе — остановить");
                ui.radio_value(&mut mode, DictationMode::Hold, "Удерживать, пока говорю");
                if mode != self.status.dictation_mode {
                    self.send(Command::DictationMode(mode));
                }
                ui.add_space(6.);
                for (action, key) in [
                    (ShortcutAction::Dictation, &self.status.hotkey),
                    (ShortcutAction::Cancel, &self.status.cancel_hotkey),
                    (ShortcutAction::Repeat, &self.status.repeat_hotkey),
                ] {
                    ui.push_id(action.label(), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(action.label());
                            ui.strong(key);
                            if ui.button("Назначить").clicked() {
                                self.edit = Some(ShortcutEditor::new(action));
                            }
                        });
                    });
                }
                if self.connected && !self.status.repeat_registered {
                    ui.label("Сочетание недоступно. Выберите другое или примените его ещё раз.");
                } else {
                    ui.label("Поставьте курсор в нужное поле и нажмите сочетание, чтобы вставить последнюю фразу.");
                }
            });
        });
    }

    fn microphone_settings(&mut self, ui: &mut egui::Ui) {
        if matches!(self.microphones, BackgroundQuery::NotStarted) {
            self.microphones.start(ui.ctx(), audio::microphones);
        }
        self.microphones.poll();
        let loading = matches!(self.microphones, BackgroundQuery::Running(_));
        let mut command = None;
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Микрофон для диктовки", 20.));
            let saved = self.status.microphone.as_ref();
            const DEFAULT: &str = "По умолчанию в Windows";
            let devices = match &self.microphones {
                BackgroundQuery::Ready(devices) => devices.as_slice(),
                _ => &[],
            };
            let connected = saved.and_then(|mic| devices.iter().find(|d| d.id == mic.id));
            let selected = connected.or(saved).map_or(DEFAULT, |mic| mic.name.as_str());
            ui.add_enabled_ui(self.connected && self.status.phase == Phase::Idle, |ui| {
                egui::ComboBox::from_id_salt("dictation-microphone")
                    .width(ui.available_width())
                    .selected_text(selected)
                    .truncate()
                    .show_ui(ui, |ui| {
                        if ui.selectable_label(saved.is_none(), DEFAULT).clicked() && saved.is_some() {
                            command = Some(Command::Microphone(None));
                        }
                        for device in devices {
                            let active = saved.is_some_and(|mic| mic.id == device.id);
                            if ui.selectable_label(active, &device.name).clicked() && !active {
                                command = Some(Command::Microphone(Some(device.clone())));
                            }
                        }
                    });
            });
            match &self.microphones {
                BackgroundQuery::Ready(_) if saved.is_some() && connected.is_none() => {
                    ui.label("Выбранный микрофон отключён. Подключите его и обновите список или выберите другой.");
                }
                BackgroundQuery::Ready(devices) if devices.is_empty() => {
                    ui.label("Устройства ввода не найдены.");
                }
                BackgroundQuery::Failed(error) => { ui.label(error.as_str()); }
                _ => {}
            }
            if loading {
                ui.label(RichText::new("Поиск микрофонов…").size(13.).color(MUTED));
                ui.ctx().request_repaint_after(Duration::from_millis(400));
            } else if ui.button("Обновить список микрофонов").clicked() {
                self.microphones.start(ui.ctx(), audio::microphones);
            }
        });
        if let Some(command) = command {
            self.send(command);
        }
    }

    fn navigation(&mut self, ctx: &egui::Context) {
        let compact = ctx.available_rect().width() < 670.;
        egui::SidePanel::right("navigation")
            .resizable(false)
            .exact_width(if compact { 58. } else { 104. })
            .show_separator_line(false)
            .frame(egui::Frame::new().fill(RAIL).inner_margin(Margin::symmetric(6, 12)))
            .show(ctx, |ui| {
                let height = ui.available_height();
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    let top = ui.next_widget_position().y;
                    let (brand, response) = ui.allocate_exact_size(
                        Vec2::new(ui.available_width(), 40.), egui::Sense::hover(),
                    );
                    response.on_hover_text("K1mo STT");
                    let mark = egui::Rect::from_center_size(brand.center(), Vec2::splat(34.));
                    ui.painter().rect_filled(mark, 9., MINT);
                    wave(ui, brand.center(), RAIL, 0.78);
                    ui.add_space(15.);
                    for tab in [Tab::Dictation, Tab::File, Tab::Vocabulary, Tab::History, Tab::Statistics, Tab::Settings] {
                        let active = self.tab == tab;
                        let button_height = if compact { 46. } else { 64. };
                        if tab == Tab::Settings {
                            let remaining = height - (ui.next_widget_position().y - top);
                            ui.add_space((remaining - button_height - 2.).max(0.));
                        }
                        let (rect, response) = ui.allocate_exact_size(
                            Vec2::new(ui.available_width(), button_height),
                            egui::Sense::click(),
                        );
                        let response = response.on_hover_text(tab.label());
                        response.widget_info(|| egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel, true, active, tab.label(),
                        ));
                        let color = if active { INK } else { Color32::from_rgb(233, 243, 235) };
                        if active {
                            ui.painter().rect_filled(rect, 7., MINT);
                        } else if response.hovered() || response.has_focus() {
                            ui.painter().rect_filled(rect, 7., Color32::from_rgb(51, 78, 68));
                        }
                        if response.has_focus() {
                            ui.painter().rect_stroke(rect.shrink(1.), 7., Stroke::new(2., color), egui::StrokeKind::Inside);
                        }
                        let center = rect.center();
                        tab.icon(ui, if compact { center } else { center - Vec2::new(0., 9.) }, color);
                        if !compact {
                            ui.painter().text(
                                center + Vec2::new(0., 14.), egui::Align2::CENTER_CENTER,
                                tab.label(), FontId::proportional(14.), color,
                            );
                        }
                        if response.clicked() {
                            self.tab = tab;
                        }
                    }
                });
            });
    }

    fn header(&self, ui: &mut egui::Ui, engine: &speech::AccelerationStatus) {
        let device = match engine.backend {
            Some(speech::Backend::Cpu)
                if speech::MODELS.iter().any(|m| m.id == self.status.model && m.is_parakeet()) =>
            {
                "Parakeet · CPU"
            }
            Some(speech::Backend::Cpu) => "Whisper · CPU",
            Some(speech::Backend::Vulkan) => "Whisper · Vulkan GPU",
            Some(speech::Backend::DirectMl) => "Parakeet · DirectML GPU",
            None => "Локальное распознавание",
        };
        ui.horizontal_wrapped(|ui| {
            let heading = match self.tab {
                Tab::File => "Транскрибация файла",
                _ => self.tab.label(),
            };
            ui.label(title(heading, 28.));
            if ui.available_width() > 188. {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(RichText::new(device).size(14.).color(MUTED)).on_hover_text(&engine.detail);
                });
            } else {
                ui.label(RichText::new(device).size(14.).color(MUTED)).on_hover_text(&engine.detail);
            }
        });
    }

    fn shortcut(&mut self, ui: &mut egui::Ui) {
        let ready =
            self.status.installed.contains(&self.status.model.as_str()) && self.status.registered;
        let (caption, color) = match self.status.phase {
            Phase::Recording { started, .. } => (
                desktop::recording_caption(started),
                Color32::from_rgb(255, 168, 151),
            ),
            Phase::WaitingForModel => ("Запись завершена, ждём модель".into(), MINT),
            Phase::Processing => ("Распознаём речь…".into(), MINT),
            Phase::Preloading => ("Загружаем модель в память · можно диктовать".into(), MINT),
            Phase::Downloading(p) => (format!("Загрузка модели · {p}%"), MINT),
            Phase::File(_, _) => ("Обрабатывается файл".into(), MINT),
            Phase::Idle if ready => (
                format!(
                    "Готово к записи · {}",
                    speech::MODELS
                        .iter()
                        .find(|m| m.id == self.status.model)
                        .map_or(self.status.model.as_str(), |m| m.name)
                ),
                MINT,
            ),
            Phase::Idle if !self.connected => ("Подключение…".into(), MINT),
            Phase::Idle if !self.status.registered => ("Выберите свободную клавишу".into(), MINT),
            Phase::Idle => ("Скачайте модель для начала".into(), MINT),
        };
        egui::Frame::new().fill(DEEP).corner_radius(16).inner_margin(Margin::symmetric(22, 18)).show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal(|ui| {
                let (r, _) = ui.allocate_exact_size(Vec2::splat(8.), egui::Sense::hover());
                ui.painter().circle_filled(r.center(), 4., color);
                ui.label(RichText::new(caption).size(14.).color(color));
            });
            ui.add_space(7.);
            ui.horizontal_wrapped(|ui| {
                for (i, key) in self.status.hotkey.split('+').enumerate() {
                    if i > 0 { ui.label(RichText::new("+").size(18.).color(MINT)); }
                    egui::Frame::new().fill(Color32::from_rgb(43, 82, 71))
                        .stroke(Stroke::new(1., Color32::from_rgb(94, 129, 116))).corner_radius(6)
                        .inner_margin(Margin::symmetric(11, 3)).show(ui, |ui| {
                            ui.label(title(key, 19.).color(Color32::WHITE));
                        });
                }
                ui.add_space(5.);
                if ui.add_enabled(self.connected && self.status.phase.can_assign_shortcuts(),
                    egui::Button::new(RichText::new("Назначить").color(MINT).underline()).frame(false)).clicked() {
                    self.edit = Some(ShortcutEditor::new(ShortcutAction::Dictation));
                }
            });
            ui.add_space(6.);
            let gesture = match self.status.dictation_mode {
                DictationMode::Toggle => "Нажмите сочетание для записи и ещё раз для остановки.",
                DictationMode::Hold => "Удерживайте сочетание, пока говорите. Отпустите для вставки.",
            };
            ui.label(RichText::new(format!("{gesture} Отмена записи — {}.", self.status.cancel_hotkey)).color(Color32::from_rgb(218, 232, 222)).size(14.));
            if let Some(profile) = &self.status.last_profile {
                ui.label(RichText::new(format!("Профиль записи · {profile}")).color(MINT).size(13.));
            }
        });
    }

    fn models(&mut self, ui: &mut egui::Ui) {
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Модель распознавания", 20.));
            ui.add_space(6.);
            let current_name = speech::MODELS
                .iter()
                .find(|m| m.id == self.choice)
                .map_or(self.choice.as_str(), |m| m.name)
                .to_owned();
            ui.add_enabled_ui(self.connected && self.status.phase == Phase::Idle, |ui| {
                egui::ComboBox::from_id_salt("model")
                    .width(ui.available_width())
                    .selected_text(current_name)
                    .truncate()
                    .show_ui(ui, |ui| {
                        for model in speech::MODELS {
                            let size = model.detail.split('·').next().unwrap_or("").trim();
                            let installed = self.status.installed.contains(&model.id);
                            let suffix = if installed {
                                " · на устройстве"
                            } else {
                                ""
                            };
                            ui.selectable_value(
                                &mut self.choice,
                                model.id.to_owned(),
                                format!("{} · {size}{suffix}", model.name),
                            ).on_hover_text(format!("{}\n{}", model.detail, model.use_case));
                        }
                    });
            });
            ui.add_space(5.);
            if let Some(model) = speech::MODELS.iter().find(|m| m.id == self.choice) {
                let installed = self.status.installed.contains(&model.id);
                let active = installed && self.status.model == model.id;
                ui.label(model.use_case);
                ui.label(RichText::new(model.detail).size(14.).color(MUTED));
                if model.is_parakeet() {
                    ui.label(RichText::new("Parakeet использует Python. Для CPU нужен sherpa-onnx, для видеокарты — ONNX Runtime с DirectML.").size(13.).color(MUTED));
                    if ui.link("Открыть настройки устройств и дополнений").clicked() {
                        self.tab = Tab::Settings;
                    }
                }
                if let Phase::Downloading(percent) = self.status.phase {
                    ui.add_space(3.);
                    progress_meter(ui, "Скачивание модели", percent);
                } else {
                    let label = if active {
                        "Модель выбрана"
                    } else if installed {
                        "Выбрать модель"
                    } else {
                        "Скачать и выбрать"
                    };
                    let enabled = self.connected && self.status.phase == Phase::Idle && !active;
                    if primary_action(ui, enabled, label).clicked() {
                        self.send(Command::Model(self.choice.clone()));
                    }
                }
            }
        });
    }

    fn dropped_file(&mut self, ctx: &egui::Context) {
        let dropped = ctx.input(|input| match input.raw.dropped_files.as_slice() {
            [] => None,
            [file] => Some(file.path.clone().ok_or("Перетащите файл из Проводника.")),
            _ => Some(Err("Выберите один аудио- или видеофайл.")),
        });
        if let Some(result) = dropped {
            self.tab = Tab::File;
            if self.status.phase != Phase::Idle {
                self.picker_error = Some("Дождитесь завершения текущей операции.".into());
                return;
            }
            match result {
                Ok(path) => {
                    self.file = Some(path);
                    self.picker_error = None;
                }
                Err(message) => self.picker_error = Some(message.into()),
            }
        }
    }

    fn file_input(&mut self, ui: &mut egui::Ui) {
        let idle = self.connected && self.status.phase == Phase::Idle;
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Аудио или видео", 20.));
            ui.add_space(4.);
            let hover = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
            egui::Frame::new()
                .fill(if hover && idle { MINT } else { PAPER })
                .stroke(Stroke::new(1., BORDER))
                .corner_radius(8)
                .inner_margin(12)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    if let Some(path) = &self.file {
                        ui.add(
                            egui::Label::new(path.display().to_string())
                                .selectable(true)
                                .wrap(),
                        );
                    } else {
                        ui.label("Перетащите сюда запись или выберите файл на диске.");
                    }
                    let caption = if self.file.is_some() {
                        "Изменить файл…"
                    } else {
                        "Выбрать файл…"
                    };
                    if ui.add_enabled(idle, egui::Button::new(caption)).clicked() {
                        match file_picker::choose_media() {
                            Ok(Some(path)) => {
                                self.file = Some(path);
                                self.picker_error = None;
                            }
                            Ok(None) => {}
                            Err(error) => self.picker_error = Some(error),
                        }
                    }
                });
            if let Some(error) = &self.picker_error {
                ui.colored_label(Color32::from_rgb(120, 54, 28), error);
            }
            ui.add_space(5.);
            ui.add_enabled(
                idle,
                egui::Checkbox::new(&mut self.speakers, "Различать говорящих"),
            );
            if self.speakers {
                ui.label(
                    RichText::new(
                        "Разметка по голосам использует локальный Sherpa-ONNX и требует Python.",
                    )
                    .size(13.)
                    .color(MUTED),
                );
            }
            ui.add_space(4.);
            match self.status.phase {
                Phase::File(stage, percent) => {
                    ui.horizontal_wrapped(|ui| {
                        if percent == u8::MAX {
                            ui.spinner();
                        }
                        ui.label(if self.cancelling {
                            "Отмена…"
                        } else {
                            stage
                        });
                        if ui
                            .add_enabled(!self.cancelling, egui::Button::new("Отменить"))
                            .clicked()
                        {
                            self.cancelling = true;
                            self.send(Command::CancelFile);
                        }
                    });
                    if percent != u8::MAX {
                        progress_meter(ui, "Обработано", percent);
                    }
                }
                _ => {
                    let ready_model = self.choice == self.status.model
                        && self.status.installed.contains(&self.choice.as_str());
                    if primary_action(ui, idle && ready_model && self.file.is_some(), "Распознать файл").clicked()
                        && let Some(path) = self.file.clone()
                    {
                        self.picker_error = None;
                        self.export_result = None;
                        self.send(Command::File(path, self.speakers));
                    }
                    let hint = match self.status.phase {
                        Phase::Recording { .. } if self.status.dictation_mode == DictationMode::Hold => Some("Отпустите клавишу диктовки, чтобы завершить запись."),
                        Phase::Recording { .. } => Some("Завершите запись горячей клавишей."),
                        Phase::WaitingForModel => Some("Запись завершена, ждём модель."),
                        Phase::Processing => Some("Идёт распознавание диктовки."),
                        Phase::Idle if self.file.is_some() && !ready_model => {
                            Some("Скачайте или выберите модель выше.")
                        }
                        _ => None,
                    };
                    if let Some(hint) = hint {
                        ui.label(RichText::new(hint).size(13.).color(MUTED));
                    }
                }
            }
        });
    }

    fn file_transcript(&mut self, ui: &mut egui::Ui) {
        let Some(result) = &self.status.file_result else {
            return;
        };
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(title("Расшифровка", 20.));
                if ui.button("Скопировать текст").clicked() {
                    ui.ctx().copy_text(result.text.clone());
                }
                let mut chosen = None;
                ui.menu_button("Экспорт…", |ui| {
                    for (format, label) in [
                        (media::ExportFormat::Text, "Текст (.txt)"),
                        (media::ExportFormat::SubRip, "Субтитры SubRip (.srt)"),
                        (media::ExportFormat::WebVtt, "Субтитры WebVTT (.vtt)"),
                    ] {
                        if ui.button(label).clicked() {
                            chosen = Some(format);
                            ui.close();
                        }
                    }
                });
                if let Some(format) = chosen {
                    match file_picker::choose_export(&result.name, format) {
                        Ok(Some(path)) => self.export_result = Some(result.save(&path, format).map(|()| path)),
                        Ok(None) => {}
                        Err(error) => self.export_result = Some(Err(error)),
                    }
                }
            });
            ui.add(egui::Label::new(RichText::new(&result.name).size(14.).color(MUTED)).wrap());
            if let Some(outcome) = &self.export_result {
                match outcome {
                    Ok(path) => { ui.label(format!("Сохранено в {}", path.display())); }
                    Err(error) => { ui.colored_label(Color32::from_rgb(120, 54, 28), error); }
                }
            }
            ui.separator();
            ui.add(
                egui::Label::new(result.text.as_str())
                    .selectable(true)
                    .wrap(),
            );
        });
    }

    fn history(&mut self, ui: &mut egui::Ui) {
        use session::HistoryInsert;
        let page = self.status.history.clone();
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            let search = ui.add(egui::TextEdit::singleline(&mut self.history_filter.query)
                .hint_text("Поиск по словам в тексте или имени файла").desired_width(f32::INFINITY)
                .char_limit(300));
            let mut change = search.changed();
            ui.horizontal_wrapped(|ui| {
                change |= ui.checkbox(&mut self.history_filter.favorites, "Только избранное").changed();
                if !self.history_filter.query.is_empty() && ui.button("Очистить поиск").clicked() {
                    self.history_filter.query.clear();
                    change = true;
                }
                if self.history_filter == page.filter && !page.entries.is_empty() {
                    ui.weak(format!("Записей — {}", page.total));
                }
            });
            if change {
                self.confirm_removal = None;
                self.send(Command::HistoryPage(0, self.history_filter.clone()));
            }
            match &self.status.history_insert {
                HistoryInsert::Armed(_) => {
                    ui.separator();
                    ui.label(format!("Поставьте курсор в другом приложении и нажмите {}. Выбранная запись вставится один раз.", self.status.repeat_hotkey));
                    if ui.button("Отменить вставку").clicked() { self.send(Command::HistoryInsertion(None)); }
                }
                HistoryInsert::Inserting(_) => { ui.label("Вставляем выбранную запись…"); }
                HistoryInsert::Done => { ui.label(RichText::new("Запись из истории вставлена.").color(DEEP)); }
                HistoryInsert::Failed(e) => { ui.label(format!("Не удалось вставить запись. {e}")); }
                HistoryInsert::Idle => {}
            }
        });
        ui.add_space(6.);
        if self.history_filter != page.filter {
            if self.status.history_error.is_none() { ui.weak("Ищем записи…"); }
            return;
        }
        if page.entries.is_empty() {
            panel().show(ui, |ui| {
                ui.label(if !self.history_filter.query.trim().is_empty() { "По этим словам записей не найдено." }
                    else if self.history_filter.favorites { "Пока нет избранных записей." }
                    else { "После первой диктовки или расшифровки файла здесь появится текст." });
            });
            return;
        }
        for entry in &page.entries {
            panel().show(ui, |ui| {
                ui.set_min_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.strong(entry.file.as_deref().unwrap_or("Диктовка"));
                    ui.weak(&entry.time);
                    if entry.file.is_none() {
                        ui.weak(format!("· {} · Слов в записи — {}", duration_label(entry.audio_ms), entry.words));
                    }
                });
                let preview: String = entry.text.chars().take(300).collect();
                if preview.len() < entry.text.len() {
                    ui.add(egui::Label::new(format!("{preview}…")).wrap().selectable(true));
                    egui::CollapsingHeader::new("Продолжение").id_salt(entry.id).show(ui, |ui| {
                        ui.add(egui::Label::new(&entry.text[preview.len()..]).wrap().selectable(true));
                    });
                } else {
                    ui.add(egui::Label::new(&entry.text).wrap().selectable(true));
                }
                ui.horizontal_wrapped(|ui| {
                    let armed = self.status.history_insert == HistoryInsert::Armed(entry.id);
                    let can_insert = self.connected && self.status.repeat_registered && !armed
                        && !matches!(self.status.history_insert, HistoryInsert::Inserting(_));
                    if ui.add_enabled(can_insert, egui::Button::new(if armed { "Ожидает вставки" } else { "Вставить…" }))
                        .on_hover_text(format!("Вставить эту запись в другом приложении сочетанием {}.", self.status.repeat_hotkey))
                        .on_disabled_hover_text(if !self.status.repeat_registered {
                            "Назначьте сочетание повторной вставки в настройках."
                        } else { "Вставка уже подготовлена." }).clicked() {
                        self.send(Command::HistoryInsertion(Some(entry.id)));
                    }
                    if ui.button("Скопировать").clicked() { ui.ctx().copy_text(entry.text.clone()); }
                    if ui.button(if entry.favorite { "Убрать из избранного" } else { "В избранное" }).clicked() {
                        self.send(Command::FavoriteEntry(entry.id, !entry.favorite));
                    }
                    if self.confirm_removal == Some(entry.id) {
                        ui.label("Удалить эту запись?");
                        if ui.button("Да, удалить").clicked() {
                            self.send(Command::RemoveEntry(entry.id));
                            self.confirm_removal = None;
                        }
                        if ui.button("Отмена").clicked() { self.confirm_removal = None; }
                    } else if ui.button("Удалить").clicked() {
                        self.confirm_removal = Some(entry.id);
                    }
                });
            });
            ui.add_space(6.);
        }
        let pages = page.total.div_ceil(history::PAGE_SIZE);
        if pages > 1 {
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(page.number > 0, egui::Button::new("Назад")).clicked() {
                    self.send(Command::HistoryPage(page.number - 1, self.history_filter.clone()));
                }
                ui.label(format!("{} из {pages}", page.number + 1));
                if ui.add_enabled(page.number + 1 < pages, egui::Button::new("Далее")).clicked() {
                    self.send(Command::HistoryPage(page.number + 1, self.history_filter.clone()));
                }
            });
        }
    }

    fn statistics(&self, ui: &mut egui::Ui) {
        let stats = &self.status.history.stats;
        let step = history::WORDS_PER_LEVEL;
        let progress = stats.words % step;
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(title(format!("Уровень {}", stats.words / step + 1), 24.));
                ui.label(format!("Баллы · {}", stats.words));
            });
            ui.add_space(4.);
            let (track, _) = ui.allocate_exact_size(Vec2::new(ui.available_width(), 8.), egui::Sense::hover());
            ui.painter().rect_filled(track, 4., BORDER);
            if progress > 0 {
                let fill = egui::Rect::from_min_size(track.min, Vec2::new(track.width() * progress as f32 / step as f32, track.height()));
                ui.painter().rect_filled(fill, 4., DEEP);
            }
            ui.add_space(4.);
            ui.label(format!("{progress} из {step} до следующего уровня. Каждое продиктованное слово приносит один балл."));
        });
        ui.add_space(8.);
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            egui::Grid::new("dictation-totals").spacing([24., 9.]).show(ui, |ui| {
                for (label, value) in [
                    ("Успешных диктовок", stats.dictations.to_string()),
                    ("Продиктовано слов", stats.words.to_string()),
                    ("Время диктовки", duration_label(stats.audio_ms)),
                    ("Сэкономлено примерно", duration_label(stats.saved_ms)),
                ] { ui.label(label); ui.strong(value); ui.end_row(); }
            });
            ui.add_space(8.);
            ui.label("Экономия — разница между набором со скоростью 40 слов в минуту и длительностью каждой диктовки. Удаление текста из истории сохраняет накопленные баллы.");
        });
    }

    fn transcript(&self, ui: &mut egui::Ui) {
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label(title("Последняя диктовка", 20.));
                if !self.status.transcript.is_empty() && ui.button("Скопировать").clicked() {
                    ui.ctx().copy_text(self.status.transcript.clone());
                }
            });
            ui.add_space(4.);
            if self.status.transcript.is_empty() {
                let hint = if self.status.dictation_cleared { "Голосовая команда удалила весь текст текущей диктовки." }
                    else { "Здесь появится текст первой записи." };
                ui.label(RichText::new(hint).color(MUTED));
            } else {
                ui.add(
                    egui::Label::new(&self.status.transcript)
                        .selectable(true)
                        .wrap(),
                );
                if self.status.inserted {
                    ui.label(
                        RichText::new("Отправлено в активное поле")
                            .size(13.)
                            .color(MUTED),
                    );
                }
            }
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(status) = self.updates.try_recv() {
            if !self.connected {
                self.choice = status.model.clone();
            }
            self.connected = true;
            if !matches!(status.phase, Phase::File(_, _)) {
                self.cancelling = false;
            }
            self.status = status;
        }
        self.dropped_file(ctx);
        self.dependency_check.poll();
        self.updater.poll(ctx);
        if matches!(
            self.status.phase,
            Phase::Preloading
                | Phase::Recording { .. }
                | Phase::WaitingForModel
                | Phase::Processing
                | Phase::File(_, _)
        ) {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let content_margin = if ctx.available_rect().width() < 670. { 14 } else { 26 };
        self.navigation(ctx);
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(PAPER)
                    .inner_margin(Margin::symmetric(content_margin, 16)),
            )
            .show(ctx, |ui| {
                let engine = speech::acceleration_status(&self.status.model, &self.status.device);
                self.header(ui, &engine);
                if self.updater.offered() && self.tab != Tab::Settings && ui.link("Доступно обновление · открыть настройки").clicked() {
                    self.tab = Tab::Settings;
                }
                ui.add_space(5.);
                ui.separator();
                egui::ScrollArea::vertical()
                    .id_salt(self.tab)
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add_space(8.);
                        if self.tab == Tab::Dictation {
                            self.shortcut(ui);
                        }
                        if let Some(e) = &self.status.error {
                            ui.add_space(4.);
                            egui::Frame::new()
                                .fill(Color32::from_rgb(253, 234, 222))
                                .corner_radius(8)
                                .inner_margin(10)
                                .show(ui, |ui| {
                                    ui.label(
                                        RichText::new(e).color(Color32::from_rgb(120, 54, 28)),
                                    );
                                });
                        }
                        ui.add_space(8.);
                        if let Some(reason) = &self.status.history_error {
                            ui.label(format!("Ошибка локальной истории. {reason}"));
                        }
                        if matches!(self.tab, Tab::File | Tab::Dictation) {
                            self.models(ui);
                            ui.add_space(8.);
                        }
                        match self.tab {
                            Tab::History => self.history(ui),
                            Tab::Statistics => self.statistics(ui),
                            Tab::Dictation => self.transcript(ui),
                            Tab::File => {
                                self.file_input(ui);
                                ui.add_space(8.);
                                self.file_transcript(ui);
                            }
                            Tab::Vocabulary if self.connected => {
                                if let Some(config) = self.profile_editor.show(ui, &self.status.profiles, self.status.last_executable.as_deref()) {
                                    self.send(Command::Profiles(config));
                                }
                            }
                            Tab::Vocabulary => {
                                ui.spinner();
                            }
                            Tab::Settings => {
                                self.updater.show(ui, self.connected && self.status.phase == Phase::Idle);
                                ui.add_space(8.);
                                self.dictation_settings(ui);
                                ui.add_space(8.);
                                self.microphone_settings(ui);
                                ui.add_space(8.);
                                if let Some(command) = settings(
                                    ui,
                                    &mut self.dependency_check,
                                    &engine,
                                    &self.status,
                                    self.connected,
                                ) {
                                    self.send(command);
                                }
                            }
                        }
                        ui.add_space(12.);
                    });
            });
        if let Some(editor) = &mut self.edit
            && (!self.status.phase.can_assign_shortcuts() || editor.show(ctx, &self.commands))
        {
            self.edit = None;
        }
    }
}

fn duration_label(milliseconds: u64) -> String {
    let seconds = milliseconds / 1000;
    if seconds >= 3600 {
        format!("{} ч {} мин", seconds / 3600, seconds / 60 % 60)
    } else if seconds >= 60 {
        format!("{} мин {} с", seconds / 60, seconds % 60)
    } else {
        format!("{seconds} с")
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.edit.take();
        let _ = self.commands.send(Command::Quit);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
