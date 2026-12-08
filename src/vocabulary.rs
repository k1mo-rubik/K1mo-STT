use std::collections::{HashMap, HashSet};
use std::ops::Range;

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::MUTED;

const MAX_TERMS: usize = 256;
const MAX_TERM_LENGTH: usize = 160;
const MAX_TEXT_LENGTH: usize = 16_384;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "StoredEntry")]
pub struct Entry {
    pub written: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pronunciations: Vec<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum StoredEntry {
    Legacy(String),
    Current {
        written: String,
        #[serde(default)]
        pronunciations: Vec<String>,
    },
}

impl From<StoredEntry> for Entry {
    fn from(stored: StoredEntry) -> Self {
        match stored {
            StoredEntry::Legacy(written) => Self {
                written,
                pronunciations: Vec::new(),
            },
            StoredEntry::Current {
                written,
                pronunciations,
            } => Self {
                written,
                pronunciations,
            },
        }
    }
}

struct Token {
    span: Range<usize>,
    key: String,
}

fn tokens(text: &str) -> Vec<Token> {
    let mut chars = text.char_indices().peekable();
    let mut result = Vec::new();
    while let Some((start, ch)) = chars.next() {
        let space = ch.is_whitespace();
        if space || unicode_ident::is_xid_continue(ch) {
            while chars
                .next_if(|&(_, next)| {
                    if space {
                        next.is_whitespace()
                    } else {
                        unicode_ident::is_xid_continue(next)
                    }
                })
                .is_some()
            {}
        }
        let end = chars.peek().map_or(text.len(), |&(pos, _)| pos);
        result.push(Token {
            span: start..end,
            key: if space {
                " ".into()
            } else {
                text[start..end].to_lowercase()
            },
        });
    }
    result
}

fn key(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

struct Pattern<'a> {
    remaining: Vec<String>,
    written: &'a str,
}

pub struct Matcher<'a> {
    by_first: HashMap<String, Vec<Pattern<'a>>>,
}

impl<'a> Matcher<'a> {
    pub fn new(entries: &'a [Entry]) -> Self {
        let mut by_first = HashMap::<_, Vec<_>>::new();
        for entry in entries {
            for form in std::iter::once(&entry.written).chain(&entry.pronunciations) {
                let mut words = tokens(form.trim()).into_iter().map(|t| t.key);
                if let Some(first) = words.next() {
                    by_first.entry(first).or_default().push(Pattern {
                        remaining: words.collect(),
                        written: entry.written.as_str(),
                    });
                }
            }
        }
        for forms in by_first.values_mut() {
            forms.sort_by_key(|form| std::cmp::Reverse(form.remaining.len()));
        }
        Self { by_first }
    }

    pub fn visit_matches(&self, text: &str, mut visit: impl FnMut(Range<usize>, &'a str)) {
        if self.by_first.is_empty() {
            return;
        }
        let words = tokens(text);
        let mut i = 0;
        while i < words.len() {
            let token = &words[i];
            let first = token.span.start;
            let candidates = self.by_first.get(&token.key);
            let mut next = i + 1;
            if let Some(candidates) = candidates
                && !text[..first].ends_with(unicode_ident::is_xid_continue)
            {
                for form in candidates {
                    let after = i + 1 + form.remaining.len();
                    let Some(rest) = words.get(i + 1..after) else {
                        continue;
                    };
                    if !rest.iter().map(|t| &t.key).eq(&form.remaining) {
                        continue;
                    }
                    let end = words[after - 1].span.end;
                    if text[end..].starts_with(unicode_ident::is_xid_continue) {
                        continue;
                    }
                    visit(first..end, form.written);
                    next = after;
                    break;
                }
            }
            i = next;
        }
    }

    pub fn visit_changes(&self, text: &str, mut visit: impl FnMut(Range<usize>, &'a str)) {
        self.visit_matches(text, |span, written| {
            if &text[span.clone()] != written {
                visit(span, written);
            }
        });
    }

    pub fn replace(&self, text: &str) -> String {
        let mut output = String::new();
        let mut from = 0;
        self.visit_changes(text, |span, written| {
            output.push_str(&text[from..span.start]);
            output.push_str(written);
            from = span.end;
        });
        output.push_str(&text[from..]);
        output
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Draft {
    written: String,
    forms: String,
}

fn drafts(entries: &[Entry]) -> Vec<Draft> {
    entries
        .iter()
        .map(|e| Draft {
            written: e.written.clone(),
            forms: e.pronunciations.join("\n"),
        })
        .collect()
}

fn normalize(rows: &[Draft]) -> Result<Vec<Entry>, String> {
    let mut entries = Vec::new();
    let mut all_forms = HashSet::new();
    let mut size = 0;
    for (index, row) in rows.iter().enumerate() {
        let written = row.written.trim();
        if written.is_empty() && row.forms.trim().is_empty() {
            continue;
        }
        let number = index + 1;
        if written.is_empty() {
            return Err(format!("Укажите правильное написание для записи {number}."));
        }
        size += row.written.chars().count() + row.forms.chars().count();
        if size > MAX_TEXT_LENGTH {
            return Err("Сократите словарь до 16 384 символов.".into());
        }
        if entries.len() == MAX_TERMS {
            return Err(format!("Словарь вмещает до {MAX_TERMS} терминов."));
        }
        let mut local = HashSet::new();
        let mut pronunciations = Vec::new();
        for (i, form) in std::iter::once(written)
            .chain(row.forms.lines().map(str::trim))
            .enumerate()
        {
            if form.is_empty() {
                continue;
            }
            if form.chars().count() > MAX_TERM_LENGTH || form.contains(['\0', '\r', '\n']) {
                return Err(format!(
                    "Запись {number}: допустимо до {MAX_TERM_LENGTH} символов в каждом написании или варианте, без переносов строки и нулевого символа."
                ));
            }
            let normalized = key(form);
            if !local.insert(normalized.clone()) {
                continue;
            }
            if !all_forms.insert(normalized) {
                return Err(format!(
                    "«{form}» уже встречается в другой записи. Оставьте у этого варианта одно написание."
                ));
            }
            if i != 0 {
                pronunciations.push(form.to_owned());
            }
        }
        entries.push(Entry {
            written: written.to_owned(),
            pronunciations,
        });
    }
    Ok(entries)
}

#[derive(Default)]
pub struct VocabularyEditor {
    rows: Vec<Draft>,
}

impl VocabularyEditor {
    pub fn new(entries: &[Entry]) -> Self {
        Self {
            rows: drafts(entries),
        }
    }

    pub fn entries(&self) -> Result<Vec<Entry>, String> {
        normalize(&self.rows)
    }

    pub fn show(&mut self, ui: &mut egui::Ui) {
        let hint = "Укажите, как писать термин и как он может прозвучать. Каждый вариант произношения вводите с новой строки.";
        ui.label(egui::RichText::new(hint).color(MUTED));
        let mut removed = None;
        let mut moved = None;
        let count = self.rows.len();
        egui::ScrollArea::vertical()
            .id_salt("vocabulary-scroll")
            .max_height(360.)
            .show(ui, |ui| {
                for (i, row) in self.rows.iter_mut().enumerate() {
                    ui.push_id(i, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label("Правильное написание");
                            if ui
                                .add_enabled(i > 0, egui::Button::new("↑").small())
                                .on_hover_text("Поднять приоритет термина")
                                .clicked()
                            {
                                moved = Some((i, i - 1));
                            }
                            if ui
                                .add_enabled(i + 1 < count, egui::Button::new("↓").small())
                                .on_hover_text("Опустить приоритет термина")
                                .clicked()
                            {
                                moved = Some((i, i + 1));
                            }
                            if ui.small_button("Удалить").clicked() {
                                removed = Some(i);
                            }
                        });
                        ui.add(
                            egui::TextEdit::singleline(&mut row.written)
                                .desired_width(f32::INFINITY)
                                .hint_text("PostgreSQL"),
                        );
                        ui.label("Варианты произношения");
                        ui.add(
                            egui::TextEdit::multiline(&mut row.forms)
                                .desired_rows(2)
                                .desired_width(f32::INFINITY)
                                .hint_text("постгрес\nпостгрес кью эл"),
                        );
                        ui.separator();
                    });
                }
            });
        if let Some(i) = removed {
            self.rows.remove(i);
        } else if let Some((from, to)) = moved {
            self.rows.swap(from, to);
        }
        let can_add = self.rows.len() < MAX_TERMS;
        if ui
            .add_enabled(can_add, egui::Button::new("Добавить термин"))
            .clicked()
        {
            self.rows.push(Draft::default());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(written: &str, forms: &str) -> Draft {
        Draft {
            written: written.into(),
            forms: forms.into(),
        }
    }

    #[test]
    fn legacy_strings_and_structured_entries_round_trip_together() {
        let entries: Vec<Entry> = serde_json::from_str(
            r#"["C++ | .NET", {"written":"OpenAI", "pronunciations":["опен эй ай"]}]"#,
        )
        .unwrap();
        assert_eq!(entries[0].written, "C++ | .NET");
        assert!(entries[0].pronunciations.is_empty());
        let saved = serde_json::to_string(&entries).unwrap();
        assert_eq!(serde_json::from_str::<Vec<Entry>>(&saved).unwrap(), entries);
        assert_eq!(normalize(&drafts(&entries)).unwrap(), entries);
    }

    #[test]
    fn validation_rejects_ambiguous_forms_and_ignores_repeated_spellings() {
        let first = draft("PostgreSQL", "постгрес\n ПОСТГРЕС \n");
        assert_eq!(
            normalize(std::slice::from_ref(&first)).unwrap()[0].pronunciations,
            ["постгрес"]
        );
        assert!(normalize(&[first, draft("постгрес", "")]).is_err());
        assert!(normalize(&[draft("", "опен")]).is_err());
    }

    #[test]
    fn longest_whole_phrase_wins_without_touching_unrelated_text() {
        let entries = normalize(&[
            draft("Git", "гит"),
            draft("GitHub", "гит хаб"),
            draft("C++", "си плюс плюс"),
        ])
        .unwrap();
        let text = "ГИТ   ХАБ, гитара и гит. Си Плюс плюс! github, Гит хабовый.";
        assert_eq!(
            Matcher::new(&entries).replace(text),
            "GitHub, гитара и Git. C++! GitHub, Git хабовый."
        );
        assert_eq!(
            Matcher::new(&entries).replace("агит, гит7, гит_хаб, гит\u{301}"),
            "агит, гит7, гит_хаб, гит\u{301}"
        );
    }

    #[test]
    fn punctuation_in_terms_is_literal_and_output_is_never_scanned_again() {
        let entries = normalize(&[
            draft(".NET", "дот нет"),
            draft("C++", "си"),
            draft("NET", "нет"),
        ])
        .unwrap();
        let matcher = Matcher::new(&entries);
        assert_eq!(
            matcher.replace("«Дот нет», .net, сИ, c++, c++17."),
            "«.NET», .NET, C++, C++, c++17."
        );
        assert_eq!(
            Matcher::new(&[]).replace("  Без\nправок! "),
            "  Без\nправок! "
        );
    }
}
