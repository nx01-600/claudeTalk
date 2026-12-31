//! Getting the text where it belongs (voice-input/inject.py).
//!
//! Clipboard + one simulated Ctrl+V: atomic and Unicode-safe, where typing
//! key by key could land half the text in another window. The text is
//! always left on the clipboard as a safety net.
//!
//! For "Oye Claude" (and dictations started on the desktop) the text goes
//! to the last Claude Code session wherever the focus is: first by writing
//! key events straight into that claude.exe's console input buffer (no
//! focus change at all, works behind a fullscreen game and in any
//! terminal); if that fails, by jumping to the terminal kept fully
//! transparent, finding the tab, pasting, and putting everything back.

use std::sync::Mutex;
use std::thread::sleep;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING};
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::DataExchange::*;
use windows_sys::Win32::System::Memory::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use windows_sys::Win32::Graphics::Gdi::{RedrawWindow, RDW_ALLCHILDREN, RDW_FRAME, RDW_INVALIDATE};

const VK_CONTROL_: u16 = 0x11;
const VK_SHIFT_: u16 = 0x10;
const VK_MENU_: u16 = 0x12;
const VK_LWIN_: u16 = 0x5B;
const VK_V: u16 = 0x56;
const VK_RETURN_: u16 = 0x0D;
const VK_TAB_: u16 = 0x09;
const ENTER_DELAY: Duration = Duration::from_millis(80);
const PASTE_DELAY_BEFORE: Duration = Duration::from_millis(30);
const PASTE_DELAY_AFTER: Duration = Duration::from_millis(150);
const FOCUS_WAIT: Duration = Duration::from_millis(400);
const TAB_WAIT: Duration = Duration::from_millis(400);
const MAX_TABS: usize = 15;
const CONSOLE_ENTER_DELAY: Duration = Duration::from_millis(250);
const CF_UNICODETEXT_: u32 = 13;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

pub fn foreground() -> HWND {
    unsafe { GetForegroundWindow() }
}

fn key_down(vk: u16) -> bool {
    crate::hotkey::is_key_down(vk)
}

/// Several key events in ONE SendInput call, so no physical key sneaks in
/// the middle. Returns how many Windows accepted (0 = rejected, e.g. UIPI
/// when the target runs elevated): the only signal a paste won't arrive.
fn send_keys(events: &[(u16, bool)]) -> u32 {
    let inputs: Vec<INPUT> = events
        .iter()
        .map(|&(vk, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT { wVk: vk, wScan: 0, dwFlags: if up { KEYEVENTF_KEYUP } else { 0 }, time: 0, dwExtraInfo: 0 },
            },
        })
        .collect();
    unsafe { SendInput(inputs.len() as u32, inputs.as_ptr(), std::mem::size_of::<INPUT>() as i32) }
}

fn send_ctrl_v() -> u32 {
    send_keys(&[(VK_CONTROL_, false), (VK_V, false), (VK_V, true), (VK_CONTROL_, true)])
}

/// A second tap of Ctrl+Shift+Space fires the paste while Shift is often
/// still held: the app would get Ctrl+Shift+V (not paste in many apps).
/// Waits for Shift/Alt/Win to be released, else sends synthetic key-ups.
fn wait_modifiers_released() {
    let stray = [VK_SHIFT_, VK_MENU_, VK_LWIN_];
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline {
        if !stray.iter().any(|&k| key_down(k)) {
            return;
        }
        sleep(Duration::from_millis(20));
    }
    let ups: Vec<(u16, bool)> = stray.iter().filter(|&&k| key_down(k)).map(|&k| (k, true)).collect();
    send_keys(&ups);
}

pub fn window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        let mut buf = vec![0u16; len as usize + 1];
        let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }
}

fn class_name(hwnd: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(hwnd, buf.as_mut_ptr(), 256) };
    String::from_utf16_lossy(&buf[..n.max(0) as usize])
}

fn process_path(pid: u32) -> String {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return String::new();
        }
        let mut buf = [0u16; 1024];
        let mut size = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut size);
        CloseHandle(h);
        if ok == 0 {
            String::new()
        } else {
            String::from_utf16_lossy(&buf[..size as usize])
        }
    }
}

fn describe(hwnd: HWND) -> String {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    let exe = process_path(pid).rsplit('\\').next().unwrap_or("?").to_string();
    let mut elevated = "?".to_string();
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if !h.is_null() {
            let mut token: HANDLE = std::ptr::null_mut();
            if windows_sys::Win32::System::Threading::OpenProcessToken(h, TOKEN_QUERY, &mut token) != 0 {
                let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
                let mut ret = 0u32;
                if GetTokenInformation(token, TokenElevation, (&mut e as *mut TOKEN_ELEVATION).cast(), 4, &mut ret) != 0 {
                    elevated = if e.TokenIsElevated != 0 { "yes" } else { "no" }.into();
                }
                CloseHandle(token);
            } else if GetLastError() == ERROR_ACCESS_DENIED {
                elevated = "yes (token access denied: runs with higher privileges than this daemon)".into();
            }
            CloseHandle(h);
        }
    }
    format!("hwnd={hwnd:?} title={:?} exe={exe} elevated={elevated}", window_title(hwnd))
}

fn self_is_admin() -> bool {
    #[link(name = "shell32")]
    extern "system" {
        fn IsUserAnAdmin() -> i32;
    }
    unsafe { IsUserAnAdmin() != 0 }
}

/// OpenClipboard fails while another process holds it (clipboard history,
/// managers); it's usually a moment, so retry.
fn open_clipboard() -> bool {
    for _ in 0..10 {
        if unsafe { OpenClipboard(std::ptr::null_mut()) } != 0 {
            return true;
        }
        sleep(Duration::from_millis(20));
    }
    false
}

pub fn set_clipboard(text: &str) -> bool {
    let data: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let h = GlobalAlloc(GMEM_MOVEABLE, data.len() * 2);
        if h.is_null() {
            return false;
        }
        let p = GlobalLock(h) as *mut u16;
        std::ptr::copy_nonoverlapping(data.as_ptr(), p, data.len());
        GlobalUnlock(h);
        if !open_clipboard() {
            println!("[clipboard] OpenClipboard failed while writing, text lost");
            GlobalFree(h);
            return false;
        }
        EmptyClipboard();
        let ok = !SetClipboardData(CF_UNICODETEXT_, h as HANDLE).is_null();
        CloseClipboard();
        if !ok {
            println!("[clipboard] SetClipboardData failed, text lost");
            GlobalFree(h);
        }
        return ok;
    }
}

/// Pastes only if the window focused when recording started is still in
/// front. The text is left on the clipboard either way.
pub fn paste_if_focus_unchanged(text: &str, expected: HWND, topic: Option<&str>, press_enter: bool) -> bool {
    if !set_clipboard(text) {
        return false; // Ctrl+V would paste (and Enter send) whatever was there before
    }
    let current = foreground();
    // a terminal keeps its window when you switch tabs: the tab must be the same
    if current != expected || topic.is_some_and(|t| claude_topic(current).as_deref() != Some(t)) {
        println!("[diag] focus changed: expected {} / current {}", describe(expected), describe(current));
        return false;
    }
    wait_modifiers_released();
    sleep(PASTE_DELAY_BEFORE);
    if foreground() != expected || topic.is_some_and(|t| claude_topic(expected).as_deref() != Some(t)) {
        println!("[diag] focus or tab changed while waiting; not pasted");
        return false;
    }
    let mods = format!(
        "shift={} ctrl={} alt={} win={}",
        key_down(VK_SHIFT_),
        key_down(VK_CONTROL_),
        key_down(VK_MENU_),
        key_down(VK_LWIN_)
    );
    let sent = send_ctrl_v();
    sleep(PASTE_DELAY_AFTER);
    println!(
        "[diag] target {} | daemon_admin={} | modifiers at paste: {mods} | SendInput accepted {sent}/4 events",
        describe(expected),
        self_is_admin()
    );
    if sent < 4 {
        println!("[diag] SendInput rejected events (GetLastError={})", unsafe { GetLastError() });
    }
    if sent == 4 && press_enter {
        // a long paste takes Claude Code longer to absorb; an early Enter is lost
        sleep(enter_delay(ENTER_DELAY, text));
        if foreground() == expected {
            let n = send_keys(&[(VK_RETURN_, false), (VK_RETURN_, true)]);
            if n < 2 {
                println!("[diag] Enter rejected by SendInput ({n}/2 events)");
            }
        } else {
            println!("[diag] focus changed before Enter; not sent");
        }
    }
    sent == 4
}

/// Where a keyboard dictation's text goes (`paste_to`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum PasteTo {
    /// Into the window it started in if that is still in front, else only
    /// the clipboard (the behavior before the setting existed).
    Auto,
    /// Into the window it started in, bringing it back if needed.
    Start,
    /// Into whatever window is in front when the text is ready.
    Current,
    /// Never pasted: only the clipboard.
    Clipboard,
}

impl PasteTo {
    pub fn parse(v: &str) -> Self {
        match v {
            "start" => Self::Start,
            "current" => Self::Current,
            "clipboard" => Self::Clipboard,
            _ => Self::Auto,
        }
    }
}

/// claudeTalk's own windows (the gear panel) take no dictation.
fn is_own(hwnd: HWND) -> bool {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
    pid == std::process::id()
}

/// `paste_to = current`: pastes into the window in front right now.
pub fn paste_into_current(text: &str, press_enter: bool) -> bool {
    let current = foreground();
    if is_shell_surface(current) || is_own(current) {
        println!("[diag] current window takes no text ({}); text left on the clipboard", describe(current));
        set_clipboard(text);
        return false;
    }
    paste_if_focus_unchanged(text, current, claude_topic(current).as_deref(), press_enter)
}

/// `paste_to = start` for a window that is not Claude Code: brings it back,
/// pastes, and returns the focus to where the user is now.
pub fn paste_back_into(text: &str, hwnd: HWND, press_enter: bool) -> bool {
    if !set_clipboard(text) {
        return false;
    }
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        println!("[diag] the start window is gone; text left on the clipboard");
        return false;
    }
    let previous = foreground();
    if previous != hwnd && !focus(hwnd) {
        println!("[diag] could not bring {} back to the front", describe(hwnd));
        return false;
    }
    let ok = paste_if_focus_unchanged(text, hwnd, None, press_enter);
    sleep(ENTER_DELAY); // the Enter must land before the focus moves away
    if !previous.is_null() && previous != hwnd && unsafe { IsWindow(previous) } != 0 {
        focus(previous);
    }
    ok
}

/// `base` plus 1 ms per 8 characters (capped at 800 ms): the longer the text,
/// the longer Claude Code needs before it takes an Enter as "submit".
fn enter_delay(base: Duration, text: &str) -> Duration {
    base + Duration::from_millis((text.chars().count() as u64 / 8).min(800))
}

// --- Claude Code windows ------------------------------------------------------

/// Claude Code titles its terminal "<glyph> <topic>" (✳ idle, animated
/// symbols while working): Unicode categories So, Sm, Po, like v0.5.
fn is_title_glyph(c: char) -> bool {
    use unicode_general_category::{get_general_category, GeneralCategory::*};
    matches!(get_general_category(c), OtherSymbol | MathSymbol | OtherPunctuation)
}

pub fn topic_from_title(title: &str) -> Option<String> {
    let t = title.trim();
    let mut chars = t.chars();
    let first = chars.next()?;
    let second = chars.next();
    if t.chars().count() > 2 && second == Some(' ') && is_title_glyph(first) {
        return Some(chars.as_str().trim().to_string());
    }
    if t.contains("Claude Code") {
        return Some(t.to_string());
    }
    None
}

pub fn claude_topic(hwnd: HWND) -> Option<String> {
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        return None;
    }
    topic_from_title(&window_title(hwnd))
}

pub fn is_claude_window(hwnd: HWND) -> bool {
    claude_topic(hwnd).is_some()
}

/// Desktop and taskbars: focus lands there and a Ctrl+V "succeeds" into
/// nothing.
pub fn is_shell_surface(hwnd: HWND) -> bool {
    if hwnd.is_null() {
        return true;
    }
    matches!(class_name(hwnd).as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd")
}

/// Front-most visible window showing Claude Code (EnumWindows walks in
/// z-order), as (hwnd, topic).
pub fn find_claude_window() -> (HWND, Option<String>) {
    unsafe extern "system" fn visit(hwnd: HWND, lp: LPARAM) -> windows_sys::core::BOOL {
        let out = &mut *(lp as *mut (HWND, Option<String>));
        if IsWindowVisible(hwnd) != 0 {
            if let Some(t) = claude_topic(hwnd) {
                *out = (hwnd, Some(t));
                return 0;
            }
        }
        1
    }
    let mut found: (HWND, Option<String>) = (std::ptr::null_mut(), None);
    unsafe { EnumWindows(Some(visit), &mut found as *mut _ as LPARAM) };
    found
}

/// Brings `hwnd` to the front: borrows the foreground thread's input queue,
/// and if the foreground lock still refuses, an Alt tap lifts it.
pub fn focus(hwnd: HWND) -> bool {
    unsafe {
        if IsIconic(hwnd) != 0 {
            ShowWindow(hwnd, SW_RESTORE);
        }
        let current = foreground();
        let this_thread = GetCurrentThreadId();
        let fg_thread = if current.is_null() { 0 } else { GetWindowThreadProcessId(current, std::ptr::null_mut()) };
        let attached = fg_thread != 0 && fg_thread != this_thread && AttachThreadInput(this_thread, fg_thread, 1) != 0;
        BringWindowToTop(hwnd);
        if SetForegroundWindow(hwnd) == 0 {
            send_keys(&[(VK_MENU_, false), (VK_MENU_, true)]);
            SetForegroundWindow(hwnd);
        }
        if attached {
            AttachThreadInput(this_thread, fg_thread, 0);
        }
    }
    let deadline = Instant::now() + FOCUS_WAIT;
    while Instant::now() < deadline {
        if foreground() == hwnd {
            return true;
        }
        sleep(Duration::from_millis(20));
    }
    false
}

/// Ctrl+Tab / Ctrl+Shift+Tab, then waits for the title to follow.
fn switch_tab(hwnd: HWND, backwards: bool) {
    let before = window_title(hwnd);
    let mut keys = vec![(VK_CONTROL_, false)];
    if backwards {
        keys.push((VK_SHIFT_, false));
    }
    keys.extend([(VK_TAB_, false), (VK_TAB_, true)]);
    if backwards {
        keys.push((VK_SHIFT_, true));
    }
    keys.push((VK_CONTROL_, true));
    send_keys(&keys);
    let deadline = Instant::now() + TAB_WAIT;
    while Instant::now() < deadline && window_title(hwnd) == before {
        sleep(Duration::from_millis(20));
    }
}

fn find_tab(hwnd: HWND, topic: &str) -> Option<usize> {
    let start = window_title(hwnd);
    for steps in 1..=MAX_TABS {
        switch_tab(hwnd, false);
        if foreground() != hwnd {
            return None; // the user moved elsewhere; stop sending keys
        }
        if claude_topic(hwnd).as_deref() == Some(topic) {
            return Some(steps);
        }
        if window_title(hwnd) == start {
            return None;
        }
    }
    None
}

/// Keeps `hwnd` fully transparent while it holds focus for a paste; the
/// original style and opacity always come back.
struct Invisible {
    hwnd: HWND,
    style: isize,
    was_layered: bool,
    alpha: u8,
    flags: u32,
}

impl Invisible {
    fn new(hwnd: HWND) -> Self {
        unsafe {
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let was_layered = style & WS_EX_LAYERED as isize != 0;
            let (mut alpha, mut flags) = (255u8, 0u32);
            if was_layered {
                GetLayeredWindowAttributes(hwnd, std::ptr::null_mut(), &mut alpha, &mut flags);
            }
            let mut hidden = false;
            if was_layered || SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_LAYERED as isize) != 0 {
                hidden = SetLayeredWindowAttributes(hwnd, 0, 0, LWA_ALPHA) != 0;
            }
            if !hidden {
                println!("[diag] could not make {} transparent; it will flash", describe(hwnd));
            }
            Self { hwnd, style, was_layered, alpha, flags }
        }
    }
}

impl Drop for Invisible {
    fn drop(&mut self) {
        unsafe {
            if self.was_layered {
                SetLayeredWindowAttributes(self.hwnd, 0, self.alpha, if self.flags != 0 { self.flags } else { LWA_ALPHA });
            } else {
                SetLayeredWindowAttributes(self.hwnd, 0, 255, LWA_ALPHA);
                SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, self.style);
            }
            RedrawWindow(self.hwnd, std::ptr::null(), std::ptr::null_mut(), RDW_INVALIDATE | RDW_ALLCHILDREN | RDW_FRAME);
        }
    }
}

// --- typing straight into a Claude Code console ---------------------------------

static CONSOLE_LOCK: Mutex<()> = Mutex::new(());

/// Every claude.exe except the Claude desktop app (under WindowsApps).
fn claude_code_pids() -> Vec<u32> {
    let snap = ct_core::procs::Snapshot::take();
    snap.procs()
        .iter()
        .filter(|(_, p)| p.exe == "claude.exe")
        .map(|(&pid, _)| pid)
        .filter(|&pid| !process_path(pid).to_lowercase().contains("\\windowsapps\\"))
        // `claude -p` children share the parent's console title
        .filter(|&pid| !ct_core::procs::command_line(pid).is_some_and(|c| ct_core::procs::is_headless_cmdline(&c)))
        .collect()
}

/// Attaches this process (it has no console of its own) to `pid`'s console.
/// Ctrl+C there is ignored meanwhile, so it can't take the daemon down.
struct Attached(bool);

impl Attached {
    fn new(pid: u32) -> Self {
        unsafe {
            FreeConsole();
            if AttachConsole(pid) == 0 {
                return Self(false);
            }
            SetConsoleCtrlHandler(None, 1);
        }
        Self(true)
    }
}

impl Drop for Attached {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                FreeConsole();
                SetConsoleCtrlHandler(None, 0);
            }
        }
    }
}

fn console_title() -> String {
    let mut buf = [0u16; 1024];
    let n = unsafe { GetConsoleTitleW(buf.as_mut_ptr(), 1024) };
    String::from_utf16_lossy(&buf[..n as usize])
}

/// (pid, topic) of every Claude Code session, read from its console title
/// (the tab's title, even for a tab in the background).
pub fn claude_consoles() -> Vec<(u32, String)> {
    let _g = CONSOLE_LOCK.lock().unwrap();
    let mut found = Vec::new();
    for pid in claude_code_pids() {
        let a = Attached::new(pid);
        let topic = if a.0 { topic_from_title(&console_title()) } else { None };
        drop(a);
        if let Some(t) = topic {
            found.push((pid, t));
        }
    }
    found
}

/// The claude.exe whose tab is titled `topic`; None when none or several are
/// (two resumed sessions are both "Claude Code": guessing sends to the wrong one).
/// (the claude.exe and its start time, how many consoles carry `topic`). Zero
/// means the window is no Claude Code terminal (an editor or a browser tab
/// whose title merely looks like one).
pub fn console_lookup(topic: &str) -> (Option<(u32, u64)>, usize) {
    let all = claude_consoles();
    let n = all.iter().filter(|(_, t)| t == topic).count();
    (unique_topic(&all, topic).and_then(|p| process_start(p).map(|s| (p, s))), n)
}

/// When `pid` started: a pid number alone can be reused by another process.
pub fn process_start(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return None;
        }
        let z = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut c, mut e, mut k, mut u) = (z, z, z, z);
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u);
        CloseHandle(h);
        (ok != 0).then(|| (c.dwHighDateTime as u64) << 32 | c.dwLowDateTime as u64)
    }
}

fn unique_topic(sessions: &[(u32, String)], topic: &str) -> Option<u32> {
    let mut hits = sessions.iter().filter(|(_, t)| t == topic);
    match (hits.next(), hits.next()) {
        (Some((p, _)), None) => Some(*p),
        _ => None,
    }
}

fn key_records(units: &[u16], vk: u16, scan: u16) -> Vec<INPUT_RECORD> {
    let mut v = Vec::with_capacity(units.len() * 2);
    for &u in units {
        for down in [1, 0] {
            v.push(INPUT_RECORD {
                EventType: KEY_EVENT as u16,
                Event: INPUT_RECORD_0 {
                    KeyEvent: KEY_EVENT_RECORD {
                        bKeyDown: down,
                        wRepeatCount: 1,
                        wVirtualKeyCode: vk,
                        wVirtualScanCode: scan,
                        uChar: KEY_EVENT_RECORD_0 { UnicodeChar: u },
                        dwControlKeyState: 0,
                    },
                },
            });
        }
    }
    v
}

fn write_input(h: HANDLE, recs: &[INPUT_RECORD]) -> bool {
    let mut written = 0u32;
    unsafe { WriteConsoleInputW(h, recs.as_ptr(), recs.len() as u32, &mut written) != 0 && written as usize == recs.len() }
}

/// Types into a Claude Code session with the focus untouched: `pid` if it's
/// still open (Claude Code retitles sessions), else the one titled `topic`,
/// else only when exactly one session is open.
pub fn type_into_console(text: &str, topic: Option<&str>, press_enter: bool, pid: Option<(u32, u64)>) -> bool {
    let sessions = claude_consoles();
    // the same number with another start time is another process
    let pid = pid.filter(|&(p, started)| process_start(p) == Some(started)).map(|(p, _)| p);
    let matches: Vec<u32> = if pid.is_some_and(|p| sessions.iter().any(|(s, _)| *s == p)) {
        vec![pid.unwrap()]
    } else if let Some(t) = topic {
        unique_topic(&sessions, t).into_iter().collect()
    } else {
        sessions.iter().map(|(p, _)| *p).collect()
    };
    if matches.is_empty() || (topic.is_none() && matches.len() > 1) {
        let titles: Vec<&String> = sessions.iter().map(|(_, t)| t).collect();
        println!("[diag] console: {} session(s) for {topic:?} among {titles:?}", matches.len());
        return false;
    }
    let pid = matches[0];
    // WriteConsoleInputW takes UTF-16 units: an emoji goes as its two halves.
    let units: Vec<u16> = text.encode_utf16().collect();
    let _g = CONSOLE_LOCK.lock().unwrap();
    let a = Attached::new(pid);
    if !a.0 {
        println!("[diag] console: could not attach to claude.exe pid={pid}");
        return false;
    }
    let h = unsafe {
        CreateFileW(
            wide("CONIN$").as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            3,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if h.is_null() || h == INVALID_HANDLE_VALUE {
        println!("[diag] console: no input buffer for pid={pid}");
        return false;
    }
    let ok = write_input(h, &key_records(&units, 0, 0));
    if !ok {
        println!("[diag] console: WriteConsoleInput failed (GetLastError={})", unsafe { GetLastError() });
    } else if press_enter {
        sleep(enter_delay(CONSOLE_ENTER_DELAY, text));
        if !write_input(h, &key_records(&[b'\r' as u16], VK_RETURN_, 0x1C)) {
            println!("[diag] console: Enter failed (GetLastError={})", unsafe { GetLastError() });
        }
    }
    unsafe { CloseHandle(h) };
    drop(a);
    if ok {
        println!("[console] typed into claude.exe pid={pid} ({topic:?})");
    }
    ok
}

/// Sends `text` to the Claude Code session `topic` in `hwnd`, wherever the
/// user is: console first, then the visible route (invisible terminal,
/// find the tab, paste, put everything back).
pub fn paste_into_window(text: &str, hwnd: HWND, topic: Option<&str>, press_enter: bool, pid: Option<(u32, u64)>) -> bool {
    if !set_clipboard(text) {
        return false;
    }
    let previous = foreground();
    let in_front = !hwnd.is_null() && previous == hwnd && claude_topic(hwnd).as_deref() == topic;
    if !in_front && type_into_console(text, topic, press_enter, pid) {
        return true;
    }
    let Some(topic) = topic else {
        println!("[diag] wake: no Claude Code window seen yet; text left on the clipboard");
        return false;
    };
    if !in_front && claude_consoles().iter().filter(|(_, t)| t == topic).count() > 1 {
        println!("[diag] wake: several sessions are titled {topic:?}; not guessing which one. Text left on the clipboard (rename the sessions with /rename)");
        return false;
    }
    if hwnd.is_null() || unsafe { IsWindow(hwnd) } == 0 {
        println!("[diag] wake: no Claude Code window seen yet; text left on the clipboard");
        return false;
    }
    if previous == hwnd {
        return paste_into(text, hwnd, topic, previous, press_enter);
    }
    let _hidden = Invisible::new(hwnd);
    paste_into(text, hwnd, topic, previous, press_enter)
}

fn paste_into(text: &str, hwnd: HWND, topic: &str, previous: HWND, press_enter: bool) -> bool {
    if previous != hwnd && !focus(hwnd) {
        println!("[diag] could not bring {} to the front", describe(hwnd));
        return false;
    }
    wait_modifiers_released();
    let mut moved = 0;
    if claude_topic(hwnd).as_deref() != Some(topic) {
        match find_tab(hwnd, topic) {
            Some(n) => moved = n,
            None => {
                println!("[diag] wake: no tab titled {topic:?} in {}; text left on the clipboard", describe(hwnd));
                return false;
            }
        }
    }
    let ok = paste_if_focus_unchanged(text, hwnd, Some(topic), press_enter);
    sleep(ENTER_DELAY);
    for _ in 0..moved {
        if foreground() != hwnd {
            break;
        }
        switch_tab(hwnd, true);
    }
    if !previous.is_null() && previous != hwnd && unsafe { IsWindow(previous) } != 0 {
        focus(previous);
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_title_shared_by_two_sessions_is_not_guessed() {
        let s = vec![(1, "Claude Code".to_string()), (2, "Claude Code".to_string()), (3, "otro".to_string())];
        assert_eq!(unique_topic(&s, "Claude Code"), None);
        assert_eq!(unique_topic(&s, "otro"), Some(3));
        assert_eq!(unique_topic(&s, "nada"), None);
    }

    #[test]
    fn paste_to_values() {
        assert_eq!(PasteTo::parse("start"), PasteTo::Start);
        assert_eq!(PasteTo::parse("current"), PasteTo::Current);
        assert_eq!(PasteTo::parse("clipboard"), PasteTo::Clipboard);
        assert_eq!(PasteTo::parse("auto"), PasteTo::Auto);
        assert_eq!(PasteTo::parse(""), PasteTo::Auto);
        assert_eq!(PasteTo::parse("nonsense"), PasteTo::Auto);
    }

    #[test]
    fn enter_waits_longer_for_long_text() {
        let short = enter_delay(ENTER_DELAY, "hola");
        let long = enter_delay(ENTER_DELAY, &"a".repeat(4000));
        assert!(long > short + Duration::from_millis(400));
        assert_eq!(enter_delay(ENTER_DELAY, &"a".repeat(100_000)), ENTER_DELAY + Duration::from_millis(800));
    }

    #[test]
    fn topics() {
        assert_eq!(topic_from_title("\u{2733} Optimizar Claude Talk").as_deref(), Some("Optimizar Claude Talk"));
        assert_eq!(topic_from_title("\u{2810} trabajando").as_deref(), Some("trabajando"));
        assert_eq!(topic_from_title("· algo").as_deref(), Some("algo"));
        assert_eq!(topic_from_title("Claude Code").as_deref(), Some("Claude Code"));
        assert_eq!(topic_from_title("C:\\Users\\x - PowerShell"), None);
        assert_eq!(topic_from_title("(x) algo"), None);
        assert_eq!(topic_from_title("a b"), None);
    }
}
