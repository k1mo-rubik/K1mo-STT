use crate::vocabulary::{Entry, VocabularyEditor};
use crate::{MUTED, panel, primary_action, title};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    #[serde(default)]
    pub name: String,
    pub executable: String,
    #[serde(default)]
    pub voice_commands: bool,
    #[serde(default)]
    pub vocabulary: Vec<Entry>,
}

impl Profile {
    pub fn label(&self) -> &str {
        if self.name.trim().is_empty() {
            self.executable.trim()
        } else {
            self.name.trim()
        }
    }
}

fn executable_name(value: &str) -> &str {
    value
        .trim()
        .trim_matches('"')
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
}

pub fn select<'a>(profiles: &'a [Profile], executable: Option<&str>) -> Option<&'a Profile> {
    let target = executable_name(executable?).to_lowercase();
    profiles
        .iter()
        .find(|p| !target.is_empty() && executable_name(&p.executable).to_lowercase() == target)
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct Configuration {
    pub global_vocabulary: Vec<Entry>,
    pub global_commands: bool,
    pub applications: Vec<Profile>,
}

pub struct DictationProfile {
    pub label: String,
    pub vocabulary: std::sync::Arc<[Entry]>,
    pub voice_commands: bool,
}

impl Configuration {
    pub fn for_window(&self, executable: Option<&str>) -> DictationProfile {
        let (name, vocabulary, voice_commands) = match select(&self.applications, executable) {
            Some(profile) => (profile.label(), &profile.vocabulary, profile.voice_commands),
            None => (
                "Общий профиль",
                &self.global_vocabulary,
                self.global_commands,
            ),
        };
        let label = match executable {
            Some(exe) if !name.eq_ignore_ascii_case(exe) => format!("{name} · {exe}"),
            _ => name.to_owned(),
        };
        DictationProfile {
            label,
            vocabulary: std::sync::Arc::from(vocabulary.as_slice()),
            voice_commands,
        }
    }

    pub fn validated(mut self) -> Result<Self, String> {
        let mut used = HashSet::new();
        for profile in &mut self.applications {
            let exe = executable_name(&profile.executable);
            if exe.len() <= 4
                || !exe.to_ascii_lowercase().ends_with(".exe")
                || exe.contains(['*', '?', '"', '<', '>', '|', ':'])
                || exe.chars().any(char::is_control)
            {
                return Err(
                    "Укажите имя файла приложения с расширением .exe, например Code.exe.".into(),
                );
            }
            if !used.insert(exe.to_lowercase()) {
                return Err(format!(
                    "Для {exe} уже есть профиль. У каждого приложения должен быть один профиль."
                ));
            }
            profile.executable = exe.to_owned();
            profile.name = profile.name.trim().to_owned();
        }
        Ok(self)
    }
}

struct Form {
    profile: Profile,
    words: VocabularyEditor,
}

impl Form {
    fn new(profile: Profile) -> Self {
        Self {
            words: VocabularyEditor::new(&profile.vocabulary),
            profile,
        }
    }

    fn value(&self) -> Result<Profile, String> {
        let mut p = self.profile.clone();
        p.vocabulary = self.words.entries()?;
        Ok(p)
    }
}

#[derive(Default)]
pub struct Editor {
    saved: Option<Configuration>,
    forms: Vec<Form>,
    selected: usize,
}

impl Editor {
    fn load(&mut self, config: &Configuration) {
        self.forms = std::iter::once(Profile {
            voice_commands: config.global_commands,
            vocabulary: config.global_vocabulary.clone(),
            ..Default::default()
        })
        .chain(config.applications.iter().cloned())
        .map(Form::new)
        .collect();
        self.selected = self.selected.min(self.forms.len() - 1);
    }

    fn value(&self) -> Result<Configuration, String> {
        let global = self.forms[0].value()?;
        let applications = self.forms[1..]
            .iter()
            .map(Form::value)
            .collect::<Result<Vec<_>, _>>()?;
        Configuration {
            global_vocabulary: global.vocabulary,
            global_commands: global.voice_commands,
            applications,
        }
        .validated()
    }

    fn label(&self, i: usize) -> &str {
        if i == 0 {
            "Общий профиль"
        } else if self.forms[i].profile.label().is_empty() {
            "Новое приложение"
        } else {
            self.forms[i].profile.label()
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        saved: &Configuration,
        last_executable: Option<&str>,
    ) -> Option<Configuration> {
        if self.saved.as_ref() != Some(saved) {
            let clean = self.forms.is_empty()
                || self
                    .value()
                    .is_ok_and(|v| self.saved.as_ref() == Some(&v) || &v == saved);
            if clean {
                self.load(saved);
            }
            self.saved = Some(saved.clone());
        }
        let mut submitted = None;
        panel().show(ui, |ui| {
            ui.set_min_width(ui.available_width());
            ui.label(title("Профили диктовки", 20.));
            ui.horizontal_wrapped(|ui| {
                egui::ComboBox::from_id_salt("dictation-profile").selected_text(self.label(self.selected)).show_ui(ui, |ui| {
                    for i in 0..self.forms.len() {
                        let label = self.label(i).to_owned();
                        ui.selectable_value(&mut self.selected, i, label);
                    }
                });
                if ui.button("Добавить профиль").clicked() {
                    let executable = last_executable.filter(|exe| !self.forms[1..].iter().any(|f| f.profile.executable.eq_ignore_ascii_case(exe)));
                    self.forms.push(Form::new(Profile { executable: executable.unwrap_or_default().into(), ..Default::default() }));
                    self.selected = self.forms.len() - 1;
                }
                if self.selected != 0 && ui.button("Удалить профиль").clicked() {
                    self.forms.remove(self.selected);
                    self.selected = 0;
                }
            });
            let form = &mut self.forms[self.selected];
            if self.selected == 0 {
                ui.label(egui::RichText::new("Используется для приложений без своего профиля. Его словарь также применяется к файлам.").color(MUTED));
            } else {
                ui.label("Название профиля");
                ui.add(egui::TextEdit::singleline(&mut form.profile.name).hint_text("Редактор кода"));
                ui.label("Файл приложения");
                ui.add(egui::TextEdit::singleline(&mut form.profile.executable).hint_text("Code.exe"));
            }
            ui.checkbox(&mut form.profile.voice_commands, "Голосовые команды");
            if form.profile.voice_commands {
                ui.label(egui::RichText::new("«Новая строка», «новый абзац» и «удали последнее предложение» редактируют текущую диктовку.").color(MUTED));
            }
            ui.separator();
            ui.label(title("Личный словарь", 20.));
            ui.push_id(self.selected, |ui| form.words.show(ui));
            let value = self.value();
            if let Err(e) = &value { ui.colored_label(egui::Color32::from_rgb(120,54,28), e); }
            let changed = value.as_ref().ok() != Some(saved);
            ui.horizontal_wrapped(|ui| {
                if primary_action(ui, changed && value.is_ok(), "Сохранить").clicked() {
                    submitted = value.ok();
                }
                if ui.add_enabled(changed, egui::Button::new("Сбросить правки")).clicked() {
                    self.load(saved);
                }
                if changed { ui.label(egui::RichText::new("Есть несохранённые изменения").color(MUTED)); }
            });
        });
        submitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_matches_only_the_executable_basename_and_ignores_case() {
        let config = Configuration {
            applications: vec![Profile {
                executable: r#" "C:\Programs\Редактор.EXE" "#.into(),
                name: " Код ".into(),
                voice_commands: true,
                vocabulary: vec![],
            }],
            ..Default::default()
        }
        .validated()
        .unwrap();
        assert_eq!(config.applications[0].executable, "Редактор.EXE");
        assert_eq!(
            select(&config.applications, Some(r"D:\Другой\РЕДАКТОР.exe"))
                .unwrap()
                .label(),
            "Код"
        );
        assert!(select(&config.applications, Some("my-редактор.exe")).is_none());
        assert!(select(&config.applications, None).is_none());
    }

    #[test]
    fn ambiguous_profiles_and_wildcards_are_rejected() {
        let profile = |s: &str| Profile {
            executable: s.into(),
            ..Default::default()
        };
        for forms in [
            vec![profile("code.exe"), profile("CODE.EXE")],
            vec![profile("*.exe")],
            vec![profile("code")],
        ] {
            assert!(
                Configuration {
                    applications: forms,
                    ..Default::default()
                }
                .validated()
                .is_err()
            );
        }
    }

    #[test]
    fn recording_keeps_its_own_dictionary_and_commands_after_edits() {
        let terms = |name: &str| {
            vec![Entry {
                written: name.into(),
                pronunciations: Vec::new(),
            }]
        };
        let mut config = Configuration {
            global_vocabulary: terms("Общее"),
            global_commands: false,
            applications: vec![Profile {
                name: "Код".into(),
                executable: "code.exe".into(),
                vocabulary: terms("Rust"),
                voice_commands: true,
            }],
        };
        let captured = config.for_window(Some("Code.exe"));
        config.applications[0].vocabulary.clear();
        config.applications[0].voice_commands = false;
        assert_eq!(captured.label, "Код · Code.exe");
        assert!(captured.voice_commands);
        assert_eq!(&*captured.vocabulary, terms("Rust").as_slice());
        let other = config.for_window(Some("editor.exe"));
        assert_eq!(other.label, "Общий профиль · editor.exe");
        assert!(!other.voice_commands);
        assert_eq!(&*other.vocabulary, terms("Общее").as_slice());
    }
}
