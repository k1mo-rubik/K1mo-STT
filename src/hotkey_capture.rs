use eframe::egui;
use std::{
    cell::RefCell,
    fmt, io,
    marker::PhantomData,
    ptr::null_mut,
    rc::Rc,
    sync::atomic::{AtomicUsize, Ordering},
};
use windows_sys::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    System::{LibraryLoader::GetModuleHandleW, Threading::GetCurrentThreadId},
    UI::{
        Input::KeyboardAndMouse::*,
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::*,
    },
};

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
struct Keys([u64; 4]);

impl Keys {
    fn set(&mut self, vk: u16, down: bool) {
        let word = &mut self.0[usize::from(vk / 64)];
        let mask = 1 << (vk % 64);
        if down {
            *word |= mask;
        } else {
            *word &= !mask;
        }
    }

    fn contains(self, vk: u16) -> bool {
        self.0[usize::from(vk / 64)] & (1 << (vk % 64)) != 0
    }

    fn contains_all(self, other: Self) -> bool {
        self.0.iter().zip(other.0).all(|(&a, b)| a & b == b)
    }

    fn iter(self) -> impl Iterator<Item = u16> {
        self.0
            .into_iter()
            .enumerate()
            .flat_map(|(index, mut bits)| {
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let key = 64 * index as u16 + bits.trailing_zeros() as u16;
                    bits &= bits - 1;
                    Some(key)
                })
            })
    }
}

// Internal only. RegisterHotKey's MOD_ALT cannot distinguish the two Alt keys.
const RIGHT_ALT: u32 = 1 << 16;
const MODIFIERS: &[(u32, &str)] = &[
    (MOD_CONTROL, "Ctrl"),
    (MOD_ALT, "Alt"),
    (RIGHT_ALT, "Правый Alt"),
    (MOD_SHIFT, "Shift"),
    (MOD_WIN, "Win"),
];
const NAMED: &[(u16, &str)] = &[
    (VK_SPACE, "Space"),
    (VK_RETURN, "Enter"),
    (VK_ESCAPE, "Esc"),
    (VK_TAB, "Tab"),
    (VK_BACK, "Backspace"),
    (VK_INSERT, "Insert"),
    (VK_DELETE, "Delete"),
    (VK_HOME, "Home"),
    (VK_END, "End"),
    (VK_PRIOR, "PageUp"),
    (VK_NEXT, "PageDown"),
    (VK_UP, "Up"),
    (VK_DOWN, "Down"),
    (VK_LEFT, "Left"),
    (VK_RIGHT, "Right"),
    (VK_PAUSE, "Pause"),
    (VK_SCROLL, "ScrollLock"),
    (VK_NUMLOCK, "NumLock"),
    (VK_CAPITAL, "CapsLock"),
    (VK_SNAPSHOT, "PrintScreen"),
    (VK_OEM_PLUS, "Equal"),
    (VK_OEM_MINUS, "Minus"),
    (VK_OEM_COMMA, "Comma"),
    (VK_OEM_PERIOD, "Period"),
    (VK_OEM_1, "Semicolon"),
    (VK_OEM_2, "Slash"),
    (VK_OEM_3, "Backtick"),
    (VK_OEM_4, "BracketLeft"),
    (VK_OEM_5, "Backslash"),
    (VK_OEM_6, "BracketRight"),
    (VK_OEM_7, "Quote"),
    (VK_ADD, "NumpadAdd"),
    (VK_SUBTRACT, "NumpadSubtract"),
    (VK_DECIMAL, "NumpadDecimal"),
    (VK_DIVIDE, "NumpadDivide"),
    (VK_MULTIPLY, "NumpadMultiply"),
    (VK_APPS, "Menu"),
    (VK_VOLUME_DOWN, "VolumeDown"),
    (VK_VOLUME_UP, "VolumeUp"),
    (VK_VOLUME_MUTE, "VolumeMute"),
    (VK_MEDIA_PLAY_PAUSE, "MediaPlayPause"),
    (VK_MEDIA_NEXT_TRACK, "MediaNext"),
    (VK_MEDIA_PREV_TRACK, "MediaPrevious"),
    (VK_MEDIA_STOP, "MediaStop"),
];

fn modifier(vk: u16) -> u32 {
    match vk {
        VK_CONTROL | VK_LCONTROL | VK_RCONTROL => MOD_CONTROL,
        VK_MENU | VK_LMENU => MOD_ALT,
        VK_RMENU => RIGHT_ALT,
        VK_SHIFT | VK_LSHIFT | VK_RSHIFT => MOD_SHIFT,
        VK_LWIN | VK_RWIN => MOD_WIN,
        _ => 0,
    }
}

fn key_name(vk: u16) -> String {
    if let Some((_, name)) = NAMED.iter().find(|(key, _)| *key == vk) {
        return (*name).into();
    }
    match vk {
        0x30..=0x39 | 0x41..=0x5a => char::from(vk as u8).to_string(),
        VK_F1..=VK_F24 => format!("F{}", vk - VK_F1 + 1),
        VK_NUMPAD0..=VK_NUMPAD9 => format!("Numpad{}", vk - VK_NUMPAD0),
        _ => format!("VK{vk:02X}"),
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Hotkey {
    pub(super) modifiers: u32,
    keys: Keys,
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let parts = MODIFIERS
            .iter()
            .filter(|(mask, _)| self.modifiers & mask != 0)
            .map(|(_, name)| (*name).to_owned())
            .chain(self.keys.iter().map(key_name));
        write!(f, "{}", parts.collect::<Vec<_>>().join("+"))
    }
}

impl Hotkey {
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut chord = Self::default();
        for text in input.split('+').map(str::trim) {
            let upper = text.to_ascii_uppercase();
            let name = match upper.as_str() {
                "CONTROL" => "CTRL",
                "META" | "SUPER" => "WIN",
                "ESCAPE" => "ESC",
                "RETURN" => "ENTER",
                "ARROWLEFT" => "LEFT",
                "ARROWRIGHT" => "RIGHT",
                "ARROWUP" => "UP",
                "ARROWDOWN" => "DOWN",
                other => other,
            };
            if let Some(&(mask, _)) = MODIFIERS.iter().find(|(_, s)| s.eq_ignore_ascii_case(name)) {
                if chord.modifiers & mask != 0 {
                    return Err("Модификатор указан дважды.".into());
                }
                chord.modifiers |= mask;
            } else {
                let key = (8..255)
                    .find(|&vk| modifier(vk) == 0 && key_name(vk).eq_ignore_ascii_case(name))
                    .ok_or_else(|| format!("Неизвестная клавиша «{text}»."))?;
                if chord.keys.contains(key) {
                    return Err("Клавиша указана дважды.".into());
                }
                chord.keys.set(key, true);
            }
        }
        chord.checked()
    }

    fn checked(self) -> Result<Self, String> {
        if self == Self::default() {
            return Err("Нажмите хотя бы одну клавишу.".into());
        }
        if self.keys.contains(VK_PACKET) || self.keys.contains(VK_PROCESSKEY) {
            return Err("Выберите физическую клавишу клавиатуры.".into());
        }
        if self.keys.contains(VK_F12)
            || (self.modifiers & MOD_WIN != 0 && self.keys.contains(b'L' as u16))
            || (self.modifiers & (MOD_CONTROL | MOD_ALT) == MOD_CONTROL | MOD_ALT
                && self.keys.contains(VK_DELETE))
        {
            return Err("Это сочетание зарезервировано Windows. Выберите другое.".into());
        }
        Ok(self)
    }

    pub(super) fn native_key(self) -> Option<u16> {
        if self.modifiers & RIGHT_ALT != 0 {
            return None;
        }
        let mut keys = self.keys.iter();
        keys.next().filter(|_| keys.next().is_none())
    }

    fn down(vk: u16) -> bool {
        unsafe { GetAsyncKeyState(i32::from(vk)) < 0 }
    }

    fn matches(self, down: impl Fn(u16) -> bool, exact: bool) -> bool {
        let right_alt = self.modifiers & RIGHT_ALT != 0;
        let mut result = 0;
        for (vk, mask) in [
            // Windows may report an extra left Ctrl for AltGr. Right Ctrl and
            // left Alt remain independent physical modifiers in a Right Alt chord.
            (
                if right_alt { VK_RCONTROL } else { VK_CONTROL },
                MOD_CONTROL,
            ),
            (if right_alt { VK_LMENU } else { VK_MENU }, MOD_ALT),
            (VK_SHIFT, MOD_SHIFT),
            (VK_LWIN, MOD_WIN),
            (VK_RWIN, MOD_WIN),
        ] {
            if down(vk) {
                result |= mask;
            }
        }
        if right_alt && down(VK_RMENU) {
            result |= RIGHT_ALT;
        }
        let matches = if exact {
            result == self.modifiers
        } else {
            result & self.modifiers == self.modifiers
        };
        matches && self.keys.iter().all(down)
    }

    pub(super) fn is_held(self) -> bool {
        self.matches(Self::down, false)
    }

    pub(super) fn is_pressed(self) -> bool {
        self.matches(Self::down, true)
    }

    pub fn conflicts(self, other: Self) -> bool {
        self.modifiers == other.modifiers
            && (self.keys.contains_all(other.keys) || other.keys.contains_all(self.keys))
    }

    pub fn cancellation(dictation: &str, cancel: &str, hold: bool) -> Result<Self, String> {
        let start = Self::parse(dictation)?;
        let mut cancel = Self::parse(cancel)?;
        if hold {
            if cancel
                .native_key()
                .is_some_and(|key| start.keys.contains(key))
            {
                return Err(
                    "Для отмены выберите клавишу, которую не требуется держать для записи.".into(),
                );
            }
            cancel.modifiers |= start.modifiers;
        }
        let extra_cancel_key =
            hold && start.keys == Keys::default() && cancel.keys != Keys::default();
        if cancel.conflicts(start) && !extra_cancel_key {
            return Err(
                "Диктовка и отмена пересекаются. Выберите для отмены другое сочетание.".into(),
            );
        }
        Ok(cancel)
    }
}

#[derive(Default)]
struct CaptureState {
    held: Keys,
    initially_down: Keys,
    candidate: Hotkey,
    finished: bool,
    abandoned: bool,
    native_input: bool,
    last_left_ctrl_down: Option<u32>,
    altgr_ctrl: bool,
}

impl CaptureState {
    fn consume(&mut self, vk: u16, down: bool, time: u32) -> bool {
        // If Windows already received a down event before capture started,
        // let its release through as well; otherwise a modifier could stay stuck.
        let consume = !self.initially_down.contains(vk) && (down || self.held.contains(vk));
        if down {
            self.native_input = true;
        }
        if vk == VK_RMENU && down && !self.held.contains(vk) {
            // An AltGr layout prefixes right Alt with a left Ctrl event with
            // the same timestamp. A Ctrl held independently is a real modifier.
            self.altgr_ctrl = self.last_left_ctrl_down == Some(time);
        }
        self.last_left_ctrl_down = (vk == VK_LCONTROL && down).then_some(time);
        self.event(vk, down);
        if !down && matches!(vk, VK_RMENU | VK_LCONTROL) {
            self.altgr_ctrl = false;
        }
        if !down {
            self.initially_down.set(vk, false);
        }
        consume
    }

    fn gui_input(&mut self, events: &[egui::Event], modifiers: egui::Modifiers) {
        // Suppressed physical events are authoritative: egui's modifier
        // snapshot cannot reflect keys deliberately consumed by the hook.
        if self.native_input || self.finished {
            return;
        }
        for event in events {
            if let egui::Event::Key {
                key,
                physical_key,
                pressed,
                modifiers,
                repeat: false,
            } = event
                && let Some(vk) = gui_key(*key).or_else(|| physical_key.and_then(gui_key))
            {
                self.gui_modifiers(*modifiers);
                self.event(vk, *pressed);
            }
        }
        self.gui_modifiers(modifiers);
    }

    fn gui_modifiers(&mut self, mods: egui::Modifiers) {
        for (vk, down) in [
            (VK_LCONTROL, mods.ctrl),
            (VK_LMENU, mods.alt),
            (VK_LSHIFT, mods.shift),
        ] {
            self.event(vk, down);
        }
    }

    fn event(&mut self, vk: u16, down: bool) {
        if down == self.held.contains(vk) || self.finished {
            return;
        }
        self.held.set(vk, down);
        if down {
            // Build the simultaneous chord at the last new press, never a history of typing.
            self.candidate = Hotkey::default();
            for key in self.held.iter() {
                if key == VK_LCONTROL && self.altgr_ctrl {
                    continue;
                }
                // Keep intentional left Ctrl + Alt chords compatible with
                // Windows' native Ctrl+Alt registration on both layouts.
                let mask = if key == VK_RMENU && self.held.contains(VK_LCONTROL) && !self.altgr_ctrl
                {
                    MOD_ALT
                } else {
                    modifier(key)
                };
                if mask != 0 {
                    self.candidate.modifiers |= mask;
                } else {
                    self.candidate.keys.set(key, true);
                }
            }
        } else if self.held == Keys::default() && self.candidate != Hotkey::default() {
            self.finished = true;
        }
    }
}

thread_local! { static CAPTURE: RefCell<Option<CaptureState>> = const { RefCell::new(None) }; }
static OWNER: AtomicUsize = AtomicUsize::new(0);

pub(super) fn assigning_in_foreground() -> bool {
    let owner = OWNER.load(Ordering::Acquire);
    owner != 0 && unsafe { GetForegroundWindow() as usize == owner }
}

pub struct KeyCapture {
    hook: HHOOK,
    window: HWND,
    last_frame: Option<u64>,
    // WH_KEYBOARD_LL runs on the installing UI thread and uses its thread-local state.
    _same_thread: PhantomData<Rc<()>>,
}

pub enum CaptureFrame {
    Listening(String),
    Finished(Result<String, String>),
}

impl KeyCapture {
    pub fn begin() -> Result<Self, String> {
        let hwnd = unsafe { GetForegroundWindow() };
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
        if hwnd.is_null() || pid != std::process::id() {
            return Err("Вернитесь в окно настроек и повторите назначение.".into());
        }
        let mut state = CaptureState::default();
        // Windows supplies side-specific modifier events to the hook.
        for vk in 8..255 {
            if !matches!(vk, VK_CONTROL | VK_MENU | VK_SHIFT) && Hotkey::down(vk) {
                state.initially_down.set(vk, true);
            }
        }
        state.held = state.initially_down;
        let hook = unsafe {
            SetWindowsHookExW(
                WH_KEYBOARD_LL,
                Some(key_event),
                GetModuleHandleW(std::ptr::null()),
                0,
            )
        };
        if hook.is_null() {
            return Err(format!(
                "Не удалось начать назначение: {}",
                io::Error::last_os_error()
            ));
        }
        // Some accessibility tools deliver WM_KEY* to the window directly,
        // bypassing low-level hooks and the OS-level modifier state.
        let window = if thread == unsafe { GetCurrentThreadId() }
            && unsafe { SetWindowSubclass(hwnd, Some(window_event), 1, 0) } != 0
        {
            hwnd
        } else {
            null_mut()
        };
        CAPTURE.with(|slot| *slot.borrow_mut() = Some(state));
        OWNER.store(hwnd as usize, Ordering::Release);
        Ok(Self {
            hook,
            window,
            last_frame: None,
            _same_thread: PhantomData,
        })
    }

    pub fn poll(&mut self, ctx: &egui::Context) -> CaptureFrame {
        if !assigning_in_foreground() {
            return CaptureFrame::Finished(Err("Назначение отменено при смене окна.".into()));
        }
        let frame = ctx.cumulative_frame_nr();
        if self
            .last_frame
            .replace(frame)
            .is_some_and(|previous| previous != frame)
        {
            ctx.input(|input| {
                if input.focused {
                    CAPTURE.with(|slot| {
                        if let Some(s) = slot.borrow_mut().as_mut() {
                            s.gui_input(&input.raw.events, input.modifiers);
                        }
                    });
                }
            });
        }
        CAPTURE.with(|slot| {
            let binding = slot.borrow();
            match binding.as_ref() {
                Some(s) if s.abandoned => {
                    CaptureFrame::Finished(Err("Назначение отменено при смене окна.".into()))
                }
                Some(s) if s.finished => {
                    CaptureFrame::Finished(s.candidate.checked().map(|key| key.to_string()))
                }
                Some(s) => CaptureFrame::Listening(s.candidate.to_string()),
                None => CaptureFrame::Finished(Err("Назначение завершено.".into())),
            }
        })
    }
}

impl Drop for KeyCapture {
    fn drop(&mut self) {
        OWNER.store(0, Ordering::Release);
        unsafe {
            if !self.window.is_null() {
                RemoveWindowSubclass(self.window, Some(window_event), 1);
            }
            UnhookWindowsHookEx(self.hook);
        }
        CAPTURE.with(|slot| slot.borrow_mut().take());
    }
}

fn native_event(vk: u32, message: u32, time: u32) -> bool {
    if !(8..255).contains(&vk) {
        return false;
    }
    let down = match message {
        WM_KEYDOWN | WM_SYSKEYDOWN => true,
        WM_KEYUP | WM_SYSKEYUP => false,
        _ => return false,
    };
    CAPTURE.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(state) = slot.as_mut() else {
            return false;
        };
        if !assigning_in_foreground() {
            state.abandoned = true;
            return false;
        }
        if state.abandoned || state.finished {
            return false;
        }
        state.consume(vk as u16, down, time)
    })
}

unsafe extern "system" fn key_event(code: i32, message: WPARAM, data: LPARAM) -> LRESULT {
    if code >= 0 {
        let event = unsafe { &*(data as *const KBDLLHOOKSTRUCT) };
        if native_event(event.vkCode, message as u32, event.time) {
            return 1;
        }
    }
    unsafe { CallNextHookEx(null_mut(), code, message, data) }
}

unsafe extern "system" fn window_event(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if matches!(msg, WM_KEYDOWN | WM_KEYUP | WM_SYSKEYDOWN | WM_SYSKEYUP) {
        let extended = lp & (1 << 24) != 0;
        let vk = match wp as u16 {
            VK_CONTROL if extended => VK_RCONTROL,
            VK_CONTROL => VK_LCONTROL,
            VK_MENU if extended => VK_RMENU,
            VK_MENU => VK_LMENU,
            VK_SHIFT if (lp >> 16) & 0xff == 0x36 => VK_RSHIFT,
            VK_SHIFT => VK_LSHIFT,
            other => other,
        };
        if native_event(u32::from(vk), msg, unsafe { GetMessageTime() } as u32) {
            return 0;
        }
    } else if matches!(msg, WM_CHAR | WM_SYSCHAR | WM_DEADCHAR | WM_SYSDEADCHAR)
        && assigning_in_foreground()
    {
        return 0;
    }
    unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
}

fn gui_key(key: egui::Key) -> Option<u16> {
    use egui::Key::*;
    if (A..=Z).contains(&key) {
        return Some(b'A' as u16 + (key as u16 - A as u16));
    }
    if (Num0..=Num9).contains(&key) {
        return Some(b'0' as u16 + (key as u16 - Num0 as u16));
    }
    if (F1..=F24).contains(&key) {
        return Some(VK_F1 + (key as u16 - F1 as u16));
    }
    Some(match key {
        ArrowDown => VK_DOWN,
        ArrowLeft => VK_LEFT,
        ArrowRight => VK_RIGHT,
        ArrowUp => VK_UP,
        Escape => VK_ESCAPE,
        Tab => VK_TAB,
        Backspace => VK_BACK,
        Enter => VK_RETURN,
        Space => VK_SPACE,
        Insert => VK_INSERT,
        Delete => VK_DELETE,
        Home => VK_HOME,
        End => VK_END,
        PageUp => VK_PRIOR,
        PageDown => VK_NEXT,
        Semicolon | Colon => VK_OEM_1,
        Comma => VK_OEM_COMMA,
        Backslash | Pipe => VK_OEM_5,
        Slash | Questionmark => VK_OEM_2,
        OpenBracket | OpenCurlyBracket => VK_OEM_4,
        CloseBracket | CloseCurlyBracket => VK_OEM_6,
        Backtick => VK_OEM_3,
        Minus => VK_OEM_MINUS,
        Period => VK_OEM_PERIOD,
        Plus | Equals => VK_OEM_PLUS,
        Quote => VK_OEM_7,
        Exclamationmark => b'1' as u16,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn right_alt_is_captured_and_saved_even_when_windows_sends_control() {
        for prefix_ctrl in [false, true] {
            for letter in [false, true] {
                let mut state = CaptureState::default();
                if prefix_ctrl {
                    state.consume(VK_LCONTROL, true, 100);
                }
                state.consume(VK_RMENU, true, 100);
                if letter {
                    state.consume(75, true, 110);
                    state.consume(75, false, 120);
                }
                assert!(!state.finished);
                state.consume(VK_RMENU, false, 130);
                if prefix_ctrl {
                    state.consume(VK_LCONTROL, false, 130);
                }
                assert!(state.finished);
                let label = if letter {
                    "Правый Alt+K"
                } else {
                    "Правый Alt"
                };
                assert_eq!(state.candidate.to_string(), label);
                assert_eq!(Hotkey::parse(label).unwrap(), state.candidate);
                assert!(state.candidate.native_key().is_none());
            }
        }
    }

    #[test]
    fn intentional_control_alt_chord_still_uses_native_registration() {
        let mut state = CaptureState::default();
        state.consume(VK_LCONTROL, true, 10);
        state.consume(VK_RMENU, true, 20);
        state.consume(75, true, 30);
        assert_eq!(state.candidate.to_string(), "Ctrl+Alt+K");
        assert_eq!(state.candidate.native_key(), Some(75));
    }

    #[test]
    fn right_alt_matches_physical_side_and_accepts_cancel_while_held() {
        let start = Hotkey::parse("Правый Alt").unwrap();
        let cancel = Hotkey::cancellation("Правый Alt", "Esc", true).unwrap();
        assert_eq!(cancel.to_string(), "Правый Alt+Esc");
        assert!(cancel.native_key().is_none());
        for held in [
            &[VK_RMENU, VK_MENU][..],
            &[VK_RMENU, VK_LCONTROL, VK_MENU, VK_CONTROL],
        ] {
            assert!(start.matches(|vk| held.contains(&vk), true));
            assert!(!cancel.matches(|vk| held.contains(&vk), true));
            assert!(cancel.matches(|vk| vk == VK_ESCAPE || held.contains(&vk), true));
            assert!(start.matches(|vk| vk == VK_SHIFT || held.contains(&vk), false));
        }
        for held in [
            &[VK_MENU, VK_LMENU][..],
            &[VK_MENU, VK_LMENU, VK_CONTROL, VK_LCONTROL],
            &[],
        ] {
            assert!(!start.matches(|vk| held.contains(&vk), true));
            assert!(!start.matches(|vk| held.contains(&vk), false));
        }
    }

    fn gui_event(key: egui::Key, pressed: bool, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed,
            repeat: false,
            modifiers,
        }
    }

    #[test]
    fn focused_key_messages_preserve_multiple_normal_keys_in_a_single_frame() {
        let mut s = CaptureState::default();
        let none = egui::Modifiers::NONE;
        s.gui_input(
            &[
                gui_event(egui::Key::F7, true, none),
                gui_event(egui::Key::F8, true, none),
                gui_event(egui::Key::F8, false, none),
                gui_event(egui::Key::F7, false, none),
            ],
            none,
        );
        assert_eq!(s.candidate.to_string(), "F7+F8");
        assert!(s.finished);
    }

    #[test]
    fn focused_key_released_before_modifiers_is_not_committed_early() {
        let mut s = CaptureState::default();
        let mods = egui::Modifiers::CTRL | egui::Modifiers::SHIFT;
        s.gui_input(
            &[
                gui_event(egui::Key::F8, true, mods),
                gui_event(egui::Key::F8, false, mods),
            ],
            mods,
        );
        assert!(!s.finished);
        s.gui_input(&[], egui::Modifiers::NONE);
        assert!(s.finished);
        assert_eq!(s.candidate.to_string(), "Ctrl+Shift+F8");
    }

    #[test]
    fn physical_capture_waits_for_real_modifier_release_despite_empty_gui_state() {
        let mut s = CaptureState::default();
        s.consume(VK_RCONTROL, true, 1);
        s.consume(VK_F8, true, 2);
        s.consume(VK_F8, false, 3);
        s.gui_input(&[], egui::Modifiers::NONE);
        assert!(!s.finished);
        s.consume(VK_RCONTROL, false, 4);
        assert!(s.finished);
        assert_eq!(s.candidate.to_string(), "Ctrl+F8");
    }

    #[test]
    fn capture_tracks_simultaneous_keys_and_waits_for_all_releases() {
        let mut s = CaptureState::default();
        for (key, down) in [
            (VK_LCONTROL, true),
            (65, true),
            (65, false),
            (66, true),
            (67, true),
            (66, false),
            (VK_LCONTROL, false),
        ] {
            s.event(key, down);
            assert!(!s.finished);
        }
        s.event(67, false);
        assert!(s.finished);
        assert_eq!(s.candidate.to_string(), "Ctrl+B+C");
    }

    #[test]
    fn displays_round_trip_and_rejects_unavailable_or_ambiguous_values() {
        for text in [
            "F8",
            "Ctrl+Alt+Space",
            "Ctrl+Alt",
            "A+B",
            "Ctrl+Equal+Numpad4",
            "VKDF",
        ] {
            let key = Hotkey::parse(text).unwrap();
            assert_eq!(Hotkey::parse(&key.to_string()).unwrap(), key);
        }
        for text in ["F12", "Win+L", "Ctrl+Alt+Delete", "A+A", "Alt++K"] {
            assert!(Hotkey::parse(text).is_err());
        }
        assert!(
            Hotkey::parse("Ctrl+A")
                .unwrap()
                .conflicts(Hotkey::parse("Ctrl+A+B").unwrap())
        );
    }

    #[test]
    fn delivers_keyup_for_keys_already_down_when_capture_began() {
        let mut state = CaptureState::default();
        state.initially_down.set(VK_RCONTROL, true);
        state.held = state.initially_down;
        assert!(state.consume(65, true, 1));
        assert!(!state.consume(VK_RCONTROL, false, 2));
        assert!(state.consume(65, false, 3));
        assert!(state.finished);
        assert_eq!(state.candidate.to_string(), "Ctrl+A");
    }
}
