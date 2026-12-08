use crate::media::ExportFormat;
use std::{
    ffi::OsString,
    mem::size_of,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};

use windows_sys::{
    Win32::UI::{
        Controls::Dialogs::{
            CommDlgExtendedError, GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER,
            OFN_FILEMUSTEXIST, OFN_HIDEREADONLY, OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT,
            OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
        Input::KeyboardAndMouse::GetActiveWindow,
    },
    w,
};

pub fn choose_media() -> Result<Option<PathBuf>, String> {
    let mut path = vec![0_u16; 32_768];
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: unsafe { GetActiveWindow() },
        lpstrFilter: w!(
            "Аудио и видео\0*.wav;*.mp3;*.flac;*.ogg;*.opus;*.m4a;*.aac;*.wma;*.aiff;*.aif;*.mp4;*.m4v;*.mov;*.mkv;*.webm;*.avi;*.wmv;*.mpeg;*.mpg;*.ts\0Все файлы\0*.*\0"
        ),
        nFilterIndex: 1,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("Выберите аудио или видео"),
        Flags: OFN_EXPLORER
            | OFN_FILEMUSTEXIST
            | OFN_PATHMUSTEXIST
            | OFN_NOCHANGEDIR
            | OFN_HIDEREADONLY,
        ..Default::default()
    };
    if unsafe { GetOpenFileNameW(&mut dialog) } == 0 {
        let code = unsafe { CommDlgExtendedError() };
        return if code == 0 {
            Ok(None)
        } else {
            Err(format!(
                "Не удалось открыть диалог Windows (0x{code:X}). Перетащите файл в окно."
            ))
        };
    }
    let len = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    Ok(Some(OsString::from_wide(&path[..len]).into()))
}

pub fn choose_export(name: &str, format: ExportFormat) -> Result<Option<PathBuf>, String> {
    let extension = format.extension();
    let mut path = vec![0_u16; 32_768];
    let suggestion = Path::new(name).with_extension(extension);
    let filename = suggestion.file_name().unwrap_or(suggestion.as_os_str());
    let units: Vec<_> = filename.encode_wide().collect();
    if units.len() < path.len() {
        path[..units.len()].copy_from_slice(&units);
    }
    let filter = match format {
        ExportFormat::Text => w!("Текст UTF-8 (*.txt)\0*.txt\0"),
        ExportFormat::SubRip => w!("Субтитры SubRip (*.srt)\0*.srt\0"),
        ExportFormat::WebVtt => w!("Субтитры WebVTT (*.vtt)\0*.vtt\0"),
    };
    let default_extension: Vec<_> = extension.encode_utf16().chain(Some(0)).collect();
    let mut dialog = OPENFILENAMEW {
        lStructSize: size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: unsafe { GetActiveWindow() },
        lpstrFilter: filter,
        nFilterIndex: 1,
        lpstrFile: path.as_mut_ptr(),
        nMaxFile: path.len() as u32,
        lpstrTitle: w!("Сохранить расшифровку как"),
        lpstrDefExt: default_extension.as_ptr(),
        Flags: OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_NOCHANGEDIR | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    if unsafe { GetSaveFileNameW(&mut dialog) } == 0 {
        let code = unsafe { CommDlgExtendedError() };
        return if code == 0 {
            Ok(None)
        } else {
            Err(format!(
                "Не удалось открыть диалог сохранения Windows (0x{code:X})."
            ))
        };
    }
    let len = path
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(path.len());
    let selected = PathBuf::from(OsString::from_wide(&path[..len]));
    if !selected
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(extension))
    {
        return Err(format!(
            "Для выбранного формата укажите имя файла с расширением .{extension}."
        ));
    }
    Ok(Some(selected))
}
