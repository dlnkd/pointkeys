//! ~/.config/pointkeys/config: simple `key = value` lines.

use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeChoice {
    Dark,
    Light,
    /// Use the desktop's KDE colour scheme (dark/light by preference without one).
    SystemColors,
}

impl ThemeChoice {
    pub const ALL: [ThemeChoice; 3] = [ThemeChoice::Dark, ThemeChoice::Light, ThemeChoice::SystemColors];

    pub fn name(self) -> &'static str {
        match self {
            ThemeChoice::Dark => "dark",
            ThemeChoice::Light => "light",
            ThemeChoice::SystemColors => "system-colors",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        // "system" was the light/dark-following theme, removed in 0.2.7. The
        // colour scheme theme also follows the desktop, so it takes its place.
        if value == "system" {
            return Some(ThemeChoice::SystemColors);
        }
        Self::ALL.into_iter().find(|t| t.name() == value)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// How solid the keys are. The panel behind them fades along.
    pub key_opacity: f32,
    /// How solid the panel is while the keys are fully solid. Not saved.
    pub panel_opacity: f32,
    pub suggestions: bool,
    /// Learn from typing to rank suggestions (only while suggestions are on).
    pub learning: bool,
    pub function_row: bool,
    /// Show when a text field gets focus, and hide again when it loses it.
    pub auto_show: bool,
    pub theme: ThemeChoice,
    pub start_visible: bool,
}

/// Below this, the letters are hard to read over a window as light (or, with
/// a light theme, as dark) as they are.
const MIN_OPACITY: f32 = 0.5;
const PANEL_OPACITY: f32 = 0.88;

impl Default for Config {
    fn default() -> Self {
        Config {
            x: 45,
            y: 45,
            width: 936,
            height: 343,
            key_opacity: 1.0,
            panel_opacity: PANEL_OPACITY,
            suggestions: true,
            learning: true,
            function_row: false,
            auto_show: false,
            theme: ThemeChoice::Dark,
            // Shown on first run; after that, it starts as it was left.
            start_visible: true,
        }
    }
}

/// An XDG base directory: `value` if it is an absolute path, else
/// `default` under `home`. The spec says to ignore an empty or relative
/// value, as the installer does; an empty one used to mean the working
/// directory, where there is no word list.
fn xdg_dir(value: Option<std::ffi::OsString>, home: Option<std::ffi::OsString>, default: &str) -> PathBuf {
    value.map(PathBuf::from).filter(|path| path.is_absolute()).unwrap_or_else(|| PathBuf::from(home.unwrap_or_default()).join(default))
}

fn xdg_config_home() -> PathBuf {
    xdg_dir(std::env::var_os("XDG_CONFIG_HOME"), std::env::var_os("HOME"), ".config")
}

fn xdg_data_home() -> PathBuf {
    xdg_dir(std::env::var_os("XDG_DATA_HOME"), std::env::var_os("HOME"), ".local/share")
}

pub fn config_dir() -> PathBuf {
    xdg_config_home().join("pointkeys")
}

pub fn data_dir() -> PathBuf {
    xdg_data_home().join("pointkeys")
}

/// PointKeys was called vboard-rs until 0.3.0: move its settings and learned
/// words to the new folders, so an upgrade keeps them.
pub fn move_old_dirs() {
    for base in [xdg_config_home(), xdg_data_home()] {
        if let Err(err) = merge_dir(&base.join("vboard-rs"), &base.join("pointkeys")) {
            eprintln!("pointkeys: could not move {}/vboard-rs: {err}", base.display());
        }
    }
}

/// Move `old` to `new`. If `new` already exists (install.sh puts the word
/// lists there first), move only the files it doesn't have yet, and remove
/// `old` once it's empty.
fn merge_dir(old: &Path, new: &Path) -> std::io::Result<()> {
    if !old.is_dir() {
        return Ok(());
    }
    if !new.exists() {
        return fs::rename(old, new);
    }
    for entry in fs::read_dir(old)? {
        let entry = entry?;
        let dest = new.join(entry.file_name());
        if !dest.exists() {
            fs::rename(entry.path(), dest)?;
        }
    }
    let _ = fs::remove_dir(old);
    Ok(())
}

/// Write via a temporary file and rename, so a crash or kill mid-write never
/// leaves a truncated file behind.
pub fn write_atomic(path: &std::path::Path, text: &str) -> std::io::Result<()> {
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, text)?;
    fs::rename(&tmp, path)
}

impl Config {
    fn path() -> PathBuf {
        config_dir().join("config")
    }

    pub fn load() -> Self {
        let mut config = Config::default();
        let Ok(text) = fs::read_to_string(Self::path()) else {
            return config;
        };
        for line in text.lines() {
            let Some((key, value)) = line.split_once('=') else { continue };
            let value = value.trim();
            match key.trim() {
                "x" => config.x = value.parse().unwrap_or(config.x),
                "y" => config.y = value.parse().unwrap_or(config.y),
                "width" => config.width = value.parse().unwrap_or(config.width),
                "height" => config.height = value.parse().unwrap_or(config.height),
                "key_opacity" => config.key_opacity = value.parse().unwrap_or(config.key_opacity).clamp(MIN_OPACITY, 1.0),
                // Until 0.5.11 this was the panel's, and the keys were solid.
                // Keep the panel as it was, as far as the keys can follow.
                "opacity" => {
                    let panel = value.parse().unwrap_or(PANEL_OPACITY);
                    config.key_opacity = ((panel / PANEL_OPACITY * 100.0).round() / 100.0).clamp(MIN_OPACITY, 1.0);
                }
                "suggestions" => config.suggestions = value == "true",
                "learning" => config.learning = value == "true",
                "function_row" => config.function_row = value == "true",
                "auto_show" => config.auto_show = value == "true",
                "theme" => config.theme = ThemeChoice::parse(value).unwrap_or(config.theme),
                "start_visible" => config.start_visible = value == "true",
                _ => {}
            }
        }
        config
    }

    /// Change the keys' opacity by `percent`, in whole percents. Returns the part of
    /// a percent left over, for the next call: a high-resolution wheel sends
    /// many small steps.
    pub fn change_opacity(&mut self, percent: f32) -> f32 {
        let whole = percent.trunc();
        self.key_opacity = (((self.key_opacity * 100.0).round() + whole) / 100.0).clamp(MIN_OPACITY, 1.0);
        percent - whole
    }

    pub fn save(&self) {
        let _ = fs::create_dir_all(config_dir());
        let text = format!(
            "x = {}\ny = {}\nwidth = {}\nheight = {}\nkey_opacity = {}\nsuggestions = {}\nlearning = {}\nfunction_row = {}\nauto_show = {}\ntheme = {}\nstart_visible = {}\n",
            self.x,
            self.y,
            self.width,
            self.height,
            self.key_opacity,
            self.suggestions,
            self.learning,
            self.function_row,
            self.auto_show,
            self.theme.name(),
            self.start_visible
        );
        if let Err(err) = write_atomic(&Self::path(), &text) {
            eprintln!("pointkeys: could not save config: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("pointkeys-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn opacity_changes_in_whole_percents_and_keeps_the_rest() {
        let mut config = Config::default();
        assert_eq!(config.change_opacity(-5.0), 0.0);
        assert_eq!(config.key_opacity, 0.95);
        // Eight steps of an eighth of a notch make one notch.
        let rest = (0..8).fold(0.0, |rest, _| config.change_opacity(rest + 5.0 / 8.0));
        assert_eq!((config.key_opacity, rest), (1.0, 0.0));
        config.change_opacity(50.0);
        assert_eq!(config.key_opacity, 1.0);
        config.change_opacity(-500.0);
        assert_eq!(config.key_opacity, MIN_OPACITY);
    }

    #[test]
    fn old_dir_is_renamed_when_new_is_missing() {
        let dir = scratch("rename");
        let (old, new) = (dir.join("vboard-rs"), dir.join("pointkeys"));
        fs::create_dir(&old).unwrap();
        fs::write(old.join("config"), "theme = light\n").unwrap();
        merge_dir(&old, &new).unwrap();
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(new.join("config")).unwrap(), "theme = light\n");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn learned_words_join_a_fresh_install() {
        let dir = scratch("merge");
        let (old, new) = (dir.join("vboard-rs"), dir.join("pointkeys"));
        fs::create_dir(&old).unwrap();
        fs::create_dir(&new).unwrap();
        fs::write(old.join("learned.txt"), "shap\n").unwrap();
        fs::write(old.join("words.txt"), "old list").unwrap();
        fs::write(new.join("words.txt"), "new list").unwrap();
        merge_dir(&old, &new).unwrap();
        assert_eq!(fs::read_to_string(new.join("learned.txt")).unwrap(), "shap\n");
        assert_eq!(fs::read_to_string(new.join("words.txt")).unwrap(), "new list");
        // The stale word list stays behind, so the old folder isn't empty.
        assert!(old.join("words.txt").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_or_relative_xdg_dir_is_ignored() {
        let home = Some("/home/me".into());
        let dir = |value: Option<&str>| xdg_dir(value.map(Into::into), home.clone(), ".local/share");
        assert_eq!(dir(Some("/data")), PathBuf::from("/data"));
        for value in [None, Some(""), Some("data"), Some("./data")] {
            assert_eq!(dir(value), PathBuf::from("/home/me/.local/share"), "{value:?}");
        }
    }

    #[test]
    fn nothing_to_move() {
        let dir = scratch("none");
        merge_dir(&dir.join("vboard-rs"), &dir.join("pointkeys")).unwrap();
        assert!(!dir.join("pointkeys").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
