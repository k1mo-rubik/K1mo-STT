use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::dependencies::{ffmpeg_executable, python_executable};
use crate::speech::{self, Segment};
use serde::Deserialize;

const RATE: u64 = 16_000;
const CANCELLED: &str = "Транскрибация отменена.";
const INDETERMINATE: u8 = u8::MAX;

pub struct Transcript {
    pub name: String,
    pub text: String,
    pub warning: Option<String>,
    cues: Vec<Cue>,
}

struct Cue {
    segment: Segment,
    speaker: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Text,
    SubRip,
    WebVtt,
}

impl ExportFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Text => "txt",
            Self::SubRip => "srt",
            Self::WebVtt => "vtt",
        }
    }
}

impl Transcript {
    pub fn save(&self, path: &Path, format: ExportFormat) -> Result<(), String> {
        let directory = path.parent().filter(|dir| !dir.as_os_str().is_empty()).unwrap_or(Path::new("."));
        let save = || -> std::io::Result<()> {
            let mut temp = tempfile::NamedTempFile::new_in(directory)?;
            let mut writer = BufWriter::new(temp.as_file_mut());
            self.write_export(&mut writer, format)?;
            writer.flush()?;
            drop(writer);
            temp.persist(path)?;
            Ok(())
        };
        save().map_err(|error| format!("Не удалось сохранить файл «{}». {error}", path.display()))
    }

    fn write_export(&self, out: &mut impl Write, format: ExportFormat) -> std::io::Result<()> {
        if format == ExportFormat::WebVtt {
            writeln!(out, "WEBVTT\n")?;
        }
        for (index, cue) in self.cues.iter().enumerate() {
            let segment = &cue.segment;
            let separator = if format == ExportFormat::SubRip { ',' } else { '.' };
            let time = |ms: u64| format!("{}{separator}{:03}", timestamp(ms), ms % 1000);
            let start = time(segment.start_ms);
            let end = time(segment.end_ms);
            if format == ExportFormat::Text {
                write!(out, "[{start}–{end}] ")?;
                if let Some(speaker) = &cue.speaker {
                    write!(out, "{speaker}: ")?;
                }
                writeln!(out, "{}", segment.text)?;
                continue;
            }
            let newline = if format == ExportFormat::SubRip { "\r\n" } else { "\n" };
            if format == ExportFormat::SubRip {
                write!(out, "{}{newline}", index + 1)?;
            }
            write!(out, "{start} --> {end}{newline}")?;
            if let Some(speaker) = &cue.speaker {
                if format == ExportFormat::WebVtt {
                    write!(out, "<v {speaker}>")?;
                }
                write!(out, "{speaker}: ")?;
            }
            // A blank line closes a subtitle cue. WebVTT interprets entities,
            // while common SubRip decoders show the entity spelling verbatim.
            let lines = segment.text.lines().map(str::trim).filter(|s| !s.is_empty());
            for (index, line) in lines.enumerate() {
                if index > 0 {
                    write!(out, "{newline}")?;
                }
                if format == ExportFormat::WebVtt {
                    let escaped = line.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;");
                    write!(out, "{escaped}")?;
                } else {
                    write!(out, "{line}")?;
                }
            }
            if format == ExportFormat::WebVtt && cue.speaker.is_some() {
                write!(out, "</v>")?;
            }
            write!(out, "{newline}{newline}")?;
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct Turn {
    start_ms: u64,
    end_ms: u64,
    speaker: u32,
}

fn check_cancel(flag: &AtomicBool) -> Result<(), String> {
    if flag.load(Ordering::Relaxed) {
        Err(CANCELLED.into())
    } else {
        Ok(())
    }
}

// A GUI application must not open a console window or leave a long-running
// decoder behind when the user cancels. stderr goes to disk to avoid a full pipe.
fn run_tool(cmd: &mut Command, log: &Path, flag: &AtomicBool, name: &str) -> Result<(), String> {
    check_cancel(flag)?;
    let stderr = File::create(log).map_err(|e| e.to_string())?;
    let mut child = cmd.creation_flags(0x08000000)
        .stdin(Stdio::null()).stdout(Stdio::null()).stderr(stderr)
        .spawn().map_err(|e| match (name, e.kind()) {
            ("FFmpeg", std::io::ErrorKind::NotFound) =>
                "Для обработки файла поместите ffmpeg.exe рядом с k1mo-stt.exe или добавьте его в PATH.".to_owned(),
            _ => format!("Не удалось запустить {name}: {e}"),
        })?;
    loop {
        if flag.load(Ordering::Relaxed) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(CANCELLED.into());
        }
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => {
                let mut file = File::open(log).map_err(|e| e.to_string())?;
                let size = file.metadata().map_err(|e| e.to_string())?.len();
                file.seek(SeekFrom::Start(size.saturating_sub(1600)))
                    .map_err(|e| e.to_string())?;
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
                return Err(format!(
                    "{name} ({status}). {}",
                    String::from_utf8_lossy(&bytes).trim()
                ));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{name}: {e}"));
            }
        }
    }
}

fn speaker_turns(
    pcm: &Path,
    models: &Path,
    work: &Path,
    flag: &AtomicBool,
) -> Result<Vec<Turn>, String> {
    let json = work.join("turns.json");
    // Keep partial weight downloads on the cache volume so publishing is atomic.
    // The parent owns this directory and can remove it after cancelling Python.
    let staging = tempfile::tempdir_in(models).map_err(|e| e.to_string())?;
    let mut cmd = Command::new(python_executable()?);
    cmd.env("K1MO_DOWNLOAD_TEMP", staging.path())
        .args(["-X", "utf8", "-c", include_str!("diarize.py")])
        .arg(pcm)
        .arg(&json)
        .arg(models);
    run_tool(
        &mut cmd,
        &work.join("speakers.log"),
        flag,
        "Python / sherpa-onnx",
    )?;
    let file = File::open(json).map_err(|e| e.to_string())?;
    let mut turns: Vec<Turn> =
        serde_json::from_reader(file).map_err(|e| format!("Ошибка чтения меток спикеров: {e}"))?;
    turns.retain(|t| t.end_ms > t.start_ms && t.speaker > 0);
    turns.sort_by_key(|turn| turn.start_ms);
    if turns.is_empty() {
        return Err("Голоса разделить не удалось.".into());
    }
    Ok(turns)
}

// Prefer a low-energy 20 ms window near the end of each two-minute block.
// The remaining samples are reread, so cuts neither skip nor duplicate audio.
fn cut_at_pause(samples: &[f32]) -> usize {
    const WINDOW: usize = 320;
    let start = samples.len().saturating_sub(5 * RATE as usize);
    let quiet = samples[start..]
        .chunks_exact(WINDOW)
        .enumerate()
        .map(|(i, block)| (i, block.iter().map(|v| v * v).sum::<f32>()))
        .min_by(|a, b| a.1.total_cmp(&b.1));
    quiet.map_or(samples.len(), |(i, _)| start + i * WINDOW + WINDOW / 2)
}

fn recognize(
    pcm: &Path,
    models: &Path,
    model: &str,
    speakers: bool,
    options: &speech::RecognitionOptions,
    flag: &Arc<AtomicBool>,
    progress: &impl Fn(&'static str, u8),
) -> Result<Vec<Segment>, String> {
    let mut file = File::open(pcm).map_err(|e| e.to_string())?;
    let total = file.metadata().map_err(|e| e.to_string())?.len() / 2;
    if total == 0 {
        return Err("Аудиодорожка пуста.".into());
    }
    let mut offset: u64 = 0;
    let mut transcript = Vec::new();
    while offset < total {
        check_cancel(flag)?;
        progress("Распознавание речи", (offset * 100 / total) as u8);
        let count = (total - offset).min(120 * RATE) as usize;
        file.seek(SeekFrom::Start(offset * 2))
            .map_err(|e| e.to_string())?;
        let mut bytes = vec![0; count * 2];
        file.read_exact(&mut bytes).map_err(|e| e.to_string())?;
        let mut samples = bytes
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]) as f32 / 32768.0)
            .collect::<Vec<_>>();
        if offset + (count as u64) < total {
            samples.truncate(cut_at_pause(&samples));
        }
        let end = offset + samples.len() as u64;
        let offset_ms = offset * 1000 / RATE;
        let end_ms = end * 1000 / RATE;
        for mut segment in
            speech::segments(models, model, samples, speakers, Arc::clone(flag), options)?
        {
            if end_ms <= offset_ms {
                continue;
            }
            // Subtitle intervals must have positive duration, even when the
            // recognizer places a final token exactly on the audio boundary.
            segment.start_ms = (offset_ms + segment.start_ms).min(end_ms - 1);
            segment.end_ms = (offset_ms + segment.end_ms).clamp(segment.start_ms + 1, end_ms);
            transcript.push(segment);
        }
        offset = end;
    }
    check_cancel(flag)?;
    if transcript.is_empty() {
        return Err("Речь в файле не распознана.".into());
    }
    Ok(transcript)
}

fn timestamp(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

fn speaker_for(segment: &Segment, turns: &[Turn], first_turn: &mut usize) -> Option<u32> {
    while *first_turn < turns.len() && turns[*first_turn].end_ms <= segment.start_ms {
        *first_turn += 1;
    }
    let mut overlap = std::collections::BTreeMap::<u32, u64>::new();
    for turn in turns[*first_turn..]
        .iter()
        .take_while(|t| t.start_ms < segment.end_ms)
    {
        let duration = segment
            .end_ms
            .min(turn.end_ms)
            .saturating_sub(segment.start_ms.max(turn.start_ms));
        if duration > 0 {
            *overlap.entry(turn.speaker).or_default() += duration;
        }
    }
    overlap
        .into_iter()
        .max_by_key(|(_, duration)| *duration)
        .map(|(speaker, _)| speaker)
}

// A multiword pronunciation may straddle subtitle rows or recognition chunks.
// Merge only rows touched by that match, retaining their full time interval.
fn correct_rows(rows: &mut [Segment], matcher: &crate::vocabulary::Matcher<'_>) {
    let mut text = String::new();
    let mut starts = Vec::with_capacity(rows.len());
    for row in rows.iter() {
        if !starts.is_empty() {
            text.push('\n');
        }
        starts.push(text.len());
        text.push_str(&row.text);
    }
    let mut changes = Vec::new();
    matcher.visit_changes(&text, |span, written| changes.push((span, written)));
    // Apply backwards so the original offsets remain valid for preceding matches.
    for (span, written) in changes.into_iter().rev() {
        let first = starts.partition_point(|&pos| pos <= span.start) - 1;
        let last = starts.partition_point(|&pos| pos < span.end) - 1;
        let start = span.start - starts[first];
        let end = span.end - starts[last];
        if first == last {
            rows[first].text.replace_range(start..end, written);
        } else {
            let suffix = rows[last].text[end..].to_owned();
            rows[first].text.truncate(start);
            rows[first].text.push_str(written);
            rows[first].text.push_str(&suffix);
            rows[first].end_ms = rows[first].end_ms.max(rows[last].end_ms);
            for row in &mut rows[first + 1..=last] {
                row.text.clear();
            }
        }
    }
}

fn transcript_cues(
    mut segments: Vec<Segment>,
    turns: Option<&[Turn]>,
    entries: &[crate::vocabulary::Entry],
) -> Vec<Cue> {
    let mut first_turn = 0;
    let speakers: Vec<_> = segments
        .iter()
        .map(|s| turns.and_then(|t| speaker_for(s, t, &mut first_turn)))
        .collect();
    if !entries.is_empty() {
        let matcher = crate::vocabulary::Matcher::new(entries);
        let mut first = 0;
        while first < segments.len() {
            let mut end = first + 1;
            while end < segments.len()
                && speakers[first] == speakers[end]
                && (turns.is_none() || speakers[first].is_some())
                && segments[end]
                    .start_ms
                    .saturating_sub(segments[end - 1].end_ms)
                    <= 1000
            {
                end += 1;
            }
            correct_rows(&mut segments[first..end], &matcher);
            first = end;
        }
    }
    segments.into_iter().zip(speakers)
        .filter(|(segment, _)| !segment.text.trim().is_empty())
        .map(|(segment, speaker)| Cue {
            segment,
            speaker: turns.map(|_| match speaker {
                Some(id) => format!("Спикер {id}"),
                None => "Спикер не определён".into(),
            }),
        })
        .collect()
}

fn display_text(cues: &[Cue]) -> String {
    use std::fmt::Write;
    let mut text = String::new();
    for cue in cues {
        let segment = &cue.segment;
        if !text.is_empty() {
            text.push('\n');
        }
        let _ = write!(
            text,
            "[{}–{}] ",
            timestamp(segment.start_ms),
            timestamp(segment.end_ms)
        );
        if let Some(speaker) = &cue.speaker {
            let _ = write!(text, "{speaker}: ");
        }
        text.push_str(segment.text.trim());
    }
    text
}

pub fn transcribe(
    path: &Path,
    models: &Path,
    model: &str,
    speakers: bool,
    options: &speech::RecognitionOptions,
    flag: Arc<AtomicBool>,
    progress: impl Fn(&'static str, u8),
) -> Result<Transcript, String> {
    if !path.is_file() {
        return Err("Выбранный файл недоступен.".into());
    }
    let work =
        tempfile::tempdir().map_err(|e| format!("Не удалось создать временную папку: {e}"))?;
    let pcm = work.path().join("audio.pcm");
    progress("Извлечение аудиодорожки", INDETERMINATE);
    let mut cmd = Command::new(ffmpeg_executable()?);
    cmd.args([
        "-nostdin",
        "-hide_banner",
        "-loglevel",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "file,pipe",
        "-i",
    ])
    .arg(path)
    .args([
        "-map",
        "0:a:0",
        "-vn",
        "-sn",
        "-dn",
        "-ac",
        "1",
        "-ar",
        "16000",
        "-c:a",
        "pcm_s16le",
        "-f",
        "s16le",
    ])
    .arg(&pcm);
    run_tool(&mut cmd, &work.path().join("decode.log"), &flag, "FFmpeg")?;
    let segments = recognize(&pcm, models, model, speakers, options, &flag, &progress)?;
    let mut warning = None;
    let mut turns = None;
    if speakers {
        progress("Определение спикеров", INDETERMINATE);
        match speaker_turns(&pcm, models, work.path(), &flag) {
            Ok(found) => turns = Some(found),
            Err(e) => {
                warning = Some(format!(
                    "Текст готов. Разделение по спикерам не завершено. {e}"
                ))
            }
        }
    }
    check_cancel(&flag)?;
    let name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let cues = transcript_cues(segments, turns.as_deref(), &options.vocabulary);
    let text = display_text(&cues);
    check_cancel(&flag)?;
    Ok(Transcript { name, text, warning, cues })
}

#[cfg(test)]
mod vocabulary_tests {
    use super::*;
    use crate::vocabulary::Entry;

    fn rows() -> Vec<Segment> {
        ["Это опен", "эй ай и опен", "эй ай.", "Далее."]
            .into_iter()
            .enumerate()
            .map(|(i, text)| Segment {
                start_ms: i as u64 * 1000,
                end_ms: (i + 1) as u64 * 1000,
                text: text.into(),
            })
            .collect()
    }
    fn entries() -> [Entry; 1] {
        [Entry {
            written: "OpenAI".into(),
            pronunciations: vec!["опен эй ай".into()],
        }]
    }
    #[test]
    fn file_joins_only_rows_spanned_by_a_pronunciation_and_preserves_time() {
        assert_eq!(
            display_text(&transcript_cues(rows(), None, &entries())),
            "[00:00:00–00:00:03] Это OpenAI и OpenAI.\n[00:00:03–00:00:04] Далее."
        );
    }
    #[test]
    fn file_does_not_join_words_spoken_by_different_people() {
        let turns = [
            Turn {
                start_ms: 0,
                end_ms: 1000,
                speaker: 1,
            },
            Turn {
                start_ms: 1000,
                end_ms: 4000,
                speaker: 2,
            },
        ];
        assert_eq!(
            display_text(&transcript_cues(rows(), Some(&turns), &entries())),
            "[00:00:00–00:00:01] Спикер 1: Это опен\n[00:00:01–00:00:03] Спикер 2: эй ай и OpenAI.\n[00:00:03–00:00:04] Спикер 2: Далее."
        );
    }
}

#[cfg(test)]
mod export_tests {
    use super::*;

    fn transcript() -> Transcript {
        let segments = vec![
            Segment { start_ms: 3_599_987, end_ms: 3_600_023, text: "Ёж 🦔 <тег> & чай".into() },
            Segment { start_ms: 3_605_010, end_ms: 3_606_900, text: "Ещё\n\nодин голос".into() },
        ];
        let turns = [Turn { start_ms: 3_599_987, end_ms: 3_600_023, speaker: 2 }];
        let cues = transcript_cues(segments, Some(&turns), &[]);
        Transcript { name: "Запись.webm".into(), text: display_text(&cues), warning: None, cues }
    }

    #[test]
    fn export_writes_utf8_files_with_original_times_and_speaker_labels() {
        let dir = tempfile::tempdir().unwrap();
        let transcript = transcript();
        let cases = [
            (ExportFormat::Text, "[00:59:59.987–01:00:00.023] Спикер 2: Ёж 🦔 <тег> & чай\n[01:00:05.010–01:00:06.900] Спикер не определён: Ещё\n\nодин голос\n"),
            (ExportFormat::SubRip, "1\r\n00:59:59,987 --> 01:00:00,023\r\nСпикер 2: Ёж 🦔 <тег> & чай\r\n\r\n2\r\n01:00:05,010 --> 01:00:06,900\r\nСпикер не определён: Ещё\r\nодин голос\r\n\r\n"),
            (ExportFormat::WebVtt, "WEBVTT\n\n00:59:59.987 --> 01:00:00.023\n<v Спикер 2>Спикер 2: Ёж 🦔 &lt;тег&gt; &amp; чай</v>\n\n01:00:05.010 --> 01:00:06.900\n<v Спикер не определён>Спикер не определён: Ещё\nодин голос</v>\n\n"),
        ];
        for (format, expected) in cases {
            let path = dir.path().join("Голос 🦔").with_extension(format.extension());
            std::fs::write(&path, b"existing").unwrap();
            transcript.save(&path, format).unwrap();
            assert_eq!(std::fs::read_to_string(path).unwrap(), expected);
        }
    }

    #[test]
    fn export_without_diarization_leaves_out_voice_labels() {
        let cues = transcript_cues(vec![
            Segment { start_ms: 1, end_ms: 90, text: "Ответ".into() }
        ], None, &[]);
        let transcript = Transcript { name: "clip.wav".into(), text: display_text(&cues), warning: None, cues };
        let mut out = vec![];
        transcript.write_export(&mut out, ExportFormat::WebVtt).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "WEBVTT\n\n00:00:00.001 --> 00:00:00.090\nОтвет\n\n");
    }

    #[test]
    fn export_reports_unwritable_destination() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("missing").join("clip.srt");
        let error = transcript().save(&path, ExportFormat::SubRip).unwrap_err();
        assert!(error.contains("clip.srt"));
        assert!(!path.exists());
    }
}
