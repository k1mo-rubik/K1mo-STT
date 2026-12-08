use super::*;
use windows_sys::Win32::{
    Foundation::{GlobalFree, HGLOBAL, SetLastError},
    System::{
        DataExchange::*,
        Memory::*,
    },
    UI::Shell::{DefSubclassProc, SetWindowSubclass},
};

const UNICODE: u32 = 13; // CF_UNICODETEXT
const APPCOMMAND_PASTE: u32 = 38; // winuser.h
const UNAVAILABLE: &str = "Не удалось открыть буфер обмена для вставки.";
const PRESERVE: &str = "Не удалось безопасно сохранить текущее содержимое буфера обмена.";
const RESTORE: &str = "Не удалось восстановить предыдущее содержимое буфера обмена.";
const TIMEOUT: &str = "Редактор не подтвердил чтение текста из буфера обмена.";

struct Memory(HGLOBAL);

impl Memory {
    fn copy(bytes: &[u8]) -> Result<Self, String> {
        let block = Self(unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1)) });
        let destination = unsafe { GlobalLock(block.0) };
        if destination.is_null() {
            return Err(PRESERVE.into());
        }
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), destination.cast(), bytes.len());
            GlobalUnlock(block.0);
        }
        Ok(block)
    }

    fn publish(&mut self, format: u32) -> bool {
        if unsafe { SetClipboardData(format, self.0) }.is_null() {
            return false;
        }
        self.0 = null_mut(); // The system now owns the handle.
        true
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe { GlobalFree(self.0) };
        }
    }
}

struct Open;
impl Open {
    fn acquire(window: HWND, timeout: Duration) -> Result<Self, String> {
        let end = Instant::now() + timeout;
        loop {
            if unsafe { OpenClipboard(window) } != 0 {
                return Ok(Self);
            }
            if Instant::now() >= end {
                return Err(UNAVAILABLE.into());
            }
            thread::sleep(Duration::from_millis(8));
        }
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        unsafe { CloseClipboard() };
    }
}

struct Owner(HWND);
impl Drop for Owner {
    fn drop(&mut self) {
        unsafe { DestroyWindow(self.0) };
    }
}

// Preserve only formats whose data has defined, self-contained memory semantics.
// Handles to live OLE objects, owner-display data, etc. cannot be cloned as bytes.
fn flat_format(format: u32) -> bool {
    if matches!(format, 1 | 5..=8 | 11..=13 | 15..=17) {
        return true;
    }
    if format < 0xc000 {
        return false;
    }
    let mut name = [0u16; 128];
    let n = unsafe { GetClipboardFormatNameW(format, name.as_mut_ptr(), name.len() as i32) };
    matches!(
        String::from_utf16_lossy(&name[..n as usize]).as_str(),
        "HTML Format"
            | "Rich Text Format"
            | "Rich Text Format Without Objects"
            | "PNG"
            | "JFIF"
            | "image/png"
            | "text/html"
            | "text/plain"
            | "Chromium internal source RFH token"
            | "Chromium internal source URL"
            | "Chromium Web Custom MIME Data Format"
            | "Chromium Web Custom MIME Data Format Map"
            | "UniformResourceLocator"
            | "UniformResourceLocatorW"
            | "Preferred DropEffect"
            | "ExcludeClipboardContentFromMonitorProcessing"
            | "CanIncludeInClipboardHistory"
            | "CanUploadToCloudClipboard"
    )
}

type Snapshot = Vec<(u32, Memory)>;

#[cfg(test)]
pub(super) fn fingerprint_for_test() -> Result<Vec<(u32, [u8; 32])>, String> {
    use sha2::{Digest, Sha256};
    let lock = Open::acquire(null_mut(), Duration::from_secs(1))?;
    let mut digests = Vec::new();
    for (format, data) in snapshot(&lock)? {
        let len = unsafe { GlobalSize(data.0) };
        let ptr = unsafe { GlobalLock(data.0) };
        if ptr.is_null() {
            return Err(PRESERVE.into());
        }
        let hash = Sha256::digest(unsafe { std::slice::from_raw_parts(ptr.cast(), len) });
        unsafe { GlobalUnlock(data.0) };
        digests.push((format, hash.into()));
    }
    digests.sort_by_key(|(format, _)| *format);
    Ok(digests)
}

fn snapshot(_lock: &Open) -> Result<Snapshot, String> {
    let mut snapshot = vec![];
    let mut format = 0;
    let mut budget = 64 * 1024 * 1024;
    loop {
        unsafe { SetLastError(0) };
        format = unsafe { EnumClipboardFormats(format) };
        if format == 0 {
            return if unsafe { GetLastError() } == 0 {
                Ok(snapshot)
            } else {
                Err(PRESERVE.into())
            };
        }
        // Windows regenerates CF_BITMAP from the saved DIB on demand.
        if format == 2 && unsafe { IsClipboardFormatAvailable(8) } != 0 {
            continue;
        }
        if !flat_format(format) {
            return Err(PRESERVE.into());
        }
        let data = unsafe { GetClipboardData(format) };
        let size = unsafe { GlobalSize(data) };
        if size == 0 || size > budget {
            return Err(PRESERVE.into());
        }
        budget -= size;
        let source = unsafe { GlobalLock(data) };
        if source.is_null() {
            return Err(PRESERVE.into());
        }
        let copied = Memory::copy(unsafe { std::slice::from_raw_parts(source.cast(), size) });
        unsafe { GlobalUnlock(data) };
        snapshot.push((format, copied?));
    }
}

struct Render {
    target: Target,
    focus_process: u32,
    text: RefCell<Memory>,
    read: Cell<bool>,
}

unsafe extern "system" fn render(
    window: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    data: usize,
) -> LRESULT {
    if msg == WM_RENDERFORMAT && wp == UNICODE as usize {
        let state = unsafe { &*(data as *const Render) };
        if Target::current() != state.target {
            return 0;
        }
        let reader = unsafe { GetOpenClipboardWindow() };
        if !reader.is_null() {
            let mut process = 0;
            unsafe { GetWindowThreadProcessId(reader, &mut process) };
            if process != state.target.process && process != state.focus_process {
                return 0;
            }
        }
        // The reader already has the clipboard open. Windows keeps it locked
        // until that reader has finished accessing our text.
        if state.text.borrow_mut().publish(UNICODE) {
            state.read.set(true);
        }
        return 0;
    }
    unsafe { DefSubclassProc(window, msg, wp, lp) }
}

fn clipboard_text(text: &str) -> Result<Memory, String> {
    if text.contains('\0') {
        return Err("В тексте есть недопустимый нулевой символ.".into());
    }
    let mut previous_cr = false;
    let mut words = Vec::with_capacity(text.len() + 1);
    for word in text.encode_utf16() {
        if word == 10 && !previous_cr {
            words.push(13);
        }
        words.push(word);
        previous_cr = word == 13;
    }
    words.push(0);
    Memory::copy(unsafe { std::slice::from_raw_parts(words.as_ptr().cast(), words.len() * 2) })
}

fn send_paste(target: Target) -> Result<(), String> {
    if Target::current() != target {
        return Err(FIELD_CHANGED.into());
    }
    if browser_handles_paste_command(target.process) {
        // Chrome routes APPCOMMAND_PASTE to its editor. Sending the command
        // directly also avoids system hotkey conflicts or a keyboard focus race.
        let mut handled = 0;
        let window = target.foreground as HWND;
        if unsafe {
            SendMessageTimeoutW(
                window,
                WM_APPCOMMAND,
                window as usize,
                (APPCOMMAND_PASTE as isize) << 16,
                SMTO_ABORTIFHUNG,
                1000,
                &mut handled,
            )
        } == 0
        {
            return Err("Браузер не ответил на команду вставки.".into());
        }
        if handled != 0 {
            return Ok(());
        }
    }
    // Check that a global shortcut (including the user's dictation shortcut)
    // would not swallow the chord. Release the temporary reservation before use.
    let (modifier, key) = [
        (MOD_CONTROL, VK_CONTROL, VK_V),
        (MOD_SHIFT, VK_SHIFT, VK_INSERT),
    ]
    .into_iter()
    .find_map(|(flags, modifier, key)| {
        let id = 101;
        if unsafe { RegisterHotKey(null_mut(), id, flags, u32::from(key)) } == 0 {
            return None;
        }
        unsafe { UnregisterHotKey(null_mut(), id) };
        Some((modifier, key))
    })
    .ok_or("Сочетания Ctrl+V и Shift+Insert заняты.")?;
    if Target::current() != target {
        return Err(FIELD_CHANGED.into());
    }
    if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
        .iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(*key)) < 0 })
    {
        return Err("Отпустите клавиши-модификаторы и повторите вставку.".into());
    }
    let events = [
        (modifier, false),
        (key, false),
        (key, true),
        (modifier, true),
    ]
    .map(|(vk, up)| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                dwFlags: (if up { KEYEVENTF_KEYUP } else { 0 })
                    | (if vk == VK_INSERT {
                        KEYEVENTF_EXTENDEDKEY
                    } else {
                        0
                    }),
                ..Default::default()
            },
        },
    });
    if unsafe { SendInput(4, events.as_ptr(), size_of::<INPUT>() as i32) } != 4 {
        return Err("Windows не смогла передать сочетание для вставки.".into());
    }
    Ok(())
}

fn browser_handles_paste_command(pid: u32) -> bool {
    let Some(file) = super::process_executable(pid) else { return false };
    ["chrome.exe", "msedge.exe", "brave.exe", "vivaldi.exe"]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(&file))
}

pub(super) fn paste(target: Target, text: &str) -> Result<(), String> {
    let mut focus_process = 0;
    unsafe {
        GetWindowThreadProcessId(target.focus as HWND, &mut focus_process);
    }
    let state = Render {
        target,
        focus_process,
        text: RefCell::new(clipboard_text(text)?),
        read: Cell::new(false),
    };
    let owner = Owner(unsafe {
        CreateWindowExW(
            0,
            w!("STATIC"),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        )
    });
    if owner.0.is_null()
        || unsafe {
            SetWindowSubclass(owner.0, Some(render), 1, (&state as *const Render) as usize)
        } == 0
    {
        return Err(UNAVAILABLE.into());
    }
    let exclusion =
        unsafe { RegisterClipboardFormatW(w!("ExcludeClipboardContentFromMonitorProcessing")) };
    let mut marker = Memory::copy(&0u32.to_ne_bytes())?;
    if exclusion == 0 {
        return Err(UNAVAILABLE.into());
    }
    let guard = Open::acquire(owner.0, Duration::from_millis(400))?;
    let mut saved = snapshot(&guard)?;
    if Target::current() != target {
        return Err(FIELD_CHANGED.into());
    }
    if unsafe { EmptyClipboard() } == 0 {
        return Err(UNAVAILABLE.into());
    }
    let posted = marker.publish(exclusion)
        && unsafe {
            SetClipboardData(UNICODE, null_mut());
            IsClipboardFormatAvailable(UNICODE) != 0
        };
    drop(guard);
    let result = (|| {
        if !posted {
            return Err(UNAVAILABLE.into());
        }
        send_paste(target)?;
        let end = Instant::now() + Duration::from_secs(3);
        while !state.read.get() {
            let mut msg = MSG::default();
            while unsafe { PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) } != 0 {
                unsafe { DispatchMessageW(&msg) };
            }
            if state.read.get() {
                break;
            }
            if unsafe { GetClipboardOwner() } != owner.0 || Instant::now() >= end {
                return Err(TIMEOUT.into());
            }
            thread::sleep(Duration::from_millis(4));
        }
        // Chromium reads format metadata and plain text in separate renderer
        // IPC calls. Changing the clipboard sequence between them makes Blink
        // discard even a successfully read payload as stale.
        thread::sleep(Duration::from_secs(1));
        Ok(())
    })();
    let _guard = Open::acquire(owner.0, Duration::from_secs(2)).map_err(|_| RESTORE)?;
    // Compare while holding the clipboard lock so a new user copy always wins.
    if unsafe { GetClipboardOwner() } == owner.0 {
        if unsafe { EmptyClipboard() } == 0 {
            return Err(RESTORE.into());
        }
        let mut restored = true;
        for (format, memory) in &mut saved {
            restored &= memory.publish(*format);
        }
        if !restored {
            return Err(RESTORE.into());
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_encodes_unicode_with_windows_line_endings_and_terminator() {
        let expected = "я🦀\r\nстрока\r\nконец\0"
            .encode_utf16()
            .collect::<Vec<_>>();
        let block = clipboard_text("я🦀\nстрока\r\nконец").unwrap();
        let ptr = unsafe { GlobalLock(block.0) }.cast::<u16>();
        assert!(!ptr.is_null());
        let actual = unsafe { std::slice::from_raw_parts(ptr, expected.len()) };
        assert_eq!(actual, expected);
        unsafe { GlobalUnlock(block.0) };
    }

    #[test]
    fn embedded_nul_cannot_silently_truncate_a_transcript() {
        assert!(clipboard_text("начало\0конец").is_err());
    }
}
