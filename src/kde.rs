//! Desktop state over D-Bus: the active keyboard layout (KDE's org.kde.keyboard;
//! an unfocused client never receives the layout group on wl_keyboard) and the
//! light/dark preference and the KDE colour scheme (xdg-desktop-portal). And
//! KWin's virtual keyboard setting, to have KWin start a copy started by hand.

use std::process::Command;
use std::time::Duration;

use smithay_client_toolkit::reexports::calloop::channel::Sender;

use crate::Msg;
use crate::theme::{self, Scheme};

/// The portal exposes kdeglobals' colour groups as these namespaces.
const COLORS_PREFIX: &str = "org.kde.kdeglobals.Colors:";

/// How long KWin's copy may take to start before this one carries on.
const KWIN_START: Duration = Duration::from_secs(3);

/// For a copy started by hand, with none running: from the application menu,
/// a shortcut or a terminal, after Quit. KWin gives its input method only to
/// the copy that it starts itself, and it starts none after Quit until the
/// next login. So this copy would type everything as key presses, learn
/// nothing, and never open by itself or on the lock screen, with nothing to
/// tell the user why.
///
/// If KWin's virtual keyboard is this very program, have KWin start it. KWin
/// starts its input method when the setting changes, so take the setting
/// away for a moment and put it back, as install.sh does. Returns whether
/// KWin's copy now runs (and shows, if `show`): if not, this one carries on.
pub fn start_as_input_method(show: bool) -> bool {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    // Another desktop can have a kwinrc left from Plasma, but no KWin to read it.
    if var("WAYLAND_DISPLAY").is_empty() || !var("XDG_CURRENT_DESKTOP").split(':').any(|desktop| desktop == "KDE") {
        return false;
    }
    let setting = |key: &str| {
        let read = Command::new("kreadconfig6").args(["--file", "kwinrc", "--group", "Wayland", "--key", key]).output().ok()?;
        read.status.success().then(|| String::from_utf8_lossy(&read.stdout).trim().to_owned())
    };
    let set = |desktop_file: &str| {
        let options = ["--notify", "--file", "kwinrc", "--group", "Wayland", "--key", "InputMethod", desktop_file];
        Command::new("kwriteconfig6").args(options).status().is_ok_and(|status| status.success())
    };
    let Some(desktop_file) = setting("InputMethod").filter(|file| runs_this_program(file)) else { return false };
    // Turned off: KWin then starts nothing. Plasma 6.8 has no such switch
    // any more and starts it whatever this says, so only a plain "false"
    // counts: a package's install never wrote the key.
    if setting("VirtualKeyboardEnabled").as_deref() == Some("false") || !set("") {
        return false;
    }
    // KWin has to see the setting gone before it is back (see install.sh).
    std::thread::sleep(Duration::from_secs(1));
    if !set(&desktop_file) && !set(&desktop_file) {
        eprintln!(
            "pointkeys: couldn't put KWin's virtual keyboard setting back: choose PointKeys in System Settings > Keyboard > Virtual Keyboard"
        );
        return false;
    }
    let step = Duration::from_millis(20);
    let started = (0..KWIN_START.as_millis() / step.as_millis()).any(|_| {
        std::thread::sleep(step);
        crate::ipc::running()
    });
    if started && show {
        // KWin's copy shows as it was left, which may be hidden.
        let _ = crate::ipc::send("show");
    }
    started
}

/// Whether the desktop file at `path` starts this very program. KWin's
/// setting can also name another keyboard or input method, or another copy
/// of PointKeys: a package's, when this is a build in a home folder.
fn runs_this_program(path: &str) -> bool {
    let Ok(this) = std::env::current_exe().and_then(std::fs::canonicalize) else { return false };
    let runs = |text: String| exec_words(&text).any(|word| std::fs::canonicalize(word).is_ok_and(|program| program == this));
    std::fs::read_to_string(path).is_ok_and(runs)
}

/// The words of a desktop file's Exec lines: the program and its options,
/// and what an edit put before them (`env` and a variable, say).
fn exec_words(desktop_file: &str) -> impl Iterator<Item = &str> {
    desktop_file.lines().filter_map(|line| line.strip_prefix("Exec=")).flat_map(|exec| exec.split([' ', '\t', '"']))
}

/// Follow KDE's active layout group. At login KWin starts the input method
/// before kded provides org.kde.keyboard, and kded can restart: so, like the
/// screen lock watcher, connect again until it works.
pub fn watch_layout(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let mut logged = false;
        loop {
            match run_layout(&tx) {
                Ok(true) => break, // the keyboard has quit
                Ok(false) => {}    // the signal stream ended
                Err(err) if !logged => {
                    eprintln!("pointkeys: not tracking KDE layout switches yet ({err}); trying again");
                    logged = true;
                }
                Err(_) => {}
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
}

/// Returns Ok(true) once nobody is listening any more.
fn run_layout(tx: &Sender<Msg>) -> zbus::Result<bool> {
    let conn = zbus::blocking::Connection::session()?;
    let proxy = zbus::blocking::Proxy::new(&conn, "org.kde.keyboard", "/Layouts", "org.kde.KeyboardLayouts")?;
    // Subscribe first, so a switch between the two calls isn't missed.
    let signals = proxy.receive_signal("layoutChanged")?;
    let group: u32 = proxy.call("getLayout", &())?;
    if tx.send(Msg::Group(group)).is_err() {
        return Ok(true);
    }
    for signal in signals {
        if let Ok(group) = signal.body().deserialize::<u32>()
            && tx.send(Msg::Group(group)).is_err()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Watch the screen locker (org.freedesktop.ScreenSaver: Active means locked),
/// so the keyboard can move to the lock screen. KWin starts the input method
/// early at login, possibly before the locker's service exists, and the
/// locker can restart: so connect again until it works, and report the lock
/// state each time.
pub fn watch_screen_lock(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        let mut logged = false;
        loop {
            match run_screen_lock(&tx) {
                Ok(true) => break, // the keyboard has quit
                Ok(false) => {}    // the signal stream ended
                Err(err) if !logged => {
                    eprintln!("pointkeys: not following the screen lock yet ({err}); trying again");
                    logged = true;
                }
                Err(_) => {}
            }
            std::thread::sleep(std::time::Duration::from_secs(5));
        }
    });
}

/// Returns Ok(true) once nobody is listening any more.
fn run_screen_lock(tx: &Sender<Msg>) -> zbus::Result<bool> {
    let conn = zbus::blocking::Connection::session()?;
    let proxy = zbus::blocking::Proxy::new(&conn, "org.freedesktop.ScreenSaver", "/ScreenSaver", "org.freedesktop.ScreenSaver")?;
    // Subscribe first, so a lock between the two calls isn't missed.
    let signals = proxy.receive_signal("ActiveChanged")?;
    let active: bool = proxy.call("GetActive", &())?;
    if tx.send(Msg::ScreenLocked(active)).is_err() {
        return Ok(true);
    }
    for signal in signals {
        if let Ok(active) = signal.body().deserialize::<bool>()
            && tx.send(Msg::ScreenLocked(active)).is_err()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Watch the desktop's light/dark preference (org.freedesktop.appearance
/// color-scheme) and its KDE colour scheme.
pub fn watch_color_scheme(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        if let Err(err) = run_color_scheme(&tx) {
            eprintln!("pointkeys: not following the system color scheme ({err})");
        }
    });
}

/// color-scheme: 1 = prefer dark, 2 = prefer light, 0 = no preference.
fn is_dark(value: zbus::zvariant::OwnedValue) -> Option<bool> {
    u32::try_from(value).ok().map(|scheme| scheme == 1)
}

fn settings_proxy(conn: &zbus::blocking::Connection) -> zbus::Result<zbus::blocking::Proxy<'static>> {
    zbus::blocking::Proxy::new(conn, "org.freedesktop.portal.Desktop", "/org/freedesktop/portal/desktop", "org.freedesktop.portal.Settings")
}

/// The KDE colour scheme as the portal reports it (empty outside KDE).
fn read_scheme(proxy: &zbus::blocking::Proxy) -> Scheme {
    type All = std::collections::HashMap<String, std::collections::HashMap<String, zbus::zvariant::OwnedValue>>;
    let mut scheme = Scheme::new();
    let all: All = proxy.call("ReadAll", &(vec![format!("{COLORS_PREFIX}*")],)).unwrap_or_default();
    for (namespace, values) in all {
        let Some(group) = namespace.strip_prefix(COLORS_PREFIX) else { continue };
        for (key, value) in values {
            if let Ok(value) = String::try_from(value) {
                scheme.insert(format!("{group}/{key}"), value);
            }
        }
    }
    scheme
}

/// Settings whose change can mean new colours: switching schemes, the accent
/// colour, or (with some portal versions) a single colour.
fn is_scheme_change(namespace: &str, key: &str) -> bool {
    namespace.starts_with(COLORS_PREFIX)
        || (namespace == "org.kde.kdeglobals.General" && matches!(key, "ColorScheme" | "AccentColor"))
        || (namespace == "org.freedesktop.appearance" && key == "accent-color")
}

/// Read the KDE colour scheme once (for --render-png).
pub fn system_colors_now() -> Option<theme::Palette> {
    let conn = zbus::blocking::Connection::session().ok()?;
    let proxy = settings_proxy(&conn).ok()?;
    theme::from_kde(&read_scheme(&proxy))
}

fn run_color_scheme(tx: &Sender<Msg>) -> zbus::Result<()> {
    let conn = zbus::blocking::Connection::session()?;
    let proxy = settings_proxy(&conn)?;
    let value: zbus::zvariant::OwnedValue = proxy.call("ReadOne", &("org.freedesktop.appearance", "color-scheme"))?;
    if let Some(dark) = is_dark(value) {
        let _ = tx.send(Msg::SystemDark(dark));
    }
    let mut palette = theme::from_kde(&read_scheme(&proxy));
    let _ = tx.send(Msg::SystemColors(palette));
    for signal in proxy.receive_signal("SettingChanged")? {
        let Ok((namespace, key, value)) = signal.body().deserialize::<(String, String, zbus::zvariant::OwnedValue)>() else {
            continue;
        };
        let sent = if namespace == "org.freedesktop.appearance" && key == "color-scheme" {
            is_dark(value).map(|dark| tx.send(Msg::SystemDark(dark)))
        } else if is_scheme_change(&namespace, &key) {
            // The portal reports a scheme switch as one change (ColorScheme),
            // not one per colour, so read the whole scheme again.
            let new = theme::from_kde(&read_scheme(&proxy));
            (new != palette).then(|| {
                palette = new;
                tx.send(Msg::SystemColors(new))
            })
        } else {
            None
        };
        if matches!(sent, Some(Err(_))) {
            break;
        }
    }
    Ok(())
}

/// Show a desktop notification (org.freedesktop.Notifications), off the main thread.
pub fn notify(summary: impl Into<String>, body: impl Into<String>) {
    send_notification(summary.into(), body.into(), -1);
}

/// A notification that stays until it's closed: the keyboard can cover the
/// corner where it appears, so one that disappears after a few seconds could
/// go unseen.
pub fn alert(summary: impl Into<String>, body: impl Into<String>) {
    send_notification(summary.into(), body.into(), 0);
}

fn send_notification(summary: String, body: String, timeout_ms: i32) {
    std::thread::spawn(move || {
        let result = (|| -> zbus::Result<u32> {
            let conn = zbus::blocking::Connection::session()?;
            let proxy = zbus::blocking::Proxy::new(
                &conn,
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
            )?;
            // Naming the desktop file lets Plasma keep the notification in its
            // history; without it, a missed one is gone.
            let hints = std::collections::HashMap::from([("desktop-entry", zbus::zvariant::Value::from("pointkeys"))]);
            proxy.call("Notify", &("PointKeys", 0u32, "input-keyboard-virtual", &summary, &body, Vec::<&str>::new(), hints, timeout_ms))
        })();
        if let Err(err) = result {
            eprintln!("pointkeys: could not show a notification ({err})");
        }
    });
}
