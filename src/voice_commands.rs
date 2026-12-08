use crate::vocabulary::{Entry, Matcher};

const NEW_LINE: &str = "новая строка";
const NEW_PARAGRAPH: &str = "новый абзац";
const REMOVE_SENTENCE: &str = "удали последнее предложение";

fn punctuation(ch: char) -> bool {
    matches!(ch, '.' | '?' | '!' | '…')
}

fn closing_quote(ch: char) -> bool {
    matches!(ch, '»' | '”' | '’' | '"' | ')' | ']')
}

fn remove_sentence(text: &mut String) {
    let body = text
        .trim_end()
        .trim_end_matches(|ch| punctuation(ch) || closing_quote(ch));
    for (i, ch) in body.char_indices().rev() {
        if ch == '\n' {
            text.truncate(i + 1);
            return;
        }
        if punctuation(ch) {
            let rest = &body[i + ch.len_utf8()..];
            let after_quote = rest.trim_start_matches(closing_quote);
            if after_quote.starts_with(char::is_whitespace) {
                text.truncate(i + ch.len_utf8() + rest.len() - after_quote.len());
                return;
            }
        }
    }
    text.clear();
}

fn append_words(text: &mut String, words: &str, vocabulary: &Matcher<'_>) {
    let words = words.trim();
    if words.is_empty() {
        return;
    }
    if !text.is_empty()
        && !text.ends_with(char::is_whitespace)
        && !words
            .starts_with(|ch| punctuation(ch) || closing_quote(ch) || matches!(ch, ',' | ';' | ':'))
    {
        text.push(' ');
    }
    text.push_str(&vocabulary.replace(words));
}

/// Parse commands in the original ASR text. Applying the vocabulary only to the
/// intervening words prevents dictionary entries from creating accidental commands.
pub(super) fn apply(text: &str, vocabulary: &Matcher<'_>) -> String {
    let names = [NEW_LINE, NEW_PARAGRAPH, REMOVE_SENTENCE].map(|name| Entry {
        written: name.to_owned(),
        pronunciations: Vec::new(),
    });
    let commands = Matcher::new(&names);
    let mut output = String::new();
    let mut start = 0;
    commands.visit_matches(text, |span, command| {
        let words = text[start..span.start].trim_end().trim_end_matches(',');
        append_words(&mut output, words, vocabulary);
        match command {
            NEW_LINE => output.push('\n'),
            NEW_PARAGRAPH => output.push_str("\n\n"),
            REMOVE_SENTENCE => remove_sentence(&mut output),
            _ => unreachable!(),
        }
        // Recognition engines may add punctuation after the spoken command.
        let rest = &text[span.end..];
        start = text.len()
            - rest
                .trim_start_matches(|ch: char| {
                    ch.is_whitespace() || punctuation(ch) || matches!(ch, ',' | ';' | ':')
                })
                .len();
    });
    append_words(&mut output, &text[start..], vocabulary);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_edit_only_the_current_text_in_order() {
        let vocabulary = Matcher::new(&[]);
        assert_eq!(
            apply(
                "Привет, новая строка. План. Ошибка! Удали последнее предложение. Новый абзац, конец.",
                &vocabulary
            ),
            "Привет\nПлан.\n\nконец."
        );
        assert_eq!(
            apply(
                "Удали последнее предложение. Новая строка. Новая строка.",
                &vocabulary
            ),
            "\n\n"
        );
        assert_eq!(
            apply("Цена 2.5 рубля. Удали последнее предложение.", &vocabulary),
            ""
        );
        assert_eq!(
            apply(
                "Первое. «Второе!» Удали последнее предложение. Третье.",
                &vocabulary
            ),
            "Первое. Третье."
        );
        assert_eq!(
            apply(
                "Первое. Новая строка. Второе. Удали последнее предложение. Далее.",
                &vocabulary
            ),
            "Первое.\nДалее."
        );
    }

    #[test]
    fn dictionary_cannot_generate_commands_or_remove_requested_breaks() {
        let words = [
            Entry {
                written: "новая строка".into(),
                pronunciations: vec!["перенос".into()],
            },
            Entry {
                written: "OpenAI".into(),
                pronunciations: vec!["опен эй ай".into()],
            },
        ];
        let matcher = Matcher::new(&words);
        assert_eq!(
            apply("перенос, новый абзац опен эй ай", &matcher),
            "новая строка\n\nOpenAI"
        );
        assert_eq!(apply("опен новая строка эй ай", &matcher), "опен\nэй ай");
        assert_eq!(apply("новая строками", &matcher), "новая строками");
    }
}
