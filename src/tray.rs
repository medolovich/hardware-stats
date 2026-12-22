//! The notification area icon and its menu: the overlay itself can't be clicked.

use crate::settings::{CORNERS, INTERVALS_MS, Settings, UNITS};
use std::ptr;
use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub struct Tray {
    data: NOTIFYICONDATAW,
    added: bool,
}

impl Tray {
    pub fn new(hwnd: HWND, callback: u32) -> Self {
        let (cx, cy) = unsafe { (GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON)) };
        let mut tray = Self {
            data: NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP | NIF_SHOWTIP,
                uCallbackMessage: callback,
                hIcon: unsafe { LoadImageW(GetModuleHandleW(ptr::null()), 1 as _, IMAGE_ICON, cx, cy, 0) },
                ..Default::default()
            },
            added: false,
        };
        tray.data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
        tray.set_tip("sys-stats");
        tray.add();
        tray
    }

    /// Can fail while Explorer is starting or busy, so it is repeated until it
    /// works. TaskbarCreated also comes when the DPI changes and the icon is
    /// still there; adding fails then, but modifying doesn't.
    pub fn add(&mut self) {
        unsafe {
            self.added = Shell_NotifyIconW(NIM_ADD, &self.data) != 0 || Shell_NotifyIconW(NIM_MODIFY, &self.data) != 0;
            Shell_NotifyIconW(NIM_SETVERSION, &self.data);
        }
    }

    pub fn ensure_added(&mut self) {
        if !self.added {
            self.add();
        }
    }

    pub fn set_tip(&mut self, tip: &str) {
        let mut text = [0; 128];
        for (to, from) in text[..127].iter_mut().zip(tip.encode_utf16()) {
            *to = from;
        }
        if text != self.data.szTip {
            self.data.szTip = text;
            if self.added {
                unsafe { Shell_NotifyIconW(NIM_MODIFY, &self.data) };
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        unsafe { Shell_NotifyIconW(NIM_DELETE, &self.data) };
    }
}

#[derive(Clone, Copy)]
pub enum Action {
    ToggleVisible,
    Interval(usize),
    Corner(usize),
    Size(usize),
    DimmTemps,
    Autostart,
    InstallDriver,
    Diagnostics,
    Exit,
}

pub struct MenuState {
    pub settings: Settings,
    pub visible: bool,
    /// Whether the shortcut is ours; another program may have taken it.
    pub hotkey: bool,
    pub autostart: bool,
    pub driver_missing: bool,
}

/// Item ids are positions in `actions` plus one; 0 means "dismissed".
#[derive(Default)]
struct Items {
    actions: Vec<Action>,
}

impl Items {
    fn add(&mut self, menu: HMENU, text: &str, checked: bool, action: Action) {
        self.actions.push(action);
        let check = if checked { MF_CHECKED } else { MF_UNCHECKED };
        unsafe { AppendMenuW(menu, MF_STRING | check, self.actions.len(), wide(text).as_ptr()) };
    }

    fn choice<const N: usize>(&mut self, menu: HMENU, title: &str, labels: [&str; N], current: usize, action: fn(usize) -> Action) {
        unsafe {
            let sub = CreatePopupMenu();
            for (i, label) in labels.into_iter().enumerate() {
                self.add(sub, label, i == current, action(i));
            }
            AppendMenuW(menu, MF_POPUP, sub as usize, wide(title).as_ptr());
        }
    }
}

/// Runs its own message loop until the menu closes.
pub fn show_menu(hwnd: HWND, state: &MenuState) -> Option<Action> {
    const INTERVALS: [&str; INTERVALS_MS.len()] = ["0,5 с", "1 с", "2 с"];
    const PLACES: [&str; CORNERS] = ["Слева сверху", "Справа сверху", "Слева снизу", "Справа снизу"];
    const SIZES: [&str; UNITS.len()] = ["Маленький", "Средний", "Большой"];
    let s = &state.settings;
    let mut items = Items::default();
    unsafe {
        let menu = CreatePopupMenu();
        let separator = || AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let toggle = if state.visible { "Скрыть" } else { "Показать" };
        let shortcut = if state.hotkey { "\tCtrl+Alt+Shift+O" } else { "" };
        items.add(menu, &format!("{toggle}{shortcut}"), false, Action::ToggleVisible);
        separator();
        items.choice(menu, "Интервал обновления", INTERVALS, s.interval, Action::Interval);
        items.choice(menu, "Угол экрана", PLACES, s.corner, Action::Corner);
        items.choice(menu, "Размер", SIZES, s.size, Action::Size);
        items.add(menu, "Температура ОЗУ", s.dimm_temps, Action::DimmTemps);
        items.add(menu, "Запускать вместе с Windows", state.autostart, Action::Autostart);
        separator();
        if state.driver_missing {
            items.add(menu, "Установить драйвер датчиков PawnIO…", false, Action::InstallDriver);
        }
        items.add(menu, "Сохранить диагностику", false, Action::Diagnostics);
        separator();
        items.add(menu, "Выход", false, Action::Exit);

        let mut at = POINT::default();
        GetCursorPos(&mut at);
        // Without this pair the menu doesn't close when the user clicks elsewhere.
        SetForegroundWindow(hwnd);
        let id = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON, at.x, at.y, 0, hwnd, ptr::null());
        PostMessageW(hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        items.actions.get((id as usize).wrapping_sub(1)).copied()
    }
}

pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
