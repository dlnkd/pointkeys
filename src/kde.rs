//! Desktop state over D-Bus: the active keyboard layout (KDE's org.kde.keyboard;
//! an unfocused client never receives the layout group on wl_keyboard) and the
//! light/dark preference and the KDE colour scheme (xdg-desktop-portal). And
//! KWin's virtual keyboard setting, to have KWin start a copy started by hand,
//! and the logo of Plasma's application launcher, for the Super key.

use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use smithay_client_toolkit::reexports::calloop::channel::Sender;

use crate::Msg;
use crate::render::Picture;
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
    // Another desktop can have a kwinrc left from Plasma, but no KWin to read it.
    if std::env::var_os("WAYLAND_DISPLAY").is_none_or(|display| display.is_empty()) || !on_plasma() {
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

fn on_plasma() -> bool {
    std::env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktops| desktops.split(':').any(|desktop| desktop == "KDE"))
}

/// The side, in pixels, at which `launcher_logo` has the logo drawn: more
/// than a key ever shows of it.
const LOGO_SIZE: u32 = 160;

/// Look for the picture on the button of Plasma's application launcher,
/// for the Super key: a click on that key opens the launcher, and on a real
/// keyboard that key has a logo too, not a name. Not on the main thread: it
/// runs two programs.
pub fn find_launcher_logo(tx: Sender<Msg>) {
    std::thread::spawn(move || {
        if let Some(logo) = launcher_logo(true) {
            let _ = tx.send(Msg::LauncherLogo(logo));
        }
    });
}

/// Try the chosen icon first, then Plasma's own. An unreadable or blank
/// picture should not prevent trying the next candidate.
pub fn launcher_logo(chosen: bool) -> Option<Picture> {
    if !on_plasma() {
        return None;
    }
    let panels = crate::config::config_dir().with_file_name("plasma-org.kde.plasma.desktop-appletsrc");
    let panels = if chosen { std::fs::read_to_string(panels).unwrap_or_default() } else { String::new() };
    launcher_icons(&panels).into_iter().chain(["start-here-kde-symbolic", "start-here-kde"]).find_map(launcher_picture)
}

/// The icons chosen for the launchers in Plasma's panels: a name in the icon
/// theme, or an image file. In the panels' settings, a launcher has a group
/// with its `plugin`, and its icon in that group's `[Configuration][General]`
/// if it isn't the default one.
fn launcher_icons(panels: &str) -> Vec<&str> {
    const LAUNCHERS: [&str; 3] = ["org.kde.plasma.kickoff", "org.kde.plasma.kicker", "org.kde.plasma.kickerdash"];
    let mut group = "";
    let mut entries = Vec::new();
    for line in panels.lines().map(str::trim) {
        if line.starts_with('[') {
            group = line;
        } else if let Some((key, value)) = line.split_once('=') {
            entries.push((group, key, value));
        }
    }
    let launchers: Vec<String> = entries
        .iter()
        .filter(|(_, key, value)| *key == "plugin" && LAUNCHERS.contains(value))
        .map(|(group, ..)| format!("{group}[Configuration][General]"))
        .collect();
    let chosen = entries.iter().filter(|(group, key, value)| *key == "icon" && !value.is_empty() && launchers.iter().any(|l| l == group));
    chosen.map(|&(.., value)| value).collect()
}

/// A selected file can be a large photo. Limit both the read and the
/// decoded bitmap before allocating it. Bad icons fall through to the theme.
fn read_logo(path: &Path) -> Option<Picture> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let info = path.metadata().ok()?;
    if !info.is_file() || info.len() > MAX_BYTES {
        return None;
    }
    let mut data = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_BYTES + 1).read_to_end(&mut data).ok()?;
    if data.len() as u64 > MAX_BYTES {
        return None;
    }
    Picture::from_png(&data, LOGO_SIZE)
}

/// Resolve a theme name or a local image. Qt's helpers run offscreen.
fn launcher_picture(name: &str) -> Option<Picture> {
    let tool = |program: &str| {
        let mut tool = Command::new(program);
        tool.env("QT_QPA_PLATFORM", "offscreen");
        tool
    };
    let file = if name.starts_with('/') {
        PathBuf::from(name)
    } else {
        if name.starts_with('-') {
            return None;
        }
        let found = tool("kiconfinder6").arg(name).output().ok()?;
        if !found.status.success() {
            return None;
        }
        PathBuf::from(String::from_utf8(found.stdout).ok()?.trim())
    };
    if !file.is_absolute() || !file.is_file() {
        return None;
    }
    let ext = file.extension()?.to_str()?;
    if ext.eq_ignore_ascii_case("png") {
        return read_logo(&file);
    }
    if !ext.eq_ignore_ascii_case("svg") && !ext.eq_ignore_ascii_case("svgz") {
        return None;
    }
    // Never use an existing output file, even without XDG_RUNTIME_DIR.
    let root = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_absolute()).unwrap_or_else(std::env::temp_dir);
    let dir = root.join(format!("pointkeys-logo-{}", std::process::id()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir).ok()?;
    let png = dir.join("icon.png");
    let size = LOGO_SIZE.to_string();
    let result = tool("ksvgtopng").args([&size, &size]).arg(&file).arg(&png).status();
    let picture = result.ok().filter(|s| s.success()).and_then(|_| read_logo(&png));
    let _ = std::fs::remove_file(&png);
    let _ = std::fs::remove_dir(dir);
    picture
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

#[cfg(test)]
mod tests {
    #[test]
    fn a_launcher_icon_is_read_from_the_panels_settings() {
        let panels = "[Containments][2][Applets][3]\nimmutability=1\nplugin=org.kde.plasma.kickoff\n\n\
                      [Containments][2][Applets][3][Configuration]\npopupHeight=509\n\n\
                      [Containments][2][Applets][3][Configuration][General]\nfavoritesPortedToKAstats=true\nicon=start-here\n\n\
                      [Containments][2][Applets][4]\nplugin=org.kde.plasma.folder\n\n\
                      [Containments][2][Applets][4][Configuration][General]\nicon=folder-favorites\n\n\
                      [Containments][8][Applets][30]\nplugin=org.kde.plasma.kicker\n\n\
                      [Containments][8][Applets][30][Configuration][General]\nicon=/home/me/logo.png\n";
        assert_eq!(super::launcher_icons(panels), ["start-here", "/home/me/logo.png"]);
        // The default icon isn't in the settings.
        let default = "[Containments][2][Applets][3]\nplugin=org.kde.plasma.kickoff\n\n\
                       [Containments][2][Applets][3][Configuration][General]\nfavoritesPortedToKAstats=true\n";
        assert!(super::launcher_icons(default).is_empty());
        assert!(super::launcher_icons("").is_empty());
    }
}
