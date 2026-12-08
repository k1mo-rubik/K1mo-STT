use std::{
    cell::{Cell, RefCell},
    io,
    mem::size_of,
    ptr::{null, null_mut},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crate::audio::InputLevel;
use windows_sys::{
    Win32::{
        Foundation::{
            ERROR_CLASS_ALREADY_EXISTS, ERROR_HOTKEY_ALREADY_REGISTERED, GetLastError, HWND, LPARAM, LRESULT, RECT, WPARAM,
        },
        Graphics::Gdi::*,
        Media::Audio::{PlaySoundW, SND_ALIAS, SND_ASYNC},
        System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
        UI::{Input::KeyboardAndMouse::*, WindowsAndMessaging::*},
    },
    w,
};

#[path = "hotkey_capture.rs"]
mod hotkey_capture;
pub use hotkey_capture::{CaptureFrame, Hotkey, KeyCapture};
#[path = "clipboard_paste.rs"]
mod clipboard_paste;

#[cfg(test)]
#[path = "chromium_insertion_test.rs"]
mod chromium_insertion_test;

#[derive(Clone)]
pub enum Indicator {
    Recording {
        started: Instant,
        loading_model: bool,
        level: InputLevel,
    },
    WaitingForModel,
    Processing,
}

pub fn recording_caption(started: Instant) -> String {
    let seconds = started.elapsed().as_secs();
    format!("Идёт запись  {:02}:{:02}", seconds / 60, seconds % 60)
}

#[derive(Clone, Copy, Default)]
struct RecordingDisplay {
    percent: u8,
    elapsed: Duration,
    last_sound: Duration,
}

impl RecordingDisplay {
    fn update(&mut self, percent: u8, elapsed: Duration) {
        // 8% on the input meter is about -55 dBFS RMS.
        if percent > 8 {
            self.last_sound = elapsed;
        }
        self.elapsed = elapsed;
        self.percent = percent.max(self.percent.saturating_sub(14));
    }

    fn microphone_warning(self) -> bool {
        self.elapsed.saturating_sub(self.last_sound) >= Duration::from_secs(3)
    }
}

// Each hotkey thread owns one popup and paints it on that same thread.

thread_local! {
    static POPUP_STATUS: RefCell<Option<Indicator>> = const { RefCell::new(None) };
    static RECORDING_DISPLAY: Cell<RecordingDisplay> = Cell::new(RecordingDisplay::default());
}

const RECORDING_TIMER: usize = 1;

/// Native focus at the instant Windows delivered the shortcut. Revalidate
/// these handles, their process, and the system caret before inserting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Target {
    foreground: usize,
    focus: usize,
    process: u32,
    caret: Option<(usize, i32, i32)>,
}

fn process_executable(pid: u32) -> Option<String> {
    use windows_sys::Win32::{Foundation::CloseHandle, System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    }};
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if process.is_null() { return None; }
    let mut path = vec![0u16; 32_768];
    let mut len = path.len() as u32;
    let read = unsafe { QueryFullProcessImageNameW(process, 0, path.as_mut_ptr(), &mut len) };
    unsafe { CloseHandle(process) };
    if read == 0 { return None; }
    let path = &path[..len as usize];
    let basename = path.rsplit(|ch| *ch == u16::from(b'\\')).next()?;
    String::from_utf16(basename).ok().filter(|s| !s.is_empty())
}

#[cfg(test)]
mod profile_tests {
    #[test]
    fn capture_reads_the_executable_basename_from_the_saved_pid() {
        let exe = std::env::current_exe().unwrap();
        assert_eq!(super::process_executable(std::process::id()).as_deref(), exe.file_name().and_then(|name| name.to_str()));
        assert!(super::process_executable(0).is_none());
    }
}

impl Target {
    pub fn executable(self) -> Option<String> {
        process_executable(self.process)
    }

    pub(crate) fn is_external_field(self) -> bool {
        self.focus != 0 && self.process != 0 && self.process != std::process::id()
    }

    fn current() -> Self {
        unsafe {
            let foreground = GetForegroundWindow();
            let mut process = 0;
            let thread = GetWindowThreadProcessId(foreground, &mut process);
            let mut info = GUITHREADINFO {
                cbSize: size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let valid = thread != 0
                && GetGUIThreadInfo(thread, &mut info) != 0
                && info.hwndActive == foreground
                && info.hwndMenuOwner.is_null();
            Self {
                foreground: foreground as usize,
                focus: if valid { info.hwndFocus as usize } else { 0 },
                process,
                caret: (valid && !info.hwndCaret.is_null()).then_some((
                    info.hwndCaret as usize,
                    info.rcCaret.left,
                    info.rcCaret.top,
                )),
            }
        }
    }
}

pub struct PendingInsertion {
    target: Target,
    pub text: String,
    deadline: Instant,
    worker: RefCell<Option<JoinHandle<Result<(), String>>>>,
}

impl PendingInsertion {
    pub fn new(target: Target, text: &str) -> Self {
        Self {
            target,
            text: text.to_owned(),
            deadline: Instant::now() + Duration::from_secs(2),
            worker: RefCell::new(None),
        }
    }

    pub fn poll(&self) -> Option<Result<(), String>> {
        let mut worker = self.worker.borrow_mut();
        if let Some(paste) = worker.as_ref() {
            if !paste.is_finished() {
                return None;
            }
            return Some(
                worker
                    .take()
                    .unwrap()
                    .join()
                    .unwrap_or_else(|_| Err("Вставка прервана.".into())),
            );
        }
        if [VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN]
            .iter()
            .any(|&vk| unsafe { GetAsyncKeyState(i32::from(vk)) < 0 })
        {
            return (Instant::now() >= self.deadline).then(|| {
                Err("Клавиши-модификаторы всё ещё нажаты. Текст доступен в окне приложения.".into())
            });
        }
        if self.text.is_empty() {
            return Some(Ok(()));
        }
        if self.target.focus == 0 || Target::current() != self.target {
            return Some(Err(FIELD_CHANGED.into()));
        }
        if needs_paste(self.target, &self.text) {
            let target = self.target;
            let text = self.text.clone();
            match thread::Builder::new()
                .name("windows-paste".into())
                .spawn(move || clipboard_paste::paste(target, &text))
            {
                Ok(job) => {
                    *worker = Some(job);
                    None
                }
                Err(e) => Some(Err(e.to_string())),
            }
        } else {
            Some(insert(self.target, &self.text))
        }
    }
}

impl Drop for PendingInsertion {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.get_mut().take() {
            let _ = worker.join();
        }
    }
}

const FIELD_CHANGED: &str = "Поле ввода изменилось или недоступно.";

fn needs_paste(target: Target, text: &str) -> bool {
    text.len() > 128
        || text.contains(['\r', '\n'])
        || [target.foreground, target.focus].iter().any(|&window| {
            let mut name = [0u16; 80];
            let len =
                unsafe { GetClassNameW(window as HWND, name.as_mut_ptr(), name.len() as i32) };
            String::from_utf16_lossy(&name[..len as usize]).starts_with("Chrome_")
        })
}

fn insert(target: Target, text: &str) -> Result<(), String> {
    let mut events = Vec::new();
    for scan in text.encode_utf16() {
        for flags in [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP] {
            events.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: scan,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            });
        }
    }
    if events.is_empty() {
        return Ok(());
    }
    if target.focus == 0 || Target::current() != target {
        return Err(
            "Поле ввода изменилось или недоступно. Текст доступен в окне приложения.".into(),
        );
    }
    // One batch keeps the UTF-16 pairs together and avoids a clipboard mutation.
    let sent = unsafe {
        SendInput(
            events.len() as u32,
            events.as_ptr(),
            size_of::<INPUT>() as i32,
        )
    };
    if sent as usize != events.len() {
        return Err("Windows не смогла вставить весь текст. Он доступен в окне приложения.".into());
    }
    Ok(())
}

pub enum ShortcutEvent {
    Dictate(Target),
    Repeat(Target),
    Released(Instant),
    Cancel(Instant),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CancelBinding {
    Check,
    Record { id: Instant, hold: bool },
}

#[derive(Clone, Copy)]
pub enum GlobalShortcut {
    Dictation,
    Repeat,
}

enum Command {
    Bind(GlobalShortcut, Option<Hotkey>, Sender<Result<(), String>>),
    BindCancel(Hotkey, CancelBinding, Sender<Result<(), String>>),
    ReleaseCancel,
    Show(Indicator),
    Hide,
    Stop,
}

const COMMAND_MESSAGE: u32 = WM_APP + 1;
const CANCEL_ID: i32 = 3;
const HOLD_TIMER: usize = 2;
const CHORD_TIMER: usize = 3;
const OFFLINE: &str = "Поток системных горячих клавиш недоступен.";

pub struct Desktop {
    thread_id: u32,
    commands: Sender<Command>,
    presses: Receiver<ShortcutEvent>,
    worker: Option<JoinHandle<()>>,
}

impl Desktop {
    pub fn new() -> Result<Self, String> {
        let (commands, receiver) = mpsc::channel();
        let (events, presses) = mpsc::channel();
        let (ready, started) = mpsc::channel();
        let worker = thread::Builder::new()
            .name("windows-hotkey".into())
            .spawn(move || {
                let hwnd = match create_popup() {
                    Ok(hwnd) => hwnd,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                // Creating the window above also creates this thread's message queue.
                if ready.send(Ok(unsafe { GetCurrentThreadId() })).is_ok() {
                    run(hwnd, receiver, events);
                }
                unsafe { DestroyWindow(hwnd) };
            })
            .map_err(|e| e.to_string())?;
        let thread_id = started.recv().map_err(|_| OFFLINE)??;
        Ok(Self {
            thread_id,
            commands,
            presses,
            worker: Some(worker),
        })
    }

    fn command(&self, command: Command) -> Result<(), String> {
        self.commands.send(command).map_err(|_| OFFLINE)?;
        if unsafe { PostThreadMessageW(self.thread_id, COMMAND_MESSAGE, 0, 0) } == 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        Ok(())
    }

    pub fn set_hotkey(&self, action: GlobalShortcut, key: Hotkey) -> Result<(), String> {
        self.bind_hotkey(action, Some(key))
    }

    pub fn bind_hotkey(&self, action: GlobalShortcut, key: Option<Hotkey>) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        self.command(Command::Bind(action, key, reply))?;
        result.recv().map_err(|_| OFFLINE)?
    }

    pub fn bind_cancel(&self, key: Hotkey, binding: CancelBinding) -> Result<(), String> {
        let (reply, result) = mpsc::channel();
        self.command(Command::BindCancel(key, binding, reply))?;
        result.recv().map_err(|_| OFFLINE)?
    }

    pub fn release_cancel(&self) {
        let _ = self.command(Command::ReleaseCancel);
    }

    pub fn poll(&self) -> Option<ShortcutEvent> {
        self.presses.try_recv().ok()
    }

    pub fn show(&self, status: Indicator) {
        let _ = self.command(Command::Show(status));
    }

    pub fn hide(&self) {
        let _ = self.command(Command::Hide);
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if self.command(Command::Stop).is_ok()
            && let Some(worker) = self.worker.take()
        {
            let _ = worker.join();
        }
    }
}

fn run(hwnd: HWND, commands: Receiver<Command>, presses: Sender<ShortcutEvent>) {
    let mut active: Option<(Hotkey, i32)> = None;
    let mut repeat: Option<(Hotkey, i32)> = None;
    let mut cancel_session = None;
    let mut cancel_key = None;
    let mut chord_down = [false; 3];
    let mut held_key: Option<Hotkey> = None;
    let mut msg = MSG::default();
    while unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) } > 0 {
        if msg.message == WM_HOTKEY {
            if hotkey_capture::assigning_in_foreground() { continue; }
            if let Some((_, id)) = active && msg.wParam == id as usize {
                let _ = presses.send(ShortcutEvent::Dictate(Target::current()));
            } else if repeat.is_some_and(|(_, id)| msg.wParam == id as usize) {
                let _ = presses.send(ShortcutEvent::Repeat(Target::current()));
            } else if msg.wParam == CANCEL_ID as usize && let Some(id) = cancel_session {
                let _ = presses.send(ShortcutEvent::Cancel(id));
            }
        } else if msg.message == WM_TIMER && msg.hwnd == hwnd && msg.wParam == CHORD_TIMER {
            let keys = [active.map(|(k, _)| k), repeat.map(|(k, _)| k), cancel_key];
            let capturing = hotkey_capture::assigning_in_foreground();
            for (index, key) in keys.into_iter().enumerate() {
                let pressed = key.is_some_and(|k| k.native_key().is_none()
                    && if chord_down[index] { k.is_held() } else { k.is_pressed() });
                let rising = pressed && !chord_down[index];
                chord_down[index] = pressed;
                if rising && !capturing {
                    let event = match index {
                        0 => ShortcutEvent::Dictate(Target::current()),
                        1 => ShortcutEvent::Repeat(Target::current()),
                        _ => match cancel_session {
                            Some(id) => ShortcutEvent::Cancel(id),
                            None => continue,
                        },
                    };
                    let _ = presses.send(event);
                }
            }
        } else if msg.message == WM_TIMER && msg.hwnd == hwnd && msg.wParam == HOLD_TIMER {
            if let Some(id) = cancel_session && held_key.is_some_and(|key| !key.is_held()) {
                held_key = None;
                unsafe { KillTimer(hwnd, HOLD_TIMER) };
                let _ = presses.send(ShortcutEvent::Released(id));
            }
        } else if msg.message == COMMAND_MESSAGE {
            match commands.try_recv() {
                Ok(Command::Bind(action, key, reply)) => {
                    // IDs 1/2 and 4/5 allow either action to rebind independently of cancel (3).
                    let (slot, first_id) = match action {
                        GlobalShortcut::Dictation => (&mut active, 1),
                        GlobalShortcut::Repeat => (&mut repeat, 4),
                    };
                    let result = if let Some(key) = key {
                        bind(hwnd, slot, key, first_id)
                    } else {
                        if let Some((old, id)) = slot.take() { unregister(old, id); }
                        Ok(())
                    };
                    let _ = reply.send(result);
                }
                Ok(Command::BindCancel(key, binding, reply)) => {
                    let result = register(hwnd, key, CANCEL_ID).and_then(|()| {
                        if let CancelBinding::Record { id, hold } = binding {
                            if hold {
                                if unsafe { SetTimer(hwnd, HOLD_TIMER, 15, None) } == 0 {
                                    unregister(key, CANCEL_ID);
                                    return Err("Не удалось включить отслеживание отпускания клавиши.".into());
                                }
                                held_key = active.map(|(hotkey, _)| hotkey);
                            }
                            cancel_session = Some(id);
                            cancel_key = Some(key);
                            chord_down[2] = false;
                        } else {
                            unregister(key, CANCEL_ID);
                        }
                        Ok(())
                    });
                    let _ = reply.send(result);
                }
                Ok(Command::ReleaseCancel) => {
                    if held_key.take().is_some() {
                        unsafe { KillTimer(hwnd, HOLD_TIMER) };
                    }
                    cancel_session = None;
                    if let Some(key) = cancel_key.take() {
                        unregister(key, CANCEL_ID);
                    }
                }
                Ok(Command::Show(status)) => {
                    let previous = POPUP_STATUS.replace(Some(status.clone()));
                    let was_recording = matches!(previous, Some(Indicator::Recording { .. }));
                    if !was_recording {
                        RECORDING_DISPLAY.set(RecordingDisplay::default());
                    }
                    show_popup(hwnd, &status);
                    if matches!(status, Indicator::Recording { .. }) {
                        if !was_recording {
                            unsafe {
                                SetTimer(hwnd, RECORDING_TIMER, 60, None);
                                PlaySoundW(w!("SystemAsterisk"), null_mut(), SND_ALIAS | SND_ASYNC);
                            }
                        }
                    } else if was_recording {
                        unsafe {
                            KillTimer(hwnd, RECORDING_TIMER);
                        }
                    }
                }
                Ok(Command::Hide) => unsafe {
                    if matches!(POPUP_STATUS.take(), Some(Indicator::Recording { .. })) {
                        KillTimer(hwnd, RECORDING_TIMER);
                    }
                    ShowWindow(hwnd, SW_HIDE);
                },
                Ok(Command::Stop) | Err(_) => break,
            }
            if [active.map(|(k, _)| k), repeat.map(|(k, _)| k), cancel_key]
                .into_iter().flatten().all(|k| k.native_key().is_some()) {
                unsafe { KillTimer(hwnd, CHORD_TIMER); }
                chord_down = [false; 3];
            }
        } else {
            unsafe {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }
    if let Some(key) = cancel_key {
        unregister(key, CANCEL_ID);
    }
    for (key, id) in [active, repeat].into_iter().flatten() {
        unregister(key, id);
    }
}

fn bind(hwnd: HWND, active: &mut Option<(Hotkey, i32)>, key: Hotkey, first_id: i32) -> Result<(), String> {
    if active.is_some_and(|(old, _)| old == key) {
        return Ok(());
    }
    // Register before retiring the previous shortcut so a conflict is recoverable.
    let next = if active.is_some_and(|(_, id)| id == first_id) {
        first_id + 1
    } else {
        first_id
    };
    register(hwnd, key, next)?;
    if let Some((old, id)) = active.replace((key, next)) {
        unregister(old, id);
    }
    Ok(())
}

fn unregister(key: Hotkey, id: i32) {
    if key.native_key().is_some() { unsafe { UnregisterHotKey(null_mut(), id); } }
}

fn register(hwnd: HWND, key: Hotkey, id: i32) -> Result<(), String> {
    let Some(vk) = key.native_key() else {
        // RegisterHotKey accepts one non-modifier. For other chords poll only the
        // assigned keys; normal typing continues to the foreground application.
        return if unsafe { SetTimer(hwnd, CHORD_TIMER, 10, None) } == 0 {
            Err("Не удалось включить отслеживание сочетания.".into())
        } else { Ok(()) };
    };
    if unsafe {
        RegisterHotKey(
            null_mut(),
            id,
            key.modifiers | MOD_NOREPEAT,
            u32::from(vk),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(ERROR_HOTKEY_ALREADY_REGISTERED as i32) {
            return Err(format!("Сочетание «{key}» уже занято в Windows. Выберите другое."));
        }
        return Err(format!("Не удалось назначить «{key}». {error}"));
    }
    Ok(())
}

fn create_popup() -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(null());
        let class = WNDCLASSW {
            lpfnWndProc: Some(popup_proc),
            hInstance: instance,
            lpszClassName: w!("K1moSttRecordingIndicator"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 && GetLastError() != ERROR_CLASS_ALREADY_EXISTS {
            return Err(io::Error::last_os_error().to_string());
        }
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_TRANSPARENT,
            class.lpszClassName,
            w!("K1mo STT"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            instance,
            null(),
        );
        if hwnd.is_null() {
            Err(io::Error::last_os_error().to_string())
        } else {
            Ok(hwnd)
        }
    }
}

const HEIGHT: i32 = 46;

fn show_popup(hwnd: HWND, status: &Indicator) {
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info) != 0 {
            let work = info.rcWork;
            let (width, height) = match status {
                Indicator::Recording { loading_model, .. } => {
                    let warning = RECORDING_DISPLAY.get().microphone_warning();
                    let lines = i32::from(*loading_model) + i32::from(warning);
                    (290, if lines == 0 { HEIGHT } else { 42 + 22 * lines })
                }
                Indicator::WaitingForModel => (334, HEIGHT),
                Indicator::Processing => (220, HEIGHT),
            };
            let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, HEIGHT, HEIGHT);
            if !region.is_null() && SetWindowRgn(hwnd, region, 0) == 0 {
                DeleteObject(region);
            }
            SetWindowPos(
                hwnd,
                HWND_TOPMOST,
                (work.left + work.right - width) / 2,
                work.bottom - height - 22,
                width,
                height,
                SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
            InvalidateRect(hwnd, null(), 0);
            UpdateWindow(hwnd);
        }
    }
}

fn draw_input_level(dc: HDC, left: i32, center: i32, percent: u8) {
    const BARS: i32 = 8;
    let lit = (i32::from(percent) * BARS + 99) / 100;
    unsafe {
        let active = CreateSolidBrush(0x8bce8e);
        let inactive = CreateSolidBrush(0x5c514a);
        for i in 0..BARS {
            let x = left + i * 7;
            let bar = RECT {
                left: x,
                right: x + 4,
                top: center - 3 - i,
                bottom: center + 8,
            };
            FillRect(dc, &bar, if i < lit { active } else { inactive });
        }
        DeleteObject(active);
        DeleteObject(inactive);
    }
}

unsafe extern "system" fn popup_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => MA_NOACTIVATEANDEAT as isize,
        WM_NCHITTEST => HTTRANSPARENT as isize,
        WM_TIMER if wp == RECORDING_TIMER => {
            let status = POPUP_STATUS.with_borrow(Clone::clone);
            let Some(status @ Indicator::Recording { started, level, .. }) = status.as_ref() else {
                return 0;
            };
            let previous = RECORDING_DISPLAY.get();
            let mut next = previous;
            next.update(level.take_percent(), started.elapsed());
            RECORDING_DISPLAY.set(next);
            if previous.microphone_warning() != next.microphone_warning() {
                show_popup(hwnd, status);
            } else if previous.percent != next.percent
                || previous.elapsed.as_secs() != next.elapsed.as_secs()
            {
                unsafe { InvalidateRect(hwnd, null(), 0) };
            }
            0
        }
        WM_PAINT => {
            // All GDI objects created for this paint are released before EndPaint.
            unsafe {
                let mut ps = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut ps);
                let mut area = RECT::default();
                GetClientRect(hwnd, &mut area);
                let bg = CreateSolidBrush(0x30241c);
                FillRect(dc, &area, bg);
                DeleteObject(bg);
                let status = POPUP_STATUS.with_borrow(Clone::clone);
                let recording = matches!(status, Some(Indicator::Recording { .. }));
                let (caption, color, loading) = match status {
                    Some(Indicator::Recording { started, loading_model, .. }) => {
                        (recording_caption(started), 0x8bce8e, loading_model)
                    }
                    Some(Indicator::WaitingForModel) => {
                        ("Запись завершена, ждём модель".into(), 0x6edcfc, false)
                    }
                    Some(Indicator::Processing) => ("Распознаём".into(), 0x6edcfc, false),
                    None => (String::new(), 0x6edcfc, false),
                };
                let accent = CreateSolidBrush(color);
                let old_brush = SelectObject(dc, accent);
                let old_pen = SelectObject(dc, GetStockObject(NULL_PEN));
                Ellipse(dc, 18, 17, 30, 29);
                SelectObject(dc, old_pen);
                SelectObject(dc, old_brush);
                DeleteObject(accent);
                let font = CreateFontW(
                    -17,
                    0,
                    0,
                    0,
                    FW_SEMIBOLD as i32,
                    0,
                    0,
                    0,
                    1,
                    0,
                    0,
                    5,
                    0,
                    w!("Segoe UI"),
                );
                let old_font = SelectObject(dc, font);
                SetBkMode(dc, TRANSPARENT as i32);
                SetTextColor(dc, 0x00fafafa);
                area.left = 43;
                let display = RECORDING_DISPLAY.get();
                let warning = recording && display.microphone_warning();
                if loading || warning {
                    area.top = 8;
                    area.bottom = 36;
                }
                let layout = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX;
                let label: Vec<u16> = caption.encode_utf16().collect();
                let mut title_area = area;
                if recording {
                    let meter_left = area.right - 76;
                    let center = (area.top + area.bottom) / 2;
                    draw_input_level(dc, meter_left, center, display.percent);
                    title_area.right = meter_left - 6;
                }
                DrawTextW(dc, label.as_ptr(), label.len() as i32, &mut title_area, layout);
                if loading {
                    area.top = area.bottom;
                    area.bottom = area.top + 22;
                    SetTextColor(dc, 0x00cfcbc7);
                    DrawTextW(dc, w!("Модель загружается"), -1, &mut area, layout);
                }
                if warning {
                    area.top = area.bottom;
                    area.bottom = area.top + 22;
                    SetTextColor(dc, 0x006edcfc);
                    DrawTextW(dc, w!("Проверьте микрофон"), -1, &mut area, layout);
                }
                SelectObject(dc, old_font);
                DeleteObject(font);
                EndPaint(hwnd, &ps);
            }
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}

#[cfg(test)]
mod indicator_tests {
    use super::*;

    #[test]
    fn silence_warning_clears_on_sound_and_meter_decays_between_frames() {
        let mut display = RecordingDisplay::default();
        display.update(0, Duration::from_millis(2999));
        assert!(!display.microphone_warning());
        display.update(8, Duration::from_secs(3));
        assert!(display.microphone_warning());
        display.update(72, Duration::from_secs(4));
        assert!(!display.microphone_warning());
        assert_eq!(display.percent, 72);
        display.update(0, Duration::from_millis(4060));
        assert_eq!(display.percent, 58);
        display.update(2, Duration::from_secs(7));
        assert!(display.microphone_warning());
        assert!(recording_caption(Instant::now() - Duration::from_secs(65)).ends_with("01:05"));
    }
}
