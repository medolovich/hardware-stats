//! The overlay window: a click-through layered window that is redrawn only
//! when its picture changes. Everything here runs on the main thread.

use crate::draw::{self, Graph, Row};
use crate::sampler::{self, Command};
use crate::settings::{INTERVALS_MS, Settings, UNITS};
use crate::text;
use crate::tray::{self, Action, MenuState, Tray, wide};
use crate::types::Snapshot;
use crate::{autostart, system};
use std::cell::RefCell;
use std::io;
use std::ptr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::Sender;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Power::{POWERBROADCAST_SETTING, RegisterPowerSettingNotification};
use windows_sys::Win32::System::SystemServices::GUID_CONSOLE_DISPLAY_STATE;
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, RegisterHotKey};
use windows_sys::Win32::UI::Shell::NIN_SELECT;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::w;

const WM_SNAPSHOT: u32 = WM_APP;
const WM_TRAY: u32 = WM_APP + 1;
// Sent messages can arrive in the middle of a call that already borrows APP,
// so they are only noted and handled when these posted ones come up.
const WM_LAYOUT: u32 = WM_APP + 2;
const WM_TRAY_LOST: u32 = WM_APP + 3;
const WM_RESUMED: u32 = WM_APP + 4;
const WM_DISPLAY_POWER: u32 = WM_APP + 5;

/// Enter or Space on the icon; missing from windows-sys.
const NIN_KEYSELECT: u32 = NIN_SELECT + 1;

const TIMER_STALE: usize = 1;
const TIMER_DEVICES: usize = 2;
/// Device and display changes come in bursts; look once after the last one.
const DEVICES_SETTLE_MS: u32 = 3000;

const DRIVER_URL: &str = "https://pawnio.eu";

/// Newest reading not yet shown. A second one replaces it, so nothing queues up.
static LATEST: Mutex<Option<Snapshot>> = Mutex::new(None);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

thread_local! {
    static APP: RefCell<Option<App>> = const { RefCell::new(None) };
}

fn with_app<T>(f: impl FnOnce(&mut App) -> T) -> Option<T> {
    APP.with(|app| app.try_borrow_mut().ok()?.as_mut().map(f))
}

pub fn run() {
    unsafe {
        // Held until the process ends.
        CreateMutexW(ptr::null(), 0, w!(r"Local\sys-stats-overlay"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            return;
        }
        autostart::init();
        let instance = GetModuleHandleW(ptr::null());
        let class = WNDCLASSW { lpfnWndProc: Some(window_proc), hInstance: instance, lpszClassName: w!("sys-stats"), ..Default::default() };
        RegisterClassW(&class);
        let hwnd = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            class.lpszClassName,
            w!("sys-stats"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            instance,
            ptr::null(),
        );
        if hwnd.is_null() {
            return error_box("Не удалось создать окно", &io::Error::last_os_error());
        }
        let taskbar_created = RegisterWindowMessageW(w!("TaskbarCreated"));
        TASKBAR_CREATED.store(taskbar_created, Relaxed);
        // Explorer is not elevated, so its broadcast would be filtered out.
        ChangeWindowMessageFilterEx(hwnd, taskbar_created, MSGFLT_ALLOW, ptr::null_mut());

        let app = App::new(hwnd);
        APP.set(Some(app));
        RegisterPowerSettingNotification(hwnd, &GUID_CONSOLE_DISPLAY_STATE, DEVICE_NOTIFY_WINDOW_HANDLE);
        let hotkey = RegisterHotKey(hwnd, 1, MOD_CONTROL | MOD_ALT | MOD_SHIFT | MOD_NOREPEAT, 'O' as u32) != 0;
        with_app(|app| app.hotkey = hotkey);
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            ptr::null_mut(),
            Some(foreground_changed),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }
}

/// Runs on the sampler thread.
fn publish(hwnd: HWND, snapshot: Snapshot) {
    let mut latest = LATEST.lock().unwrap();
    if latest.replace(snapshot).is_none() && unsafe { PostMessageW(hwnd, WM_SNAPSHOT, 0, 0) } == 0 {
        *latest = None;
    }
}

struct App {
    hwnd: HWND,
    settings: Settings,
    sampler: Sender<Command>,
    tray: Tray,
    canvas: Canvas,
    work_area: RECT,
    dpi: u32,
    last: Snapshot,
    /// Load history of the GPU, CPU and RAM.
    graphs: [Graph; 3],
    /// What the window's pixels say now.
    drawn: Option<[Row; 3]>,
    /// Chosen by the user.
    visible: bool,
    display_on: bool,
    /// Whether the window is shown; it lags `visible` until a fresh reading arrives.
    on_screen: bool,
    menu_open: bool,
    hotkey: bool,
    driver_missing: bool,
}

impl App {
    fn new(hwnd: HWND) -> Self {
        let settings = Settings::load();
        let interval = Duration::from_millis(INTERVALS_MS[settings.interval].into());
        let target = hwnd as usize;
        let (work_area, dpi) = primary_monitor();
        Self {
            hwnd,
            settings,
            sampler: sampler::start(interval, settings.dimm_temps, move |s| publish(target as HWND, s)),
            tray: Tray::new(hwnd, WM_TRAY),
            canvas: Canvas::new(settings.size, dpi),
            work_area,
            dpi,
            last: Snapshot::default(),
            graphs: [Graph::EMPTY; 3],
            drawn: None,
            visible: true,
            display_on: true,
            on_screen: false,
            menu_open: false,
            hotkey: false,
            driver_missing: driver_missing(),
        }
    }

    fn update(&mut self, snapshot: Snapshot) {
        if !(self.visible && self.display_on) {
            return;
        }
        self.last = snapshot;
        for (graph, reading) in self.graphs.iter_mut().zip([snapshot.gpu, snapshot.cpu, snapshot.ram]) {
            graph.push(reading.load);
        }
        self.redraw();
        if !self.on_screen {
            self.on_screen = true;
            unsafe { ShowWindow(self.hwnd, SW_SHOWNOACTIVATE) };
        }
        self.raise();
        self.tray.ensure_added();
        self.update_tip();
    }

    fn redraw(&mut self) {
        let mut graphs = self.graphs.iter();
        let rows = text::lines(&self.last).map(|line| Row { line, graph: *graphs.next().unwrap() });
        if self.drawn.as_ref() != Some(&rows) {
            self.canvas.draw(&rows);
            self.drawn = self.present().then_some(rows);
        }
    }

    /// If the next reading is overdue (a hung driver call, say), dashes replace
    /// the old numbers.
    fn expect_next(&self) {
        let overdue = 3 * INTERVALS_MS[self.settings.interval] + 1500;
        unsafe { SetTimer(self.hwnd, TIMER_STALE, overdue, None) };
    }

    fn present(&self) -> bool {
        let (work, canvas) = (&self.work_area, &self.canvas);
        let gap = 14 * self.dpi as i32 / 96;
        let at = POINT {
            x: if self.settings.corner & 1 == 0 { work.left + gap } else { work.right - gap - canvas.width },
            y: if self.settings.corner & 2 == 0 { work.top + gap } else { work.bottom - gap - canvas.height },
        };
        let size = SIZE { cx: canvas.width, cy: canvas.height };
        let blend = BLENDFUNCTION { BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8 };
        unsafe { UpdateLayeredWindow(self.hwnd, ptr::null_mut(), &at, &size, canvas.dc, &POINT::default(), 0, &blend, ULW_ALPHA) != 0 }
    }

    /// Back above windows that became topmost later, except our own menu.
    fn raise(&self) {
        unsafe {
            if self.on_screen && !self.menu_open && !GetWindow(self.hwnd, GW_HWNDPREV).is_null() {
                SetWindowPos(self.hwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER);
            }
        }
    }

    /// After a change of size, corner, scaling, resolution or taskbar.
    fn layout(&mut self) {
        (self.work_area, self.dpi) = primary_monitor();
        if self.canvas.key != (self.settings.size, self.dpi) {
            self.canvas = Canvas::new(self.settings.size, self.dpi);
        }
        self.drawn = None;
        if self.on_screen {
            self.redraw();
        }
    }

    fn set_shown(&mut self, visible: bool, display_on: bool) {
        let before = self.visible && self.display_on;
        (self.visible, self.display_on) = (visible, display_on);
        let now = visible && display_on;
        if now != before {
            self.send(Command::Pause(!now));
            // The time axis has no room for the pause.
            self.graphs = [Graph::EMPTY; 3];
        }
        if !now && self.on_screen {
            self.on_screen = false;
            unsafe { ShowWindow(self.hwnd, SW_HIDE) };
        }
    }

    fn update_tip(&mut self) {
        self.tray.set_tip(if self.driver_missing && self.last.cpu.temp.is_none() {
            "sys-stats\nНет температуры CPU: не установлен драйвер PawnIO"
        } else {
            "sys-stats"
        });
    }

    /// Picks up a driver installed while the program runs. Called when the
    /// foreground window changes (the installer closing does that), not on a timer.
    fn check_driver(&mut self) {
        if self.driver_missing && !driver_missing() {
            self.driver_missing = false;
            self.send(Command::Reopen);
            self.update_tip();
        }
    }

    fn send(&self, command: Command) {
        let _ = self.sampler.send(command);
    }

    fn change(&mut self, f: impl FnOnce(&mut Settings)) {
        let before = self.settings;
        f(&mut self.settings);
        let now = self.settings;
        if now == before {
            return;
        }
        now.save();
        if now.interval != before.interval {
            self.graphs = [Graph::EMPTY; 3];
            self.send(Command::Interval(Duration::from_millis(INTERVALS_MS[now.interval].into())));
        }
        if now.dimm_temps != before.dimm_temps {
            self.send(Command::DimmTemps(now.dimm_temps));
        }
        if (now.size, now.corner) != (before.size, before.corner) {
            self.layout();
        }
    }
}

/// Memory bitmap for one size and DPI.
struct Canvas {
    key: (usize, u32),
    unit: usize,
    dc: HDC,
    bitmap: HBITMAP,
    pixels: *mut u32,
    width: i32,
    height: i32,
}

impl Canvas {
    fn new(size: usize, dpi: u32) -> Self {
        // Whole pixels only: that keeps a pixel font sharp at any scaling.
        let unit = ((UNITS[size] * dpi + 48) / 96) as usize;
        let (width, height) = draw::size(unit);
        let (width, height) = (width as i32, height as i32);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let dc = CreateCompatibleDC(ptr::null_mut());
            let mut pixels = ptr::null_mut();
            let bitmap = CreateDIBSection(dc, &info, DIB_RGB_COLORS, &mut pixels, ptr::null_mut(), 0);
            assert!(!bitmap.is_null(), "out of GDI memory");
            SelectObject(dc, bitmap);
            Self { key: (size, dpi), unit, dc, bitmap, pixels: pixels.cast(), width, height }
        }
    }

    fn draw(&mut self, rows: &[Row; 3]) {
        unsafe {
            GdiFlush();
            let pixels = std::slice::from_raw_parts_mut(self.pixels, (self.width * self.height) as usize);
            draw::draw(rows, self.unit, pixels);
        }
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        unsafe {
            DeleteDC(self.dc);
            DeleteObject(self.bitmap);
        }
    }
}

fn primary_monitor() -> (RECT, u32) {
    unsafe {
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        GetMonitorInfoW(monitor, &mut info);
        let (mut dpi, mut dpi_y) = (96, 96);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        (info.rcWork, dpi)
    }
}

fn driver_missing() -> bool {
    std::fs::File::open(r"\\?\GLOBALROOT\Device\PawnIO").is_err_and(|e| e.kind() == io::ErrorKind::NotFound)
}

unsafe extern "system" fn foreground_changed(_: HWINEVENTHOOK, _: u32, _: HWND, _: i32, _: i32, _: u32, _: u32) {
    with_app(|app| {
        app.raise();
        app.check_driver();
    });
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let post = |msg, value| unsafe { PostMessageW(hwnd, msg, value, 0) };
    match msg {
        WM_SNAPSHOT => {
            let latest = LATEST.lock().unwrap().take();
            if let Some(snapshot) = latest {
                with_app(|app| {
                    app.update(snapshot);
                    app.expect_next();
                });
            }
        }
        WM_LAYOUT => _ = with_app(App::layout),
        WM_TRAY_LOST => _ = with_app(|app| app.tray.add()),
        WM_RESUMED => _ = with_app(|app| app.send(Command::Reopen)),
        WM_DISPLAY_POWER => _ = with_app(|app| app.set_shown(app.visible, wparam != 0)),
        WM_HOTKEY => _ = with_app(|app| app.set_shown(!app.visible, app.display_on)),
        WM_TRAY => match lparam as u32 & 0xFFFF {
            WM_CONTEXTMENU | NIN_SELECT | NIN_KEYSELECT => open_menu(hwnd),
            _ => {}
        },
        WM_TIMER => {
            unsafe { KillTimer(hwnd, wparam) };
            with_app(|app| match wparam {
                TIMER_STALE => app.update(Snapshot::default()),
                _ => app.send(Command::RecheckGpu),
            });
        }
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            post(WM_LAYOUT, 0);
            unsafe { SetTimer(hwnd, TIMER_DEVICES, DEVICES_SETTLE_MS, None) };
        }
        WM_DEVICECHANGE => {
            unsafe { SetTimer(hwnd, TIMER_DEVICES, DEVICES_SETTLE_MS, None) };
            return 1;
        }
        WM_SETTINGCHANGE if wparam as u32 == SPI_SETWORKAREA => _ = post(WM_LAYOUT, 0),
        WM_POWERBROADCAST => {
            match wparam as u32 {
                PBT_APMRESUMEAUTOMATIC => _ = post(WM_RESUMED, 0),
                PBT_POWERSETTINGCHANGE => {
                    // The only setting registered: 0 off, 1 on, 2 dimmed.
                    let setting = unsafe { &*(lparam as *const POWERBROADCAST_SETTING) };
                    post(WM_DISPLAY_POWER, setting.Data[0] as usize);
                }
                _ => {}
            }
            return 1;
        }
        WM_DESTROY => {
            APP.take();
            unsafe { PostQuitMessage(0) };
        }
        _ if msg == TASKBAR_CREATED.load(Relaxed) && msg != 0 => _ = post(WM_TRAY_LOST, 0),
        _ => return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
    0
}

/// APP must not stay borrowed while a menu or message box pumps messages.
fn open_menu(hwnd: HWND) {
    let state = with_app(|app| {
        app.check_driver();
        app.menu_open = true;
        MenuState { settings: app.settings, visible: app.visible, hotkey: app.hotkey, autostart: autostart::enabled(), driver_missing: app.driver_missing }
    });
    let Some(state) = state else { return };
    let action = tray::show_menu(hwnd, &state);
    with_app(|app| app.menu_open = false);
    match action {
        None => {}
        Some(Action::ToggleVisible) => _ = with_app(|app| app.set_shown(!app.visible, app.display_on)),
        Some(Action::Interval(i)) => _ = with_app(|app| app.change(|s| s.interval = i)),
        Some(Action::Corner(i)) => _ = with_app(|app| app.change(|s| s.corner = i)),
        Some(Action::Size(i)) => _ = with_app(|app| app.change(|s| s.size = i)),
        Some(Action::DimmTemps) => {
            let on = !state.settings.dimm_temps;
            if !on || confirm_dimm_temps() {
                with_app(|app| app.change(|s| s.dimm_temps = on));
            }
        }
        Some(Action::Autostart) => {
            let result = if state.autostart { autostart::disable() } else { autostart::enable() };
            if let Err(e) = result {
                error_box("Не удалось изменить автозапуск", &e);
            }
        }
        Some(Action::InstallDriver) => {
            if let Err(e) = system::open_in_shell(DRIVER_URL) {
                error_box("Не удалось открыть https://pawnio.eu", &e);
            }
        }
        Some(Action::Diagnostics) => save_diagnostics(),
        Some(Action::Exit) => _ = unsafe { DestroyWindow(hwnd) },
    }
}

fn save_diagnostics() {
    static BUSY: AtomicBool = AtomicBool::new(false);
    if BUSY.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        if let Err(e) = crate::save_diagnostics().and_then(system::open_in_shell) {
            error_box("Не удалось сохранить диагностику", &e);
        }
        BUSY.store(false, Relaxed);
    });
}

fn confirm_dimm_temps() -> bool {
    message_box(
        "Для температуры ОЗУ программа будет опрашивать модули памяти по шине SMBus.\n\n\
         Это может конфликтовать с программами управления RGB-подсветкой памяти: \
         если они запущены, лучше их закрыть.\n\nВключить?",
        MB_OKCANCEL | MB_ICONWARNING,
    ) == IDOK
}

fn error_box(what: &str, error: &io::Error) {
    message_box(&format!("{what}.\n\n{error}"), MB_ICONERROR);
}

fn message_box(text: &str, style: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    unsafe { MessageBoxW(ptr::null_mut(), wide(text).as_ptr(), w!("sys-stats"), style | MB_TOPMOST | MB_SETFOREGROUND) }
}
