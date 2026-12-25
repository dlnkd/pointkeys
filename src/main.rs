//! PointKeys: a small on-screen keyboard for KDE Plasma (Wayland), for mouse and touch.

mod app;
mod config;
mod ipc;
mod kde;
mod keymap;
mod keys;
mod layout;
mod modifiers;
mod predict;
mod render;
mod sink;
mod theme;
mod tray;
mod typing;
mod uinput;

pub enum Msg {
    Toggle,
    Show,
    Hide,
    Quit,
    Suggestions(bool),
    /// Record typed words and pairs to rank suggestions.
    Learning(bool),
    /// Clear learned words and pairs, in memory and on disk.
    ForgetLearned,
    FunctionRow(bool),
    AutoShow(bool),
    /// The screen was locked (true) or unlocked (false).
    ScreenLocked(bool),
    Theme(config::ThemeChoice),
    /// The desktop switched between dark (true) and light (false).
    SystemDark(bool),
    /// The desktop's KDE colour scheme changed (None: not available).
    SystemColors(Option<theme::Palette>),
    Group(u32),
    /// The tray menu is opening: drop the keyboard below it.
    TrayMenuOpened,
    /// The picture on the application launcher's button, ready to draw.
    LauncherLogo(render::Picture),
}

const USAGE: &str = "Usage: pointkeys [--toggle | --show | --hide | --quit | --version]\n\
With no option, starts the keyboard (or shows it if already running).";

fn main() {
    let arg = std::env::args().nth(1);
    let command = match arg.as_deref() {
        None => None,
        Some("--toggle") => Some("toggle"),
        Some("--show") => Some("show"),
        Some("--hide") => Some("hide"),
        Some("--quit") => Some("quit"),
        // Private child process. It never creates a keyboard or handles
        // the ordinary command line, even if KWin fails to respond.
        Some("--restart-input-method") => {
            let show = std::env::args().nth(2).as_deref() == Some("--show");
            std::process::exit(if kde::restart_input_method(show) { 0 } else { 1 });
        }
        Some("--render-png") => {
            // Hidden: draw the keyboard (default settings) to a PNG, e.g. for the README.
            let mut args = std::env::args().skip(2);
            let Some(path) = args.next() else {
                eprintln!("usage: pointkeys --render-png FILE [dark|light|system-colors] [typed-word]");
                std::process::exit(2);
            };
            let theme = args.next().and_then(|t| config::ThemeChoice::parse(&t)).unwrap_or(config::ThemeChoice::Dark);
            let word = args.next().unwrap_or_default();
            std::process::exit(if app::render_png(&path, theme, &word) { 0 } else { 1 });
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return;
        }
        Some("-V" | "--version") => {
            println!("pointkeys {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some(other) => {
            eprintln!("pointkeys: unknown option {other}\n{USAGE}");
            std::process::exit(2);
        }
    };

    config::move_old_dirs();

    if std::env::var_os("WAYLAND_SOCKET").is_some() {
        // Launched by KWin as the input method: take over from any manual
        // instance, and follow the saved visibility rather than --show.
        ipc::quit_and_wait(std::time::Duration::from_secs(2));
        let ok = app::run(app::Mode::Keyboard { force_visible: false });
        std::process::exit(if ok { 0 } else { 1 });
    }

    if let Some(command) = command {
        match ipc::send(command) {
            Ok(true) => return,
            _ if command == "toggle" || command == "show" => {} // not running: start it
            _ => {
                eprintln!("PointKeys is not running");
                std::process::exit(1);
            }
        }
    } else if matches!(ipc::send("show"), Ok(true)) {
        return;
    }

    // Not running yet. --show and --toggle both ask for the keyboard, so both
    // open it; with no option, it starts as it was left.
    let force_visible = matches!(command, Some("show" | "toggle"));
    if kde::start_as_input_method(force_visible) {
        return;
    }
    if !app::run(app::Mode::Keyboard { force_visible }) {
        std::process::exit(1);
    }
}
