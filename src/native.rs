//! Windows integration. The keyboard hook and Shell enumeration never run on the UI thread.

use crate::core::{Item, Kind};
use crate::unicode;
use std::cell::RefCell;
use std::collections::HashSet;
use std::mem::{size_of, zeroed};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Dwm::DwmGetWindowAttribute;
use windows_sys::Win32::Storage::FileSystem::{
    FindCloseChangeNotification, FindFirstChangeNotificationW, FindNextChangeNotification,
    GetDriveTypeW, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_NOTIFY_CHANGE_LAST_WRITE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::Threading::{
    CreateEventW, CreateMutexW, GetCurrentThreadId, SetEvent, WaitForMultipleObjects,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::*;
use windows_sys::Win32::UI::Shell::{
    ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

pub const WM_ACTIVATE_MENU: u32 = WM_APP + 1;

// Foreground/focus are desktop-wide state. Serialize tests that manipulate or
// assert them, while retaining the normal parallel runner for pure tests.
#[cfg(test)]
pub static UI_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn win_error(context: &str) -> String {
    crate::i18n::fmt(
        "{context} : {error}",
        &[
            ("context", crate::i18n::tr(context)),
            ("error", std::io::Error::last_os_error().to_string()),
        ],
    )
}

/// A named uninstall action is not a launchable application. AppsFolder can
/// include these actions alongside real apps, and Start menu links repeat them.
/// Check only explicit action words at title boundaries; never resolve links or
/// treat an uninstall utility/product name containing the word as an action.
pub(crate) fn is_uninstall_shortcut_title(title: &str) -> bool {
    fn unwrap_title(mut title: &str) -> &str {
        loop {
            title = title.trim();
            let (open, close) = match title.chars().next() {
                Some('(') => ('(', ')'),
                Some('[') => ('[', ']'),
                _ => return title,
            };
            let mut depth = 0;
            let mut encloses_all = false;
            for (offset, character) in title.char_indices() {
                if character == open {
                    depth += 1;
                } else if character == close {
                    depth -= 1;
                    if depth == 0 {
                        encloses_all = offset + character.len_utf8() == title.len();
                        break;
                    }
                }
            }
            if !encloses_all {
                return title;
            }
            title = &title[1..title.len() - 1];
        }
    }
    fn known_utility_suffix(suffix: &str) -> bool {
        fn architecture(value: &str) -> bool {
            matches!(
                unwrap_title(value),
                "x64" | "x86" | "x32" | "arm64" | "64-bit" | "32-bit" | "64 bit" | "32 bit"
            )
        }
        fn version(value: &str) -> bool {
            let value = value.strip_prefix('v').unwrap_or(value);
            !value.is_empty()
                && value.len() <= 32
                && value.split('.').all(|part| {
                    !part.is_empty() && part.bytes().all(|character| character.is_ascii_digit())
                })
        }
        let suffix = unwrap_title(suffix);
        suffix.is_empty()
            || architecture(suffix)
            || version(suffix)
            || suffix
                .split_once(char::is_whitespace)
                .is_some_and(|(release, platform)| version(release) && architecture(platform))
    }
    let normalized: String = unicode::decomposed_without_marks(title)
        .chars()
        .flat_map(char::to_lowercase)
        .collect();
    let title = unwrap_title(&normalized);
    // This is a program's own name, unlike "Uninstall Uninstall Tool".
    if title.strip_prefix("uninstall tool").is_some_and(|suffix| {
        (suffix.is_empty() || suffix.starts_with(char::is_whitespace))
            && known_utility_suffix(suffix)
    }) {
        return false;
    }
    let boundary = |character: char| {
        character.is_whitespace()
            || matches!(
                character,
                ':' | '-' | '–' | '—' | '(' | ')' | '[' | ']' | '.'
            )
    };
    let title = title.trim_matches(|character: char| {
        character.is_whitespace() || matches!(character, '(' | ')' | '[' | ']')
    });
    ["uninstall", "desinstaller", "desinstallation"]
        .iter()
        .any(|word| {
            title
                .strip_prefix(word)
                .is_some_and(|rest| rest.is_empty() || rest.chars().next().is_some_and(boundary))
                || title.strip_suffix(word).is_some_and(|rest| {
                    rest.is_empty() || rest.chars().next_back().is_some_and(boundary)
                })
        })
}

pub fn app_catalog() -> Vec<Item> {
    let mut items = shell_applications();
    let mut titles: HashSet<String> = items.iter().map(|item| item.title.to_lowercase()).collect();
    let mut targets: HashSet<String> = items
        .iter()
        .map(|item| item.target.to_lowercase())
        .collect();
    let mut add = |title: String, target: String, subtitle: &str, glyph: &str| {
        if title.trim().is_empty()
            || is_uninstall_shortcut_title(&title)
            || target.is_empty()
            || titles.contains(&title.to_lowercase())
            || targets.contains(&target.to_lowercase())
        {
            return;
        }
        titles.insert(title.to_lowercase());
        targets.insert(target.to_lowercase());
        items.push(Item::new(
            format!("app:{}", target),
            title,
            crate::i18n::tr(subtitle),
            glyph,
            Kind::Application,
            target,
        ));
    };
    for variable in ["APPDATA", "PROGRAMDATA"] {
        if let Some(base) = std::env::var_os(variable) {
            let root = PathBuf::from(base).join("Microsoft/Windows/Start Menu");
            let mut pending = vec![root];
            while let Some(directory) = pending.pop() {
                let Ok(entries) = std::fs::read_dir(directory) else {
                    continue;
                };
                for entry in entries.flatten() {
                    let Ok(file_type) = entry.file_type() else {
                        continue;
                    };
                    // Skip junctions/symlinks: do not follow cycles or traverse outside the Start menu.
                    if file_type.is_symlink() {
                        continue;
                    }
                    let path = entry.path();
                    if file_type.is_dir() {
                        pending.push(path);
                    } else if path
                        .extension()
                        .is_some_and(|value| value.eq_ignore_ascii_case("lnk"))
                    {
                        let title = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        add(
                            title,
                            path.to_string_lossy().into_owned(),
                            "Application · Menu Démarrer",
                            "\u{E71D}",
                        );
                    }
                }
            }
        }
    }
    add(
        crate::i18n::tr("Paramètres Windows"),
        "ms-settings:".into(),
        "Configuration Windows",
        "\u{E713}",
    );
    if let Some(directory) = std::env::var_os("WINDIR") {
        let root = PathBuf::from(directory);
        for (title, relative, glyph) in [
            ("Explorateur de fichiers", "explorer.exe", "\u{E8B7}"),
            ("Bloc-notes", "System32/notepad.exe", "\u{E70B}"),
            (
                "Panneau de configuration",
                "System32/control.exe",
                "\u{E713}",
            ),
        ] {
            let path = root.join(relative);
            if path.is_file() {
                add(
                    crate::i18n::tr(title),
                    path.to_string_lossy().into_owned(),
                    "Application Windows",
                    glyph,
                );
            }
        }
    }
    items.sort_unstable_by_key(|item| item.title.to_lowercase());
    items
}

fn push_shell_application(
    result: &mut Vec<Item>,
    targets: &mut HashSet<String>,
    title: String,
    parsing: String,
) {
    let prefix = "::{4234d49b-0245-4df3-b780-3893943456e1}\\";
    let target = if parsing.to_ascii_lowercase().starts_with(prefix) {
        format!("shell:AppsFolder\\{}", &parsing[prefix.len()..])
    } else if parsing.starts_with("::") {
        format!("shell:{}", parsing)
    } else if Path::new(&parsing).is_absolute() {
        parsing
    } else {
        format!("shell:AppsFolder\\{}", parsing)
    };
    // Display names are not identities: a web shortcut and a packaged app can
    // both be called ChatGPT. Only repeat targets represent the same Shell app.
    if title.trim().is_empty() || !targets.insert(target.to_lowercase()) {
        return;
    }
    result.push(Item::new(
        format!("app:{}", target),
        title,
        crate::i18n::tr("Application Windows"),
        "\u{E71D}",
        Kind::Application,
        target,
    ));
}

fn shell_applications() -> Vec<Item> {
    use crate::com::{self, ComPtr, IEnumShellItems, IShellItem};
    use windows_sys::Win32::System::Com::{
        CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED,
    };
    use windows_sys::Win32::UI::Shell::{
        BHID_EnumItems, FOLDERID_AppsFolder, KF_FLAG_DEFAULT, SIGDN, SIGDN_DESKTOPABSOLUTEPARSING,
        SIGDN_NORMALDISPLAY,
    };
    struct ComApartment;
    impl Drop for ComApartment {
        fn drop(&mut self) {
            unsafe {
                CoUninitialize();
            }
        }
    }
    unsafe fn display_name(item: &ComPtr<IShellItem>, mode: SIGDN) -> Option<String> {
        com::take_co_task_string(item.GetDisplayName(mode).ok()?)
    }
    let mut result = Vec::new();
    unsafe {
        if CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) < 0 {
            return result;
        }
        let _apartment = ComApartment;
        let Ok(folder) =
            com::known_folder_item::<IShellItem>(&FOLDERID_AppsFolder, KF_FLAG_DEFAULT)
        else {
            return result;
        };
        let Ok(enumerator) = folder.BindToHandler::<IEnumShellItems>(&BHID_EnumItems) else {
            return result;
        };
        let mut targets = HashSet::new();
        loop {
            let mut fetched = 0;
            let mut entries = [None];
            if enumerator.Next(&mut entries, &mut fetched).is_err() || fetched == 0 {
                break;
            }
            let Some(item) = entries[0].take() else { break };
            let Some(title) = display_name(&item, SIGDN_NORMALDISPLAY) else {
                continue;
            };
            if is_uninstall_shortcut_title(&title) {
                continue;
            }
            let Some(parsing) = display_name(&item, SIGDN_DESKTOPABSOLUTEPARSING) else {
                continue;
            };
            push_shell_application(&mut result, &mut targets, title, parsing);
        }
    }
    result
}

pub fn windows() -> Vec<Item> {
    unsafe extern "system" fn enumerate(hwnd: HWND, parameter: LPARAM) -> i32 {
        if IsWindowVisible(hwnd) == 0
            || !GetWindow(hwnd, GW_OWNER).is_null()
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOOLWINDOW as isize != 0
        {
            return 1;
        }
        let mut process = 0;
        GetWindowThreadProcessId(hwnd, &mut process);
        if process == std::process::id() || process == 0 {
            return 1;
        }
        let mut cloaked: u32 = 0;
        if DwmGetWindowAttribute(
            hwnd,
            14,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        ) == 0
            && cloaked != 0
        {
            return 1;
        }
        let length = GetWindowTextLengthW(hwnd);
        if length <= 0 {
            return 1;
        }
        let mut buffer = vec![0u16; length as usize + 1];
        let count = GetWindowTextW(hwnd, buffer.as_mut_ptr(), buffer.len() as i32);
        if count == 0 {
            return 1;
        }
        let title = String::from_utf16_lossy(&buffer[..count as usize])
            .trim()
            .to_owned();
        if title.is_empty() {
            return 1;
        }
        let result = &mut *(parameter as *mut Vec<Item>);
        let target = (hwnd as usize).to_string();
        result.push(Item::new(
            format!("window:{}", target),
            title,
            crate::i18n::tr("Fenêtre ouverte"),
            "\u{E737}",
            Kind::Window,
            target,
        ));
        1
    }
    let mut result = Vec::new();
    unsafe {
        EnumWindows(Some(enumerate), &mut result as *mut Vec<Item> as LPARAM);
    }
    result
}

pub fn activate_window(target: &str) -> Result<(), String> {
    let value = target
        .parse::<usize>()
        .map_err(|_| crate::i18n::tr("Fenêtre inconnue."))?;
    let hwnd = value as HWND;
    focus_window(hwnd)
}

/// Requests focus only in response to an explicit launcher activation or a selected window.
/// Never attaches another app's input queue: a hung foreground app must not hang this launcher.
pub fn focus_window(hwnd: HWND) -> Result<(), String> {
    unsafe {
        if IsWindow(hwnd) == 0 {
            return Err(crate::i18n::tr("Cette fenêtre est fermée."));
        }
        if IsIconic(hwnd) != 0 {
            ShowWindowAsync(hwnd, SW_RESTORE);
        }
        if SetForegroundWindow(hwnd) == 0 {
            return Err(crate::i18n::tr(
                "Windows a empêché l’activation de cette fenêtre.",
            ));
        }
        let owner = GetWindowThreadProcessId(hwnd, null_mut());
        if owner == GetCurrentThreadId() {
            // Own-thread activation is synchronous. Do not direct typing into a background window.
            if GetForegroundWindow() != hwnd {
                return Err(crate::i18n::tr("Windows n’a pas accordé le focus au menu."));
            }
            BringWindowToTop(hwnd);
            SetFocus(hwnd);
        }
        // External activation can complete asynchronously on the target's message queue.
        // SetForegroundWindow's acceptance is enough; keep its focused child control intact.
    }
    Ok(())
}

pub fn launch(target: &str, arguments: &str) -> Result<(), String> {
    shell_launch(target, arguments, SEE_MASK_FLAG_NO_UI)
}

/// A worker has no message loop and must finish Shell/DDE activation before exiting.
pub fn launch_background(target: &str, arguments: &str) -> Result<(), String> {
    shell_launch(target, arguments, SEE_MASK_FLAG_NO_UI | SEE_MASK_NOASYNC)
}

fn shell_launch(target: &str, arguments: &str, flags: u32) -> Result<(), String> {
    if target.is_empty() || target.contains('\0') || arguments.contains('\0') {
        return Err(crate::i18n::tr("Cible de lancement invalide."));
    }
    let file = wide(target);
    let arguments = wide(arguments);
    let verb = wide("open");
    unsafe {
        // Shell extensions may require COM. Balance only successful initialization on this thread.
        let initialized = windows_sys::Win32::System::Com::CoInitializeEx(
            null(),
            windows_sys::Win32::System::Com::COINIT_APARTMENTTHREADED as u32,
        ) >= 0;
        let mut info: SHELLEXECUTEINFOW = zeroed();
        info.cbSize = size_of::<SHELLEXECUTEINFOW>() as u32;
        info.fMask = flags;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = arguments.as_ptr();
        info.nShow = SW_SHOWNORMAL;
        let success = ShellExecuteExW(&mut info) != 0;
        let error = if success {
            None
        } else {
            Some(win_error("Impossible de lancer cet élément"))
        };
        if initialized {
            windows_sys::Win32::System::Com::CoUninitialize();
        }
        if let Some(error) = error {
            return Err(error);
        }
    }
    Ok(())
}

struct HookState {
    hwnd: usize,
    left_win: bool,
    right_win: bool,
    space_down: bool,
    suppress_space: bool,
}
#[cfg_attr(test, derive(Debug))]
#[derive(PartialEq, Eq)]
enum KeyAction {
    Pass,
    Consume,
    Activate,
}

fn pressed(key: u16) -> bool {
    unsafe { GetAsyncKeyState(key as i32) < 0 }
}

impl HookState {
    fn key(&mut self, key: u16, down: bool, is_down: impl Fn(u16) -> bool) -> KeyAction {
        match key {
            VK_LWIN => self.left_win = down,
            VK_RWIN => self.right_win = down,
            VK_SPACE => {
                if down {
                    // A missed modifier release must not block later shortcuts.
                    // Only Space is pending in this hook. Check the earlier keys
                    // against Windows, keeping the observed Win press as a gate.
                    let activate = !self.space_down
                        && ((self.left_win && is_down(VK_LWIN))
                            || (self.right_win && is_down(VK_RWIN)))
                        && !is_down(VK_CONTROL)
                        && !is_down(VK_SHIFT)
                        && !is_down(VK_MENU);
                    if activate {
                        self.suppress_space = true;
                    }
                    self.space_down = true;
                    if activate {
                        return KeyAction::Activate;
                    }
                    if self.suppress_space {
                        return KeyAction::Consume;
                    }
                } else {
                    self.space_down = false;
                    if self.suppress_space {
                        self.suppress_space = false;
                        return KeyAction::Consume;
                    }
                }
            }
            _ => {}
        }
        KeyAction::Pass
    }
}
thread_local! { static HOOK: RefCell<Option<HookState>> = const { RefCell::new(None) }; }

unsafe extern "system" fn keyboard_hook(code: i32, message: WPARAM, parameter: LPARAM) -> LRESULT {
    if code < 0 {
        return CallNextHookEx(null_mut(), code, message, parameter);
    }
    let data = &*(parameter as *const KBDLLHOOKSTRUCT);
    // Synthetic input, including our menu mask, always passes through. No keystrokes are stored.
    if data.flags & LLKHF_INJECTED != 0 {
        return CallNextHookEx(null_mut(), code, message, parameter);
    }
    let down = message as u32 == WM_KEYDOWN || message as u32 == WM_SYSKEYDOWN;
    let up = message as u32 == WM_KEYUP || message as u32 == WM_SYSKEYUP;
    if !down && !up {
        return CallNextHookEx(null_mut(), code, message, parameter);
    }
    let (action, hwnd) = HOOK.with(|cell| {
        let mut borrowed = cell.borrow_mut();
        let Some(state) = borrowed.as_mut() else {
            return (KeyAction::Pass, 0);
        };
        (state.key(data.vkCode as u16, down, pressed), state.hwnd)
    });
    if action == KeyAction::Activate {
        let mask = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0xE8,
                        ..zeroed()
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0xE8,
                        dwFlags: KEYEVENTF_KEYUP,
                        ..zeroed()
                    },
                },
            },
        ];
        // Mark Win down as a used chord so Win up does not open Start. Never swallow Win up.
        SendInput(2, mask.as_ptr(), size_of::<INPUT>() as i32);
        PostMessageW(hwnd as HWND, WM_ACTIVATE_MENU, 0, 0);
    }
    if action != KeyAction::Pass {
        1
    } else {
        CallNextHookEx(null_mut(), code, message, parameter)
    }
}

pub struct Hotkey {
    thread_id: u32,
    running: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl Drop for Hotkey {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
        unsafe {
            PostThreadMessageW(self.thread_id, WM_QUIT, 0, 0);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn parse_hotkey(hotkey: &str) -> Result<(u32, u32), String> {
    let parts: Vec<_> = hotkey.split('+').map(str::trim).collect();
    if !(2..=5).contains(&parts.len()) || parts.iter().any(|part| part.is_empty()) {
        return Err(crate::i18n::tr(
            "Raccourci invalide : utilisez un modificateur et une touche, par exemple Ctrl+Alt+K.",
        ));
    }
    let mut modifiers = 0;
    for part in &parts[..parts.len() - 1] {
        let modifier = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => MOD_CONTROL,
            "alt" => MOD_ALT,
            "shift" => MOD_SHIFT,
            "win" | "windows" => MOD_WIN,
            _ => {
                return Err(crate::i18n::fmt(
                    "Modificateur de raccourci inconnu : {part}.",
                    &[("part", part.to_string())],
                ))
            }
        };
        if modifiers & modifier != 0 {
            return Err(crate::i18n::fmt(
                "Modificateur de raccourci répété : {part}.",
                &[("part", part.to_string())],
            ));
        }
        modifiers |= modifier;
    }
    let key = parts[parts.len() - 1].to_ascii_lowercase();
    let virtual_key = match key.as_str() {
        "space" => VK_SPACE,
        "enter" => VK_RETURN,
        "tab" => VK_TAB,
        "escape" => VK_ESCAPE,
        "home" => VK_HOME,
        "end" => VK_END,
        "insert" => VK_INSERT,
        "delete" => VK_DELETE,
        "up" => VK_UP,
        "down" => VK_DOWN,
        "left" => VK_LEFT,
        "right" => VK_RIGHT,
        "pageup" => VK_PRIOR,
        "pagedown" => VK_NEXT,
        _ if key.len() == 1 && key.as_bytes()[0].is_ascii_alphanumeric() => {
            key.as_bytes()[0].to_ascii_uppercase() as u16
        }
        _ => {
            let function = key
                .strip_prefix('f')
                .and_then(|number| number.parse::<u16>().ok())
                .filter(|number| (1..=24).contains(number))
                .ok_or_else(|| {
                    crate::i18n::fmt(
                        "Touche de raccourci inconnue : {key}.",
                        &[("key", parts[parts.len() - 1].to_string())],
                    )
                })?;
            VK_F1 + function - 1
        }
    };
    if virtual_key == VK_F12 {
        return Err(crate::i18n::tr(
            "F12 est réservée au débogueur par Windows. Choisissez une autre touche.",
        ));
    }
    // Win+L is intercepted by Windows security and must never be reported as available.
    if modifiers == MOD_WIN && virtual_key == b'L' as u16 {
        return Err(crate::i18n::tr(
            "Win+L est réservé au verrouillage de Windows. Choisissez un autre raccourci.",
        ));
    }
    Ok((modifiers, virtual_key as u32))
}

pub fn install_hotkey(hwnd: HWND, hotkey: &str) -> Result<Hotkey, String> {
    let (modifiers, virtual_key) = parse_hotkey(hotkey)?;
    let win = modifiers == MOD_WIN && virtual_key == VK_SPACE as u32;
    let label = hotkey.to_owned();
    let hwnd = hwnd as usize;
    let (send, receive) = mpsc::sync_channel(1);
    let running = Arc::new(AtomicBool::new(true));
    let thread_running = running.clone();
    let worker = thread::Builder::new()
        .name("Super Menu hotkey".into())
        .spawn(move || unsafe {
            let thread_id = GetCurrentThreadId();
            let mut message: MSG = zeroed();
            // Create the thread message queue before publishing the thread ID for disposal.
            PeekMessageW(&mut message, null_mut(), 0, 0, PM_NOREMOVE);
            let hook = if win {
                HOOK.with(|cell| {
                    *cell.borrow_mut() = Some(HookState {
                        hwnd,
                        left_win: pressed(VK_LWIN),
                        right_win: pressed(VK_RWIN),
                        space_down: pressed(VK_SPACE),
                        suppress_space: false,
                    })
                });
                let hook = SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_hook),
                    GetModuleHandleW(null()),
                    0,
                );
                if hook.is_null() {
                    let _ = send.send(Err(win_error("Impossible d’installer Win+Space")));
                    HOOK.with(|cell| cell.borrow_mut().take());
                    return;
                }
                hook
            } else {
                if RegisterHotKey(null_mut(), 1, modifiers | MOD_NOREPEAT, virtual_key) == 0 {
                    let os_error = std::io::Error::last_os_error();
                    let reserved = if modifiers & MOD_WIN != 0 {
                        crate::i18n::tr(" Windows réserve certaines combinaisons utilisant Win.")
                    } else { String::new() };
                    let _ = send.send(Err(crate::i18n::fmt("Le raccourci {label} est indisponible ou déjà utilisé : {os_error}.{reserved}", &[("label", label.to_string()), ("os_error", os_error.to_string()), ("reserved", reserved.to_string())])));
                    return;
                }
                null_mut()
            };
            let _ = send.send(Ok(thread_id));
            while thread_running.load(Ordering::Acquire)
                && GetMessageW(&mut message, null_mut(), 0, 0) > 0
            {
                if message.message == WM_HOTKEY {
                    PostMessageW(hwnd as HWND, WM_ACTIVATE_MENU, 0, 0);
                } else {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            if !hook.is_null() {
                UnhookWindowsHookEx(hook);
                HOOK.with(|cell| cell.borrow_mut().take());
            } else {
                UnregisterHotKey(null_mut(), 1);
            }
        })
        .map_err(|error| error.to_string())?;
    match receive.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(thread_id)) => Ok(Hotkey {
            thread_id,
            running,
            worker: Some(worker),
        }),
        Ok(Err(error)) => {
            let _ = worker.join();
            Err(error)
        }
        Err(_) => {
            running.store(false, Ordering::Release);
            Err(crate::i18n::tr("L’initialisation du raccourci a expiré."))
        }
    }
}

pub struct Instance(HANDLE);
impl Drop for Instance {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

pub fn acquire_instance() -> Option<Instance> {
    let user = format!(
        "{}-{}",
        std::env::var("USERDOMAIN").unwrap_or_default(),
        std::env::var("USERNAME").unwrap_or_default()
    );
    let name = wide(&format!(
        "Local\\SuperMenu.{}",
        user.replace(['\\', '/'], "_")
    ));
    unsafe {
        let handle = CreateMutexW(null(), 0, name.as_ptr());
        if handle.is_null() {
            return None;
        }
        if GetLastError() != ERROR_ALREADY_EXISTS {
            return Some(Instance(handle));
        }
        let class = wide("SuperMenuWindow");
        // A simultaneous second start can precede window creation by a few milliseconds.
        for _ in 0..20 {
            let existing = FindWindowW(class.as_ptr(), null());
            if !existing.is_null() {
                PostMessageW(existing, WM_ACTIVATE_MENU, 0, 0);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        CloseHandle(handle);
    }
    None
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";

pub fn startup_enabled() -> bool {
    let key = wide(RUN_KEY);
    let value = wide("SuperMenu");
    let mut size = 0;
    unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            null_mut(),
            &mut size,
        ) == ERROR_SUCCESS
            && size > 2
    }
}

pub fn set_startup(enabled: bool) -> Result<(), String> {
    let key_path = wide(RUN_KEY);
    let value_name = wide("SuperMenu");
    unsafe {
        let mut key = null_mut();
        let status = RegCreateKeyExW(
            HKEY_CURRENT_USER,
            key_path.as_ptr(),
            0,
            null(),
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            null(),
            &mut key,
            null_mut(),
        );
        if status != ERROR_SUCCESS {
            return Err(crate::i18n::fmt(
                "Impossible de configurer le démarrage Windows ({status}).",
                &[("status", status.to_string())],
            ));
        }
        let status = if enabled {
            let executable = std::env::current_exe().map_err(|error| error.to_string());
            let result = match executable {
                Ok(executable) => {
                    let command = wide(&format!("\"{}\" --background", executable.display()));
                    RegSetValueExW(
                        key,
                        value_name.as_ptr(),
                        0,
                        REG_SZ,
                        command.as_ptr().cast(),
                        (command.len() * 2) as u32,
                    )
                }
                Err(error) => {
                    RegCloseKey(key);
                    return Err(error);
                }
            };
            result
        } else {
            RegDeleteValueW(key, value_name.as_ptr())
        };
        RegCloseKey(key);
        if status != ERROR_SUCCESS && (status != ERROR_FILE_NOT_FOUND || enabled) {
            return Err(crate::i18n::fmt(
                "Impossible de configurer le démarrage Windows ({status}).",
                &[("status", status.to_string())],
            ));
        }
    }
    Ok(())
}

/// An OS notification waiter: sleeps indefinitely while the catalog is unchanged.
pub struct Watcher {
    stop: HANDLE,
    worker: Option<JoinHandle<()>>,
}

impl Drop for Watcher {
    fn drop(&mut self) {
        unsafe {
            SetEvent(self.stop);
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        unsafe {
            CloseHandle(self.stop);
        }
    }
}

pub const WATCH_FILES: usize = 1;
pub const WATCH_APPLICATIONS: usize = 2;

fn merge_watch_path(paths: &mut Vec<(PathBuf, usize)>, path: PathBuf, source: usize) {
    let text = path.to_string_lossy();
    if let Some((_, existing)) = paths
        .iter_mut()
        .find(|(existing, _)| existing.to_string_lossy().eq_ignore_ascii_case(&text))
    {
        *existing |= source;
    } else {
        paths.push((path, source));
    }
}

fn watch_filter(source: usize) -> u32 {
    FILE_NOTIFY_CHANGE_FILE_NAME
        | FILE_NOTIFY_CHANGE_DIR_NAME
        | if source & WATCH_APPLICATIONS != 0 {
            FILE_NOTIFY_CHANGE_LAST_WRITE
        } else {
            0
        }
}

pub fn watch(hwnd: HWND, roots: &[String]) -> Option<Watcher> {
    let mut paths = Vec::new();
    for root in roots {
        merge_watch_path(&mut paths, PathBuf::from(root), WATCH_FILES);
    }
    for variable in ["APPDATA", "PROGRAMDATA"] {
        if let Some(base) = std::env::var_os(variable) {
            merge_watch_path(
                &mut paths,
                PathBuf::from(base).join("Microsoft/Windows/Start Menu"),
                WATCH_APPLICATIONS,
            );
        }
    }
    watch_paths(hwnd, paths)
}

fn watch_paths(hwnd: HWND, paths: Vec<(PathBuf, usize)>) -> Option<Watcher> {
    let mut notifications = Vec::new();
    for (path, source) in paths {
        let text = path.to_string_lossy();
        if !path.is_dir() || path.parent().is_none() || text.starts_with("\\\\") {
            continue;
        }
        if let Some(drive) = text.get(..3).filter(|value| value.as_bytes()[1] == b':') {
            if unsafe { GetDriveTypeW(wide(drive).as_ptr()) } == 4 {
                continue;
            } // DRIVE_REMOTE
        }
        // Windows' wait limit is 64 including the stop event. Typical config has only a few roots.
        if notifications.len() == 63 {
            break;
        }
        let name = wide(&text);
        let handle =
            unsafe { FindFirstChangeNotificationW(name.as_ptr(), 1, watch_filter(source)) };
        if handle != INVALID_HANDLE_VALUE && !handle.is_null() {
            notifications.push((handle as usize, source));
        }
    }
    if notifications.is_empty() {
        return None;
    }
    let stop = unsafe { CreateEventW(null(), 1, 0, null()) };
    if stop.is_null() {
        for (handle, _) in notifications {
            unsafe {
                FindCloseChangeNotification(handle as HANDLE);
            }
        }
        return None;
    }
    let stop_value = stop as usize;
    let hwnd_value = hwnd as usize;
    let cleanup = notifications.clone();
    let worker = thread::Builder::new()
        .name("Super Menu catalog watcher".into())
        .spawn(move || {
            let mut handles: Vec<HANDLE> = std::iter::once(stop_value as HANDLE)
                .chain(notifications.iter().map(|(handle, _)| *handle as HANDLE))
                .collect();
            let mut sources: Vec<usize> = notifications.iter().map(|(_, source)| *source).collect();
            let mut dirty_sources = 0;
            let mut dirty_since: Option<Instant> = None;
            let mut last_change = Instant::now();
            loop {
                if dirty_since.is_some_and(|first| first.elapsed() >= Duration::from_secs(1)) {
                    dirty_since = None;
                    let sources = dirty_sources;
                    dirty_sources = 0;
                    unsafe {
                        PostMessageW(hwnd_value as HWND, WM_APP + 3, sources, 0);
                    }
                }
                let timeout = match dirty_since {
                    None => u32::MAX,
                    Some(first) => {
                        let trailing =
                            Duration::from_millis(250).saturating_sub(last_change.elapsed());
                        let maximum = Duration::from_secs(1).saturating_sub(first.elapsed());
                        trailing.min(maximum).as_millis() as u32
                    }
                };
                let result = unsafe {
                    WaitForMultipleObjects(handles.len() as u32, handles.as_ptr(), 0, timeout)
                };
                if result == WAIT_OBJECT_0 || result == WAIT_FAILED {
                    break;
                }
                if result == WAIT_TIMEOUT {
                    if dirty_since.take().is_some() {
                        let sources = dirty_sources;
                        dirty_sources = 0;
                        unsafe {
                            PostMessageW(hwnd_value as HWND, WM_APP + 3, sources, 0);
                        }
                    }
                    continue;
                }
                let index = result.wrapping_sub(WAIT_OBJECT_0) as usize;
                if index > 0 && index < handles.len() {
                    let now = Instant::now();
                    dirty_since.get_or_insert(now);
                    dirty_sources |= sources[index - 1];
                    last_change = now;
                    if unsafe { FindNextChangeNotification(handles[index]) } == 0 {
                        unsafe {
                            FindCloseChangeNotification(handles[index]);
                        }
                        handles.remove(index);
                        sources.remove(index - 1);
                    }
                } else {
                    break;
                }
            }
            for handle in handles.iter().skip(1) {
                unsafe {
                    FindCloseChangeNotification(*handle);
                }
            }
        });
    match worker {
        Ok(worker) => Some(Watcher {
            stop,
            worker: Some(worker),
        }),
        Err(_) => {
            for (handle, _) in cleanup {
                unsafe {
                    FindCloseChangeNotification(handle as HANDLE);
                }
            }
            unsafe {
                CloseHandle(stop);
            }
            None
        }
    }
}

pub fn lock_workstation() -> Result<(), String> {
    // This User32 export is stable since Windows 2000; avoid another generated module for one symbol.
    #[link(name = "user32")]
    extern "system" {
        fn LockWorkStation() -> i32;
    }
    if unsafe { LockWorkStation() } == 0 {
        Err(win_error("Impossible de verrouiller Windows"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    /// Optional read-only probe for a reported application on a real desktop.
    #[test]
    #[ignore = "requires SUPER_MENU_APP_QUERY and SUPER_MENU_APP_EXPECTED_TARGET"]
    fn installed_shell_application_search_probe() {
        let query = std::env::var("SUPER_MENU_APP_QUERY").expect("set the application query");
        let expected =
            std::env::var("SUPER_MENU_APP_EXPECTED_TARGET").expect("set its Shell target");
        let apps = super::app_catalog();
        let missing = crate::packages::missing_items(&apps, &[], &Default::default());
        for query in [query.clone(), format!("@ {query}")] {
            let hits = crate::packages::search_with_removals(
                &apps,
                &missing,
                &[],
                &query,
                9,
                &Default::default(),
            );
            for item in &hits {
                println!("{}: {} -> {}", query, item.title, item.target);
            }
            assert_eq!(
                hits.first().map(|item| item.target.as_str()),
                Some(expected.as_str())
            );
        }
    }

    #[test]
    fn shell_apps_with_equal_display_names_keep_distinct_launch_targets() {
        let mut apps = Vec::new();
        let mut targets = std::collections::HashSet::new();
        for (title, parsing) in [
            ("Chatgpt", "78ea9a12-70f1-4b61-8432-ee6d535f7aba"),
            ("ChatGPT", "OpenAI.Codex_2p2nqsd0c76g0!App"),
            (
                "ChatGPT",
                "::{4234d49b-0245-4df3-b780-3893943456e1}\\OpenAI.Codex_2p2nqsd0c76g0!App",
            ),
            ("ChatGPT renamed", "openai.codex_2p2nqsd0c76g0!app"),
        ] {
            super::push_shell_application(&mut apps, &mut targets, title.into(), parsing.into());
        }
        assert_eq!(apps.len(), 2);
        let hits = crate::core::rank(&apps, "codex", 9, &Default::default());
        assert_eq!(hits.len(), 1);
        assert_eq!(
            hits[0].target,
            "shell:AppsFolder\\OpenAI.Codex_2p2nqsd0c76g0!App"
        );
    }

    use super::*;
    #[test]
    fn uninstall_shortcut_titles_are_excluded_from_launchable_apps() {
        for title in [
            "Désinstaller Telegram",
            "Désinstaller Alice Madness Returns - The Complete Collection",
            "Désinstaller",
            "  DÉSINSTALLER qBittorrent  ",
            "De\u{301}sinstaller Telegram",
            "Désinstallation de Ready or Not",
            "Uninstall",
            "Uninstall  Focusrite Drivers",
            "Uninstall: Node.js",
            "Uninstall-Beeftext",
            "Uninstall Uninstall Tool",
            "Uninstall Uninstall Tool (x64)",
            "(Uninstall Uninstall Tool)",
            "Uninstall Tool - Uninstall",
            "ShareX - Uninstall",
            "Telegram (Désinstaller)",
        ] {
            assert!(is_uninstall_shortcut_title(title), "{title}");
        }
    }

    #[test]
    fn uninstall_utilities_and_nonaction_word_boundaries_remain_launchable() {
        for title in [
            "Telegram",
            "Alice Madness Returns",
            "BCUninstaller",
            "Bulk Crap Uninstaller",
            "Revo Uninstaller",
            "IObit Uninstaller",
            "Uninstall Tool",
            "Uninstall Tool (x64)",
            "Uninstall Tool 3.7",
            "Uninstall Tool v3.7.4 (64-bit)",
            "(Uninstall Tool)",
            "[Uninstall Tool (x86)]",
            "UninstallTool",
            "Uninstalled Life",
            "My Uninstall Experiment",
            "Désinstallerette",
            "Remove.bg",
            "Remove Empty Directories",
            "Remove",
        ] {
            assert!(!is_uninstall_shortcut_title(title), "{title}");
        }
    }

    #[test]
    fn hotkey_parser_accepts_modifiers_letters_digits_functions_and_named_keys() {
        for (input, modifiers, key) in [
            ("Ctrl+Alt+K", MOD_CONTROL | MOD_ALT, b'K' as u32),
            (
                " control + shift + 7 ",
                MOD_CONTROL | MOD_SHIFT,
                b'7' as u32,
            ),
            ("Shift+Windows+F24", MOD_SHIFT | MOD_WIN, VK_F24 as u32),
            ("Alt+F1", MOD_ALT, VK_F1 as u32),
            ("Win+Space", MOD_WIN, VK_SPACE as u32),
            ("Alt+PageDown", MOD_ALT, VK_NEXT as u32),
            ("Ctrl+Enter", MOD_CONTROL, VK_RETURN as u32),
        ] {
            assert_eq!(parse_hotkey(input).unwrap(), (modifiers, key));
        }
    }

    #[test]
    fn hotkey_parser_rejects_duplicates_invalid_keys_and_reserved_combinations() {
        for input in [
            "A",
            "Win++A",
            "Ctrl+Control+K",
            "Alt+F25",
            "Meta+K",
            "Ctrl+é",
            "Ctrl+Alt+F12",
            "Win+L",
        ] {
            assert!(parse_hotkey(input).is_err(), "{input} should be rejected");
        }
        assert!(parse_hotkey("Alt+F12").unwrap_err().contains("débogueur"));
        assert!(parse_hotkey("Win+L").unwrap_err().contains("verrouillage"));
    }
    fn state() -> HookState {
        HookState {
            hwnd: 0,
            left_win: false,
            right_win: false,
            space_down: false,
            suppress_space: false,
        }
    }

    fn no_query(_: u16) -> bool {
        panic!("Windows key state queried outside a Win+Space candidate")
    }

    #[test]
    fn win_space_consumes_press_repeat_release_but_delivers_win_up() {
        let mut keys = state();
        assert_eq!(keys.key(VK_LWIN, true, no_query), KeyAction::Pass);
        assert_eq!(
            keys.key(VK_SPACE, true, |k| k == VK_LWIN),
            KeyAction::Activate
        );
        assert_eq!(keys.key(VK_SPACE, true, no_query), KeyAction::Consume);
        assert_eq!(keys.key(VK_LWIN, false, no_query), KeyAction::Pass);
        assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Consume);
        assert_eq!(keys.key(VK_SPACE, true, no_query), KeyAction::Pass);
        assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Pass);
    }

    #[test]
    fn both_win_keys_work_and_normal_win_shortcuts_pass() {
        for win in [VK_LWIN, VK_RWIN] {
            let mut keys = state();
            assert_eq!(keys.key(win, true, no_query), KeyAction::Pass);
            assert_eq!(keys.key(b'E' as u16, true, no_query), KeyAction::Pass);
            assert_eq!(keys.key(b'E' as u16, false, no_query), KeyAction::Pass);
            assert_eq!(keys.key(VK_SPACE, true, |k| k == win), KeyAction::Activate);
            assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Consume);
            assert_eq!(keys.key(win, false, no_query), KeyAction::Pass);
        }
    }

    #[test]
    fn modified_win_space_and_preheld_space_are_not_captured() {
        for modifier in [VK_SHIFT, VK_CONTROL, VK_MENU] {
            let mut keys = state();
            keys.key(VK_LWIN, true, no_query);
            // Even a modifier press missed by the hook must veto activation.
            let held = |k| k == VK_LWIN || k == modifier;
            assert_eq!(keys.key(VK_SPACE, true, held), KeyAction::Pass);
            assert_eq!(keys.key(VK_SPACE, true, no_query), KeyAction::Pass);
            assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Pass);
            assert_eq!(
                keys.key(VK_SPACE, true, |k| k == VK_LWIN),
                KeyAction::Activate
            );
        }
        let mut keys = state();
        assert_eq!(keys.key(VK_SPACE, true, no_query), KeyAction::Pass);
        keys.key(VK_LWIN, true, no_query);
        assert_eq!(keys.key(VK_SPACE, true, no_query), KeyAction::Pass);
    }

    #[test]
    fn win_space_recovers_from_a_missed_modifier_release() {
        for modifier in VK_LSHIFT..=VK_RMENU {
            let mut keys = state();
            assert_eq!(keys.key(modifier, true, no_query), KeyAction::Pass);
            // No key-up received, but Windows now reports only Win held.
            keys.key(VK_RWIN, true, no_query);
            assert_eq!(
                keys.key(VK_SPACE, true, |k| k == VK_RWIN),
                KeyAction::Activate
            );
            assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Consume);
        }
    }

    #[test]
    fn win_space_requires_a_matching_observed_and_held_win_key() {
        let mut keys = state();
        keys.key(VK_LWIN, true, no_query);
        // A missed Win release or unavailable keyboard state leaves Space alone.
        assert_eq!(keys.key(VK_SPACE, true, |_| false), KeyAction::Pass);
        assert_eq!(keys.key(VK_SPACE, false, no_query), KeyAction::Pass);
        assert_eq!(keys.key(VK_SPACE, true, |k| k == VK_RWIN), KeyAction::Pass);
    }

    #[test]
    fn watch_sources_merge_and_preserve_application_content_changes() {
        let mut paths = Vec::new();
        merge_watch_path(&mut paths, PathBuf::from("C:/Example"), WATCH_FILES);
        merge_watch_path(&mut paths, PathBuf::from("c:/example"), WATCH_APPLICATIONS);
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].1, WATCH_FILES | WATCH_APPLICATIONS);
        assert_eq!(
            watch_filter(WATCH_FILES),
            FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME
        );
        assert_ne!(
            watch_filter(WATCH_APPLICATIONS) & FILE_NOTIFY_CHANGE_LAST_WRITE,
            0
        );
        assert_ne!(watch_filter(paths[0].1) & FILE_NOTIFY_CHANGE_LAST_WRITE, 0);
    }

    fn test_watch_window() -> HWND {
        unsafe {
            CreateWindowExW(
                0,
                wide("STATIC").as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                -3isize as HWND,
                null_mut(),
                null_mut(),
                null(),
            )
        }
    }

    fn wait_watch_message(hwnd: HWND, duration: Duration) -> Option<usize> {
        let deadline = Instant::now() + duration;
        let mut message: MSG = unsafe { zeroed() };
        while Instant::now() < deadline {
            if unsafe { PeekMessageW(&mut message, hwnd, WM_APP + 3, WM_APP + 3, PM_REMOVE) } != 0 {
                return Some(message.wParam);
            }
            thread::sleep(Duration::from_millis(20));
        }
        None
    }

    #[test]
    fn file_watcher_ignores_content_but_tracks_create_rename_and_delete() {
        let folder =
            std::env::temp_dir().join(format!("supermenu-watch-names-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let existing = folder.join("existing.txt");
        std::fs::write(&existing, "original").unwrap();
        let hwnd = test_watch_window();
        assert!(!hwnd.is_null());
        let watcher = watch_paths(hwnd, vec![(folder.clone(), WATCH_FILES)]).expect("watcher");
        std::fs::write(&existing, "changed contents").unwrap();
        let content = wait_watch_message(hwnd, Duration::from_millis(450));
        let created = folder.join("created.txt");
        std::fs::write(&created, "created").unwrap();
        let create = wait_watch_message(hwnd, Duration::from_secs(3));
        let renamed = folder.join("renamed.txt");
        std::fs::rename(&created, &renamed).unwrap();
        let rename = wait_watch_message(hwnd, Duration::from_secs(3));
        std::fs::remove_file(&renamed).unwrap();
        let delete = wait_watch_message(hwnd, Duration::from_secs(3));
        drop(watcher);
        unsafe { DestroyWindow(hwnd) };
        std::fs::remove_file(existing).unwrap();
        std::fs::remove_dir(folder).unwrap();
        assert_eq!(content, None, "content does not change searchable names");
        assert_eq!(create, Some(WATCH_FILES));
        assert_eq!(rename, Some(WATCH_FILES));
        assert_eq!(delete, Some(WATCH_FILES));
    }

    #[test]
    fn application_watcher_observes_shortcut_content_changes() {
        let folder =
            std::env::temp_dir().join(format!("supermenu-watch-app-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let shortcut = folder.join("example.lnk");
        std::fs::write(&shortcut, "old target").unwrap();
        let hwnd = test_watch_window();
        assert!(!hwnd.is_null());
        let watcher =
            watch_paths(hwnd, vec![(folder.clone(), WATCH_APPLICATIONS)]).expect("watcher");
        std::fs::write(&shortcut, "new target").unwrap();
        let change = wait_watch_message(hwnd, Duration::from_secs(3));
        drop(watcher);
        unsafe { DestroyWindow(hwnd) };
        std::fs::remove_file(shortcut).unwrap();
        std::fs::remove_dir(folder).unwrap();
        assert_eq!(change, Some(WATCH_APPLICATIONS));
    }

    #[test]
    fn directory_watcher_delivers_a_notification_and_stops() {
        let folder =
            std::env::temp_dir().join(format!("supermenu-watch-test-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let class = wide("STATIC");
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                null(),
                0,
                0,
                0,
                0,
                0,
                -3isize as HWND,
                null_mut(),
                null_mut(),
                null(),
            )
        };
        assert!(!hwnd.is_null());
        let watcher = watch(hwnd, &[folder.to_string_lossy().into_owned()]).expect("watcher");
        let file = folder.join("notification.txt");
        std::fs::write(&file, "catalog change").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut message: MSG = unsafe { zeroed() };
        let mut delivered = false;
        while Instant::now() < deadline {
            if unsafe { PeekMessageW(&mut message, hwnd, WM_APP + 3, WM_APP + 3, PM_REMOVE) } != 0 {
                delivered = true;
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let stop_start = Instant::now();
        drop(watcher);
        unsafe {
            DestroyWindow(hwnd);
        }
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(folder).unwrap();
        assert!(
            delivered,
            "filesystem change should post a catalog notification"
        );
        assert!(
            stop_start.elapsed() < Duration::from_secs(1),
            "disposal should interrupt the idle wait"
        );
    }
}
