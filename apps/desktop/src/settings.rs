//! Preferences the desktop application remembers between runs.
//!
//! Stored beside the recent-files list as plain JSON. Like that list, it is a
//! convenience and never a dependency: a missing or corrupt file means the
//! defaults, logged and otherwise ignored.
//!
//! Kept apart from `config.toml` on purpose. That file is layered (defaults,
//! user, project, flags), edited by hand, and shared with the command line;
//! a colour theme is none of those things, and the application never writes
//! to a file someone may be editing.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The colour theme of the application's own interface.
///
/// Pages are drawn as the document says regardless; `I` inverts them, which
/// is a separate choice about the document rather than about the window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    /// Light text on a dark background.
    #[default]
    Dark,
    /// Dark text on a light background.
    Light,
    /// Whatever Windows (or the desktop environment) is set to.
    System,
}

impl Theme {
    /// The same choice in egui's terms.
    #[must_use]
    pub const fn preference(self) -> egui::ThemePreference {
        match self {
            Self::Dark => egui::ThemePreference::Dark,
            Self::Light => egui::ThemePreference::Light,
            Self::System => egui::ThemePreference::System,
        }
    }

    /// The next theme in the cycle the toolbar button and shortcut step
    /// through.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Dark => Self::Light,
            Self::Light => Self::System,
            Self::System => Self::Dark,
        }
    }

    /// Short label for the toolbar.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dark => "🌙 Dark",
            Self::Light => "☀ Light",
            Self::System => "💻 System",
        }
    }
}

/// Everything remembered.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Settings {
    /// The interface colour theme.
    #[serde(default)]
    pub theme: Theme,
}

impl Settings {
    /// Read the settings, or the defaults if the file is missing or unreadable.
    #[must_use]
    pub fn load() -> Self {
        Self::path().map_or_else(Self::default, |path| Self::load_from(&path))
    }

    /// Write the settings. Failures are logged, never raised.
    pub fn save(&self) {
        if let Some(path) = Self::path() {
            self.save_to(&path);
        }
    }

    fn load_from(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|e| {
                tracing::warn!(path = %path.display(), "settings are unreadable: {e}");
                Self::default()
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                tracing::warn!(path = %path.display(), "could not read settings: {e}");
                Self::default()
            }
        }
    }

    fn save_to(&self, path: &Path) {
        let Some(parent) = path.parent() else { return };
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(path = %parent.display(), "could not create config directory: {e}");
            return;
        }
        match serde_json::to_string_pretty(self) {
            Ok(text) => {
                if let Err(e) = std::fs::write(path, text) {
                    tracing::warn!(path = %path.display(), "could not save settings: {e}");
                }
            }
            Err(e) => tracing::warn!("could not serialize settings: {e}"),
        }
    }

    fn path() -> Option<PathBuf> {
        directories::ProjectDirs::from("dev", "ypdf", "ypdf")
            .map(|d| d.config_dir().join("settings.json"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // `load_from` / `save_to` with a scratch path: these tests must not touch
    // the real user profile.

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("ypdf-desktop-settings")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("settings.json")
    }

    #[test]
    fn the_default_keeps_the_dark_theme_existing_users_have() {
        assert_eq!(Settings::default().theme, Theme::Dark);
    }

    #[test]
    fn a_saved_theme_comes_back() {
        let path = scratch("round-trip");
        for theme in [Theme::Light, Theme::System, Theme::Dark] {
            Settings { theme }.save_to(&path);
            assert_eq!(Settings::load_from(&path).theme, theme);
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("\"dark\""), "readable by hand: {text}");
    }

    #[test]
    fn a_missing_or_broken_file_means_the_defaults() {
        let path = scratch("broken");
        assert_eq!(Settings::load_from(&path), Settings::default());

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for text in ["not json", r#"{"theme": "purple"}"#] {
            std::fs::write(&path, text).unwrap();
            assert_eq!(Settings::load_from(&path), Settings::default(), "{text}");
        }

        // A file from an older version, without the field, is still read.
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(Settings::load_from(&path), Settings::default());
    }

    #[test]
    fn the_cycle_visits_every_theme_and_returns() {
        let mut theme = Theme::Dark;
        let mut seen = vec![theme];
        for _ in 0..2 {
            theme = theme.next();
            seen.push(theme);
        }
        assert_eq!(seen, [Theme::Dark, Theme::Light, Theme::System]);
        assert_eq!(theme.next(), Theme::Dark);
    }
}
