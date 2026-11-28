//! Several Microsoft accounts side by side, one process per account.
//!
//! The store, engine and views assume one account per process (ADR 0017 restarts to switch orgs for
//! that reason), so every extra account runs as its own copy of the app with its own data folder
//! (`<data>/accounts/<id>`), browser profile and debugging port. The first account keeps the original
//! folder. Copies that are not on screen stay connected without a window, so their notifications keep
//! arriving, and switching hands the window frame to the other copy and hides this one: both are
//! already loaded, so the switch is instant.
//!
//! Each copy writes a small status file (name, unread count) the others read for the account menu.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use gpui_kit::*;
use serde::{Deserialize, Serialize};

use app_base::single_instance;

pub const DEFAULT_ID: &str = "default";
pub const ACCOUNT_FLAG: &str = "--account";
pub const BACKGROUND_FLAG: &str = "--background";
pub const FRAME_FLAG: &str = "--frame";
/// Sent to another copy's single-instance socket: show the window at the frame that follows, then
/// tell the sender (named after `|`) to hide.
pub const SHOW_COMMAND_PREFIX: &str = "account-show:";
/// The answer to a show: the new window is up, so the sender's window can go.
pub const HIDE_COMMAND: &str = "account-hide";
/// A copy started for a switch tells this copy to hide once its window is up.
/// Asks a copy to quit: quitting one account quits them all, so the app can be launched again.
pub const QUIT_COMMAND: &str = "account-quit";
pub const HAND_BACK_FLAG: &str = "--hand-back";
/// Tiling window managers (AeroSpace, yabai) place a new window on the focused workspace. Hiding the
/// old window first would move the focus elsewhere before the new one appears, so the old window
/// stays until the new one has been on screen this long.
const HAND_BACK_DELAY: std::time::Duration = std::time::Duration::from_millis(300);
const REGISTRY_FILE: &str = "accounts.json";
const ACCOUNTS_FOLDER: &str = "accounts";
const STATUS_FILE: &str = "account-status.json";
const FIRST_EXTRA_PORT: u16 = 9223;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    pub id: String,
    pub personal: bool,
    pub port: u16,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Registry {
    /// The extra accounts; the first account is implicit.
    accounts: Vec<Account>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub label: Option<String>,
    pub unread: u32,
}

/// One row of the account menu.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: String,
    pub label: String,
    pub unread: u32,
    pub current: bool,
}

/// Where a window sits, handed from one copy to the next so the switch happens in place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl Frame {
    pub fn of(window: &Window) -> Frame {
        let bounds = window.bounds();
        Frame {
            x: f32::from(bounds.origin.x),
            y: f32::from(bounds.origin.y),
            width: f32::from(bounds.size.width),
            height: f32::from(bounds.size.height),
            maximized: !matches!(window.window_bounds(), WindowBounds::Windowed(_)),
        }
    }

    pub fn encode(&self) -> String {
        format!(
            "{},{},{},{},{}",
            self.x,
            self.y,
            self.width,
            self.height,
            u8::from(self.maximized)
        )
    }

    pub fn decode(text: &str) -> Option<Frame> {
        let parts: Vec<&str> = text.trim().split(',').collect();
        let number = |index: usize| parts.get(index)?.parse::<f32>().ok();
        let frame = Frame {
            x: number(0)?,
            y: number(1)?,
            width: number(2)?,
            height: number(3)?,
            maximized: parts.get(4).is_some_and(|flag| *flag == "1"),
        };
        (frame.width >= 100. && frame.height >= 100.).then_some(frame)
    }

    pub fn window_bounds(&self) -> WindowBounds {
        let bounds = Bounds {
            origin: point(px(self.x), px(self.y)),
            size: size(px(self.width), px(self.height)),
        };
        if self.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }
}

static CURRENT: OnceLock<String> = OnceLock::new();
static HAND_BACK: Mutex<Option<String>> = Mutex::new(None);
static REMOVING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static PENDING_FRAME: Mutex<Option<Frame>> = Mutex::new(None);
static LAST_STATUS: Mutex<Option<Status>> = Mutex::new(None);

pub fn current_id() -> &'static str {
    CURRENT.get().map_or(DEFAULT_ID, String::as_str)
}

pub fn is_default() -> bool {
    current_id() == DEFAULT_ID
}

/// The single-instance name of an account's copy.
pub fn instance_name(base: &str, id: &str) -> String {
    if id == DEFAULT_ID {
        base.to_owned()
    } else {
        format!("{base}-{id}")
    }
}

fn registry_path() -> Option<PathBuf> {
    store::root_data_dir().map(|root| root.join(REGISTRY_FILE))
}

fn load_registry() -> Registry {
    registry_path()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_registry(registry: &Registry) {
    if let Some(path) = registry_path()
        && let Ok(bytes) = serde_json::to_vec_pretty(registry)
    {
        let _ = std::fs::write(path, bytes);
    }
}

/// Whether more than one account is set up.
pub fn extra_accounts_exist() -> bool {
    !is_default() || !extra_accounts().is_empty()
}

pub fn extra_accounts() -> Vec<Account> {
    load_registry().accounts
}

pub fn find(id: &str) -> Option<Account> {
    extra_accounts()
        .into_iter()
        .find(|account| account.id == id)
}

pub fn data_dir_of(id: &str) -> Option<PathBuf> {
    let root = store::root_data_dir()?;
    Some(if id == DEFAULT_ID {
        root
    } else {
        root.join(ACCOUNTS_FOLDER).join(id)
    })
}

/// Registers a new account and answers it; it signs in on its first start.
pub fn add(personal: bool) -> Account {
    let mut registry = load_registry();
    let port = registry
        .accounts
        .iter()
        .map(|account| account.port + 1)
        .max()
        .unwrap_or(FIRST_EXTRA_PORT)
        .max(FIRST_EXTRA_PORT);
    let id = uuid::Uuid::new_v4().simple().to_string()[..8].to_owned();
    let account = Account { id, personal, port };
    registry.accounts.push(account.clone());
    save_registry(&registry);
    account
}

/// Forgets an extra account. Its data folder goes at the first account's next start (its copy may
/// still hold files open now); its browser profile stays, so adding it again needs no new sign-in.
pub fn remove(id: &str) {
    if id == DEFAULT_ID {
        return;
    }
    let mut registry = load_registry();
    registry.accounts.retain(|account| account.id != id);
    save_registry(&registry);
}

/// Deletes the data folders of removed accounts. The first account runs this at start.
fn delete_removed_folders() {
    let Some(folder) = store::root_data_dir().map(|root| root.join(ACCOUNTS_FOLDER)) else {
        return;
    };
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    let known: Vec<String> = extra_accounts()
        .into_iter()
        .map(|account| account.id)
        .collect();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if entry.path().is_dir() && !known.contains(&name) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Removes the account this copy runs, shows the first account in its place and quits.
pub fn remove_current(base_instance_name: &str, window: &Window, cx: &mut App) {
    let id = current_id().to_owned();
    if id == DEFAULT_ID {
        return;
    }
    remove(&id);
    REMOVING.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = cx;
    show_other(DEFAULT_ID, base_instance_name, Frame::of(window));
}

/// Makes this process run `id` (the first account when `None`): its data folder, browser and
/// account kind. Answers the account's personal flag when the registry decides it.
pub fn configure(id: Option<&str>) -> Option<bool> {
    let id = id.filter(|id| *id != DEFAULT_ID)?;
    let account = find(id)?;
    let _ = CURRENT.set(account.id.clone());
    if let Some(directory) = data_dir_of(&account.id) {
        let _ = std::fs::create_dir_all(&directory);
        store::set_account_data_dir(directory);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    browser::set_instance(&account.id, account.port);
    Some(account.personal)
}

/// The debugging endpoint of this process's browser.
pub fn endpoint() -> String {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        format!("http://127.0.0.1:{}", browser::instance_port())
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        session::DEFAULT_ENDPOINT.to_owned()
    }
}

pub fn status_of(id: &str) -> Status {
    data_dir_of(id)
        .and_then(|directory| std::fs::read(directory.join(STATUS_FILE)).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

static LAST_STATUS_CHECK: Mutex<Option<std::time::Instant>> = Mutex::new(None);
const STATUS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// True every few seconds: a copy without a window gets no badge refreshes from its views.
pub fn status_due() -> bool {
    let mut last = LAST_STATUS_CHECK.lock().unwrap();
    let now = std::time::Instant::now();
    if last.is_some_and(|last| now.duration_since(last) < STATUS_INTERVAL) {
        return false;
    }
    *last = Some(now);
    true
}

/// Publishes this account's name and unread count for the other copies' menus.
pub fn write_status(label: Option<String>, unread: u32) {
    let status = Status { label, unread };
    let mut last = LAST_STATUS.lock().unwrap();
    if last.as_ref() == Some(&status) {
        return;
    }
    if let Some(directory) = store::data_dir()
        && let Ok(bytes) = serde_json::to_vec(&status)
        && std::fs::write(directory.join(STATUS_FILE), bytes).is_ok()
    {
        *last = Some(status);
    }
}

/// Every account, the first one first. `None` when there is only the first account.
pub fn entries() -> Option<Vec<Entry>> {
    let extras = extra_accounts();
    if extras.is_empty() {
        return None;
    }
    let current = current_id();
    let entry = |id: &str, fallback: &str| {
        let status = status_of(id);
        Entry {
            id: id.to_owned(),
            label: status.label.unwrap_or_else(|| fallback.to_owned()),
            unread: status.unread,
            current: id == current,
        }
    };
    let mut rows = vec![entry(DEFAULT_ID, "Account 1")];
    for (index, account) in extras.iter().enumerate() {
        rows.push(entry(&account.id, &format!("Account {}", index + 2)));
    }
    Some(rows)
}

static START_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The first main window of a background copy is built unseen: notifications and calls hang off it,
/// and it is closed into the tray right after.
pub fn set_start_hidden() {
    START_HIDDEN.store(true, std::sync::atomic::Ordering::SeqCst);
}

pub fn take_start_hidden() -> bool {
    START_HIDDEN.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Reads a show command's payload: the frame and the copy to answer.
pub fn parse_show(payload: &str) -> (Option<Frame>, Option<String>) {
    let (frame, sender) = payload.split_once('|').unwrap_or((payload, ""));
    let sender = Some(sender.trim()).filter(|name| !name.is_empty());
    (Frame::decode(frame), sender.map(str::to_owned))
}

/// Remembers which copy to answer once this window is up.
pub fn set_hand_back(sender: String) {
    *HAND_BACK.lock().unwrap() = Some(sender);
}

/// The window is up: after a moment for the window manager to place it, tell the copy that asked
/// for the switch to hide its window.
pub fn finish_hand_back() {
    let Some(sender) = HAND_BACK.lock().unwrap().take() else {
        return;
    };
    std::thread::spawn(move || {
        std::thread::sleep(HAND_BACK_DELAY);
        single_instance::send(&sender, HIDE_COMMAND);
    });
}

/// The other copy's window is up: hide this one, or quit when this account was just removed.
pub fn hide_for_switch(cx: &mut App) {
    if REMOVING.load(std::sync::atomic::Ordering::SeqCst) {
        cx.quit();
        return;
    }
    crate::main_window::hide(cx);
    dock_icon(false);
}

static QUIT_SENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The app is quitting: quit the other accounts too. A hidden copy left running would keep macOS
/// from launching the app again, since a launch only re-activates the running copy.
pub fn quit_others(base_instance_name: &str) {
    if REMOVING.load(std::sync::atomic::Ordering::SeqCst)
        || QUIT_SENT.swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return;
    }
    let mut ids = vec![DEFAULT_ID.to_owned()];
    ids.extend(extra_accounts().into_iter().map(|account| account.id));
    for id in ids.into_iter().filter(|id| id != current_id()) {
        single_instance::send(&instance_name(base_instance_name, &id), QUIT_COMMAND);
    }
}

/// Another copy is quitting the app.
pub fn quit_for_other(cx: &mut App) {
    QUIT_SENT.store(true, std::sync::atomic::Ordering::SeqCst);
    cx.quit();
}

/// The app icon was clicked (or the app launched again). A copy without a window passes it to the
/// first account, starting it when it is not running; a copy with one raises it.
pub fn reopen(base_instance_name: &str, cx: &mut App) {
    if is_default() || !crate::main_window::is_hidden(cx) {
        single_instance::request_activation();
        return;
    }
    if !single_instance::send(&instance_name(base_instance_name, DEFAULT_ID), "") {
        spawn(DEFAULT_ID, None, false, None);
    }
}

/// The frame the next main window opens at, when another copy handed one over.
pub fn take_pending_frame() -> Option<Frame> {
    PENDING_FRAME.lock().unwrap().take()
}

pub fn set_pending_frame(frame: Frame) {
    *PENDING_FRAME.lock().unwrap() = Some(frame);
}

fn spawn(id: &str, frame: Option<Frame>, background: bool, hand_back: Option<&str>) {
    let Ok(executable) = std::env::current_exe() else {
        return;
    };
    let mut command = std::process::Command::new(executable);
    if id != DEFAULT_ID {
        command.arg(ACCOUNT_FLAG).arg(id);
    }
    if let Some(frame) = frame {
        command.arg(FRAME_FLAG).arg(frame.encode());
    }
    if background {
        command.arg(BACKGROUND_FLAG);
    }
    if let Some(sender) = hand_back {
        command.arg(HAND_BACK_FLAG).arg(sender);
    }
    if let Err(error) = command.spawn() {
        app_base::diagnostics::record(format!("accounts: starting {id} failed: {error}"));
    }
}

/// Shows account `id` where this window is. This window hides when the other one is up
/// ([`HIDE_COMMAND`]), so a tiling window manager keeps both on the same workspace.
pub fn switch_to(id: &str, base_instance_name: &str, window: &Window, _cx: &mut App) {
    if id == current_id() {
        return;
    }
    show_other(id, base_instance_name, Frame::of(window));
}

fn show_other(id: &str, base_instance_name: &str, frame: Frame) {
    let me = instance_name(base_instance_name, current_id());
    let name = instance_name(base_instance_name, id);
    let command = format!("{SHOW_COMMAND_PREFIX}{}|{me}", frame.encode());
    if !single_instance::send(&name, &command) {
        spawn(id, Some(frame), false, Some(&me));
    }
}

/// Adds an account and opens it in place of this window; it starts with its sign-in.
pub fn add_and_open(personal: bool, base_instance_name: &str, window: &Window, _cx: &mut App) {
    let account = add(personal);
    let me = instance_name(base_instance_name, current_id());
    spawn(&account.id, Some(Frame::of(window)), false, Some(&me));
}

/// The first account starts the others without a window, so all of them stay connected.
pub fn start_background_accounts(base_instance_name: &str) {
    if !is_default() {
        return;
    }
    delete_removed_folders();
    for account in extra_accounts() {
        if !single_instance::is_running(&instance_name(base_instance_name, &account.id)) {
            spawn(&account.id, None, true, None);
        }
    }
}

/// macOS: a copy without a window leaves the Dock (and the app switcher), so only the account on
/// screen has an icon there.
pub fn dock_icon(shown: bool) {
    #[cfg(target_os = "macos")]
    {
        use objc2::MainThreadMarker;
        use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};
        let Some(main_thread) = MainThreadMarker::new() else {
            return;
        };
        let policy = if shown {
            NSApplicationActivationPolicy::Regular
        } else {
            NSApplicationActivationPolicy::Accessory
        };
        NSApplication::sharedApplication(main_thread).setActivationPolicy(policy);
    }
    #[cfg(not(target_os = "macos"))]
    let _ = shown;
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_ID, Frame, instance_name};

    #[test]
    fn a_frame_survives_the_trip_between_copies() {
        let frame = Frame {
            x: 10.,
            y: 20.5,
            width: 1200.,
            height: 800.,
            maximized: true,
        };
        assert_eq!(Frame::decode(&frame.encode()), Some(frame));
        assert_eq!(Frame::decode("1,2,3"), None);
        assert_eq!(Frame::decode("0,0,10,10,0"), None);
    }

    #[test]
    fn extra_accounts_get_their_own_instance_name() {
        assert_eq!(instance_name("teams", DEFAULT_ID), "teams");
        assert_eq!(instance_name("teams", "ab12"), "teams-ab12");
    }
}
