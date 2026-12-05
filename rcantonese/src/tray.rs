// Spawns r-cantonese-tray.exe (settings pipe, tip repair) and keeps a
// per-process message window. The 中/A button is the langbar item, not a
// notification-area icon. Settings broadcasts (reload, clear-memory) go
// to every host window.

#![allow(dead_code)]

use std::sync::{Mutex, Weak};

use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{GetCurrentProcessId, GetCurrentThreadId};
use windows::Win32::UI::TextServices::{CLSID_TF_ThreadMgr, ITfThreadMgr};
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::globals;
use crate::processor::Processor;

const WM_TRAY_QUIT: u32 = WM_APP + 42; // worker: quit (stale in-process workers)
const WM_TRAY_RELOAD: u32 = WM_APP + 45; // host windows: reload settings.toml
const WM_TRAY_CLEARMEM: u32 = WM_APP + 47; // host windows: delete all learned words
const WM_TRAY_HIDE: u32 = WM_APP + 51; // wParam = pid — IME no longer current
const WM_LANGBAR_REFRESH: u32 = WM_APP + 52; // host windows: deferred langbar icon refresh
const WM_SHOW_SETTINGS_MENU: u32 = WM_APP + 53; // host windows: deferred right-click menu
const WM_DEFERRED_UI: u32 = WM_APP + 54; // host windows: deferred candidate UI-element ops
const WM_OPTIONS_MENU: u32 = WM_APP + 55; // host windows: Ctrl+` seen by the thread hook
const TRAY_WND_CLASS: PCWSTR = w!("RCantoneseTrayIconWnd");
const HOST_WND_CLASS: PCWSTR = w!("RCantoneseTrayHostWnd");
const TRAY_MUTEX_NAME: PCWSTR = w!("Local\\RCantonese.Tray.SingleInstance");

static TRAY: Mutex<TrayState> = Mutex::new(TrayState::new());

// HWND/HANDLE are raw pointers (not Send) — store as isize so the state can
// live in a static Mutex.
struct TrayState {
        host_hwnd: isize,
        shutting_down: bool,
        has_thread_focus: bool,
}

impl TrayState {
        const fn new() -> Self {
                Self {
                        host_hwnd: 0,
                        shutting_down: false,
                        has_thread_focus: false,
                }
        }
}

fn hwnd(raw: isize) -> HWND {
        HWND(raw as *mut std::ffi::c_void)
}

fn raw(hwnd: HWND) -> isize {
        hwnd.0 as isize
}

// ---------------------------------------------------------------------
// Public API — called from the IME's UI thread (TSF callbacks).
// ---------------------------------------------------------------------

/// Called when the IME becomes the active profile in this process. Ensures
/// the host window exists (created on the calling UI thread so messages
/// dispatch into our own message loop), then starts the user-session helper
/// when this thread is the foreground one.
pub fn activate(processor: &Weak<Mutex<Processor>>) {
        let mut tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
        tray.shutting_down = false;
        if tray.host_hwnd == 0 {
                globals::log("tray: activate before create_host_window");
                tray.host_hwnd = raw(create_host_window(processor.clone()));
                globals::log("tray: activate after create_host_window");
        }
        // OnSetThreadFocus only fires on transitions — when the IME activates
        // on an already-focused thread (fresh app, user switches IME on) no
        // event ever arrives. GetForegroundWindow is unreliable here too —
        // the IME picker flyout can be foreground during activation — so ask
        // this thread's own GUI info whether it owns the keyboard focus.
        globals::log("tray: activate before GetGUIThreadInfo");
        tray.has_thread_focus = unsafe {
                let mut gui = GUITHREADINFO::default();
                gui.cbSize = std::mem::size_of::<GUITHREADINFO>() as u32;
                GetGUIThreadInfo(GetCurrentThreadId(), &mut gui).is_ok() && !gui.hwndFocus.is_invalid()
        };
        globals::log("tray: activate after GetGUIThreadInfo");
        globals::log(&format!("tray: activate focus={}", tray.has_thread_focus));
        if tray.has_thread_focus {
                drop(tray);
                show_tray_icon();
        }
}

/// Called on deactivation: tears the host window down.
pub fn deactivate() {
        let mut tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
        tray.shutting_down = true;
        tray.has_thread_focus = false;
        if tray.host_hwnd != 0 {
                unsafe {
                        let _ = DestroyWindow(hwnd(tray.host_hwnd));
                }
                tray.host_hwnd = 0;
        }
        drop(tray);
        hide_tray_icon();
}

/// Called from ITfThreadFocusSink::OnSetThreadFocus — this thread's IME
/// instance is now the foreground input method, so start the helper.
pub fn thread_focus_gained() {
        let mut tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
        tray.has_thread_focus = true;
        globals::log("tray: focus gained");
        drop(tray);
        show_tray_icon();
}

/// Called from ITfThreadFocusSink::OnKillThreadFocus — the foreground moved
/// to another thread. The helper process stays up; this only drops the
/// per-thread "we are focused" flag.
pub fn thread_focus_lost() {
        let mut tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
        tray.has_thread_focus = false;
        globals::log("tray: focus lost");
        drop(tray);
        hide_tray_icon();
}

/// Called from the langbar's compartment sink OnChange — which fires inside
/// ITfCompartment::SetValue's synchronous broadcast. Touching TSF there
/// (OnUpdate → GetIcon → GetValue) deadlocks some apps, so the work is
/// deferred to a per-thread message-only window: it runs back on the same
/// thread (COM objects stay in their apartment) once SetValue returns.
pub fn post_langbar_refresh(item_ptr: usize) {
        let target = REFRESH_HWND.with(|h| {
                if h.get() == 0 {
                        h.set(raw(create_refresh_window()));
                }
                h.get()
        });
        if target != 0 {
                unsafe {
                        let _ = PostMessageW(Some(hwnd(target)), WM_LANGBAR_REFRESH, WPARAM(item_ptr), LPARAM(0));
                }
        }
}

/// Same deferral for the right-click menu — the modal TrackPopupMenuEx must
/// run AFTER the click's button-up has been consumed, or it treats the
/// button-up as a click-away and dismisses instantly. Posting to the
/// refresh window keeps it on the owning UI thread (real message loop,
/// real focus rights) while letting the click finish processing first.
pub fn post_settings_menu(item_ptr: usize, x: i32, y: i32) {
        let target = REFRESH_HWND.with(|h| {
                if h.get() == 0 {
                        h.set(raw(create_refresh_window()));
                }
                h.get()
        });
        if target != 0 {
                let lp = ((x as u16 as u32) | ((y as u16 as u32) << 16)) as isize;
                unsafe {
                        let _ = PostMessageW(Some(hwnd(target)), WM_SHOW_SETTINGS_MENU, WPARAM(item_ptr), LPARAM(lp));
                }
        }
}

/// Deferred candidate-UI ops (BeginUIElement/UpdateUIElement/EndUIElement).
/// Those calls synchronously notify the app's ITfUIElementSink, and apps
/// like Chromium probe the document inside the sink — which deadlocks if we
/// call them while holding the edit-session doc lock. Replayed by the same
/// per-thread message window the langbar deferral uses.
/// Start and Sticky Notes often eat Ctrl+` before the key sink. The thread
/// hook posts here; the window proc opens the menu outside the hook.
pub fn post_options_menu() {
        let target = REFRESH_HWND.with(|h| {
                if h.get() == 0 {
                        h.set(raw(create_refresh_window()));
                }
                h.get()
        });
        if target != 0 {
                unsafe {
                        let _ = PostMessageW(Some(hwnd(target)), WM_OPTIONS_MENU, WPARAM(0), LPARAM(0));
                }
        }
}

pub fn post_deferred_ui() {
        let target = REFRESH_HWND.with(|h| {
                if h.get() == 0 {
                        h.set(raw(create_refresh_window()));
                }
                h.get()
        });
        if target != 0 {
                unsafe {
                        let _ = PostMessageW(Some(hwnd(target)), WM_DEFERRED_UI, WPARAM(0), LPARAM(0));
                }
        }
}

thread_local! {
        static REFRESH_HWND: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

const REFRESH_WND_CLASS: PCWSTR = w!("RCantoneseRefreshWnd");

fn create_refresh_window() -> HWND {
        unsafe {
                let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
                let mut wc = WNDCLASSEXW::default();
                wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
                wc.lpfnWndProc = Some(refresh_wnd_proc);
                wc.hInstance = instance;
                wc.lpszClassName = REFRESH_WND_CLASS;
                let _ = RegisterClassExW(&wc);
                CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        REFRESH_WND_CLASS,
                        PCWSTR::null(),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        Some(HWND_MESSAGE),
                        None,
                        Some(instance),
                        None,
                )
                .unwrap_or_default()
        }
}

unsafe extern "system" fn refresh_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
                if msg == WM_LANGBAR_REFRESH {
                        return globals::guarded_value("langbar refresh", LRESULT(0), || {
                                crate::langbar::deferred_refresh(wparam.0);
                                LRESULT(0)
                        });
                }
                if msg == WM_SHOW_SETTINGS_MENU {
                        return globals::guarded_value("settings menu", LRESULT(0), || {
                                let x = (lparam.0 as u16) as i16 as i32;
                                let y = ((lparam.0 >> 16) as u16) as i16 as i32;
                                crate::langbar::deferred_settings_menu(wparam.0, x, y);
                                LRESULT(0)
                        });
                }
                if msg == WM_DEFERRED_UI {
                        return globals::guarded_value("deferred ui ops", LRESULT(0), || {
                                crate::candidate::run_deferred_ui_ops();
                                LRESULT(0)
                        });
                }
                if msg == WM_OPTIONS_MENU {
                        return globals::guarded_value("options menu", LRESULT(0), || {
                                crate::keys::open_options_from_focus();
                                LRESULT(0)
                        });
                }
                DefWindowProcW(hwnd, msg, wparam, lparam)
        }
}

/// Make sure the user-session helper is running while this thread has focus.
/// The langbar item draws 中/A itself; this no longer updates a tray icon.
pub fn update_mode(_is_zh: bool) {
        let focused = {
                let tray = TRAY.lock().unwrap_or_else(|e| e.into_inner());
                tray.host_hwnd != 0 && tray.has_thread_focus
        };
        if focused {
                show_tray_icon();
        }
}

// ---------------------------------------------------------------------
// Tray exe lifecycle + messaging.
// ---------------------------------------------------------------------

/// Post a message to the tray exe's window if it exists.
fn post_to_tray(msg: u32, wparam: WPARAM, lparam: LPARAM) {
        if let Some(w) = find_tray_window() {
                unsafe {
                        let _ = PostMessageW(Some(w), msg, wparam, lparam);
                }
        }
}

/// Find a tray window that is genuinely owned by r-cantonese-tray.exe.
/// Caches the verified HWND so focus switches and mode updates avoid a
/// full-desktop EnumWindows + OpenProcess scan; falls back to EnumWindows
/// only when the cached window is gone or recycled.
fn find_tray_window() -> Option<HWND> {
        use std::sync::atomic::{AtomicIsize, Ordering};
        static CACHED_TRAY_HWND: AtomicIsize = AtomicIsize::new(0);

        let cached = CACHED_TRAY_HWND.load(Ordering::Relaxed);
        if cached != 0 {
                let w = hwnd(cached);
                unsafe {
                        if IsWindow(Some(w)).as_bool() {
                                let mut class = [0u16; 64];
                                let n = GetClassNameW(w, &mut class) as usize;
                                if n == "RCantoneseTrayIconWnd".len()
                                        && class[..n].iter().copied().eq("RCantoneseTrayIconWnd".encode_utf16())
                                {
                                        return Some(w);
                                }
                        }
                }
                CACHED_TRAY_HWND.store(0, Ordering::Relaxed);
        }

        unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> BOOL {
                let hwnds = unsafe { &mut *(lparam.0 as *mut Vec<isize>) };
                let mut class = [0u16; 64];
                let n = unsafe { GetClassNameW(hwnd, &mut class) } as usize;
                if n == "RCantoneseTrayIconWnd".len()
                        && class[..n].iter().copied().eq("RCantoneseTrayIconWnd".encode_utf16())
                {
                        hwnds.push(hwnd.0 as isize);
                }
                BOOL(1)
        }
        let mut hwnds: Vec<isize> = Vec::new();
        unsafe {
                let _ = EnumWindows(Some(collect), LPARAM(&mut hwnds as *mut Vec<isize> as isize));
        }
        let mut stale = Vec::new();
        let mut found = None;
        for h in hwnds {
                let w = hwnd(h);
                let mut pid = 0u32;
                unsafe {
                        GetWindowThreadProcessId(w, Some(&mut pid));
                }
                let name = process_name(pid);
                if name.eq_ignore_ascii_case("r-cantonese-tray.exe") {
                        found = Some(w);
                } else if name.starts_with("pid:") {
                        // OpenProcess failed (usually an elevated tray.exe seen
                        // from a Medium-IL host): treat as an active tray so we
                        // don't spam WM_TRAY_QUIT or spawn a duplicate.
                        if found.is_none() {
                                found = Some(w);
                        }
                } else {
                        stale.push(w);
                }
        }
        if let Some(w) = found {
                CACHED_TRAY_HWND.store(raw(w), Ordering::Relaxed);
        }
        // Stale in-process workers: tell them to quit — they can never host
        // the icon properly and they shadow the real tray window. Once per
        // hwnd: a worker that can't die (packaged hosts can't even OpenProcess
        // it) would otherwise be re-logged and re-posted on every call.
        static STALE_QUIT_POSTED: Mutex<std::collections::BTreeSet<isize>> = Mutex::new(std::collections::BTreeSet::new());
        for w in stale {
                if !STALE_QUIT_POSTED.lock().unwrap_or_else(|e| e.into_inner()).insert(w.0 as isize) {
                        continue;
                }
                let mut pid = 0u32;
                unsafe {
                        GetWindowThreadProcessId(w, Some(&mut pid));
                }
                globals::log_error(&format!("tray: stale in-process worker pid={} proc={} — quitting", pid, process_name(pid)));
                unsafe {
                        let _ = PostMessageW(Some(w), WM_TRAY_QUIT, WPARAM(0), LPARAM(0));
                }
        }
        found
}

/// True when an `r-cantonese-tray.exe` instance already owns the session-local
/// single-instance mutex (including while it is still starting up, or when it
/// runs at a higher integrity level where OpenMutex returns ACCESS_DENIED).
fn tray_mutex_exists() -> bool {
        use windows::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_ACCESS_RIGHTS};
        const SYNCHRONIZE: SYNCHRONIZATION_ACCESS_RIGHTS = SYNCHRONIZATION_ACCESS_RIGHTS(0x0010_0000);
        unsafe {
                match OpenMutexW(SYNCHRONIZE, false, TRAY_MUTEX_NAME) {
                        Ok(h) => {
                                let _ = CloseHandle(h);
                                true
                        }
                        Err(_) => GetLastError() == ERROR_ACCESS_DENIED,
                }
        }
}

/// Start the user-session helper if it is not already running. Never block
/// the host app's UI thread waiting for it.
fn show_tray_icon() {
        // Never spawn the user-session helper from an elevated host: doing so
        // inherits a High-IL admin token, which then runs ensure_input_tip in
        // the elevated context and cannot be inspected by Medium-IL hosts.
        if crate::register::is_process_elevated() {
                return;
        }
        if find_tray_window().is_some() || tray_mutex_exists() {
                return;
        }
        // One spawn attempt per process — packaged hosts (appcontainer) can
        // never CreateProcess, so retrying on every focus churned the log.
        static SPAWN_ATTEMPTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if SPAWN_ATTEMPTED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                return;
        }
        std::thread::spawn(move || {
                if !spawn_tray_exe() {
                        return;
                }
                for _ in 0..20 {
                        std::thread::sleep(std::time::Duration::from_millis(100));
                        if find_tray_window().is_some() {
                                return;
                        }
                }
                globals::log_error("tray: tray.exe window never appeared");
        });
}

fn hide_tray_icon() {
        let my_pid = unsafe { GetCurrentProcessId() };
        post_to_tray(WM_TRAY_HIDE, WPARAM(my_pid as usize), LPARAM(0));
}

/// Spawn r-cantonese-tray.exe from beside the DLL. Caller is a background
/// thread — the IME's UI thread never blocks on this.
fn spawn_tray_exe() -> bool {
        let Some(exe) = tray_exe_path() else {
                globals::log_error("tray: r-cantonese-tray.exe path unavailable");
                return false;
        };
        if !std::path::Path::new(&exe).exists() {
                globals::log_error(&format!("tray: {} missing", exe));
                return false;
        }
        let mut cmd: Vec<u16> = format!("\"{}\"", exe).encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
                let mut si = windows::Win32::System::Threading::STARTUPINFOW::default();
                si.cb = std::mem::size_of::<windows::Win32::System::Threading::STARTUPINFOW>() as u32;
                let mut pi = windows::Win32::System::Threading::PROCESS_INFORMATION::default();
                let ok = windows::Win32::System::Threading::CreateProcessW(
                        PCWSTR::null(),
                        Some(windows::core::PWSTR(cmd.as_mut_ptr())),
                        None,
                        None,
                        false,
                        windows::Win32::System::Threading::CREATE_NO_WINDOW,
                        None,
                        PCWSTR::null(),
                        &mut si,
                        &mut pi,
                );
                if let Ok(()) = ok {
                        let _ = windows::Win32::Foundation::CloseHandle(pi.hProcess);
                        let _ = windows::Win32::Foundation::CloseHandle(pi.hThread);
                        globals::log("tray: spawned r-cantonese-tray.exe");
                        true
                } else {
                        globals::log_error("tray: CreateProcess failed");
                        false
                }
        }
}

/// Best-effort image name for a pid ("notepad.exe"), for diagnostics and for
/// telling a real tray.exe window apart from a stale in-process worker.
fn process_name(pid: u32) -> String {
        unsafe {
                let Ok(h) = windows::Win32::System::Threading::OpenProcess(
                        windows::Win32::System::Threading::PROCESS_QUERY_LIMITED_INFORMATION,
                        false,
                        pid,
                ) else {
                        return format!("pid:{pid}");
                };
                let mut buf = [0u16; 260];
                let mut len = buf.len() as u32;
                let name = if windows::Win32::System::Threading::QueryFullProcessImageNameW(
                        h,
                        windows::Win32::System::Threading::PROCESS_NAME_FORMAT(0),
                        windows::core::PWSTR(buf.as_mut_ptr()),
                        &mut len,
                )
                .is_ok()
                {
                        String::from_utf16_lossy(&buf[..len as usize])
                } else {
                        String::new()
                };
                let _ = windows::Win32::Foundation::CloseHandle(h);
                name.rsplit('\\').next().unwrap_or("?").to_string()
        }
}

/// r-cantonese-tray.exe sits beside the registered DLL in dev; on a real
/// install the DLL lives in System32 while the tray ships in the install
/// dir — look beside the dll first, then %ProgramFiles%\R-Cantonese.
fn tray_exe_path() -> Option<String> {
        globals::installed_file_path("r-cantonese-tray.exe")
                .map(|p| p.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------
// Host window — one per process, created on the IME's UI thread. Receives
// click/menu forwards from the tray exe and from local broadcasts.
// ---------------------------------------------------------------------

fn create_host_window(processor: Weak<Mutex<Processor>>) -> HWND {
        unsafe {
                let instance: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
                let mut wc = WNDCLASSEXW::default();
                wc.cbSize = std::mem::size_of::<WNDCLASSEXW>() as u32;
                wc.lpfnWndProc = Some(host_wnd_proc);
                wc.hInstance = instance;
                wc.lpszClassName = HOST_WND_CLASS;
                let _ = RegisterClassExW(&wc);
                let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        HOST_WND_CLASS,
                        PCWSTR::null(),
                        WS_POPUP,
                        0,
                        0,
                        0,
                        0,
                        None,
                        None,
                        Some(instance),
                        None,
                );
                let hwnd = hwnd.unwrap_or_default();
                if !hwnd.is_invalid() {
                        let weak = Box::new(processor);
                        // `as _`: SetWindowLongPtrW takes isize on x64 but
                        // i32 on x86.
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, Box::into_raw(weak) as _);
                } else {
                        globals::log_error("tray: host window creation failed — tray menu/clicks unavailable");
                }
                hwnd
        }
}

fn host_processor(hwnd: HWND) -> Option<std::sync::Arc<Mutex<Processor>>> {
        unsafe {
                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Weak<Mutex<Processor>>;
                if ptr.is_null() {
                        return None;
                }
                (*ptr).upgrade()
        }
}

unsafe extern "system" fn host_wnd_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        unsafe {
                match msg {
                        WM_TRAY_RELOAD => {
                                // Broadcast by the config center after writing
                                // settings.toml — reload and apply.
                                globals::guarded_value("tray reload", LRESULT(0), || {
                                        crate::config::invalidate_cache();
                                        if let Some(processor) = host_processor(hwnd) {
                                                if let Ok(thread_mgr) = windows::Win32::System::Com::CoCreateInstance::<Option<_>, ITfThreadMgr>(
                                                        &CLSID_TF_ThreadMgr,
                                                        None,
                                                        windows::Win32::System::Com::CLSCTX_INPROC_SERVER,
                                                ) {
                                                        if let Ok(mut p) = processor.lock() {
                                                                p.apply_persisted_settings(&thread_mgr);
                                                        }
                                                }
                                        }
                                        LRESULT(0)
                                })
                        }
                        WM_TRAY_CLEARMEM => {
                                // Config-center "clear learning" — wipe the
                                // learned-word table in this process.
                                globals::guarded_value("tray clearmem", LRESULT(0), || {
                                        if let Some(processor) = host_processor(hwnd) {
                                                if let Ok(p) = processor.lock() {
                                                        if let Ok(mem) = p.memory.lock() {
                                                                let _ = mem.delete_all();
                                                        }
                                                }
                                        }
                                        LRESULT(0)
                                })
                        }
                        WM_NCDESTROY => {
                                let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Weak<Mutex<Processor>>;
                                if !ptr.is_null() {
                                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                                        drop(Box::from_raw(ptr as *mut Weak<Mutex<Processor>>));
                                }
                                DefWindowProcW(hwnd, msg, wparam, lparam)
                        }
                        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
                }
        }
}

// ---------------------------------------------------------------------
// Settings broadcasts — called by the config center (or any process).
// ---------------------------------------------------------------------

/// Broadcast a settings reload to every active IME host window.
pub fn broadcast_reload() {
        broadcast_to_hosts(WM_TRAY_RELOAD, WPARAM(0), LPARAM(0));
}

/// Broadcast a clear-learned-words request to every active IME host window.
pub fn broadcast_clear_memory() {
        broadcast_to_hosts(WM_TRAY_CLEARMEM, WPARAM(0), LPARAM(0));
}

fn broadcast_to_hosts(msg: u32, wparam: WPARAM, lparam: LPARAM) {
        unsafe {
                let _ = EnumWindows(
                        Some(enum_hosts_proc),
                        LPARAM(&((msg, wparam, lparam)) as *const _ as isize),
                );
        }
}

unsafe extern "system" fn enum_hosts_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
                let (msg, wparam, inner) = *(lparam.0 as *const (u32, WPARAM, LPARAM));
                let mut class = [0u16; 64];
                let len = GetClassNameW(hwnd, &mut class) as usize;
                if len > 0 && String::from_utf16_lossy(&class[..len]) == "RCantoneseTrayHostWnd" {
                        let _ = PostMessageW(Some(hwnd), msg, wparam, inner);
                }
                BOOL(1)
        }
}
