use crate::tab_groups::{remove_pin, Span};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewMode {
    Grid,
    List,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SortBy {
    Name,
    Modified,
    Size,
    Kind,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub theme: Theme,
    pub glass_enabled: bool,
    pub opacity: f64,
    pub view_mode: ViewMode,
    pub thumb_size: u32,
    pub grid_columns: Option<u32>,
    pub folder_preview_percent: u32,
    pub folder_preview_delay_ms: u32,
    pub sort_by: SortBy,
    pub sort_asc: bool,
    pub dirs_first: bool,
    pub show_hidden: bool,
    pub restore_session: bool,
    pub cache_max_mb: u64,
    pub window_width: i32,
    pub window_height: i32,
    pub terminal_cmd: String,
    pub pinned_paths: Vec<PathBuf>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub pinned_groups: Vec<Span>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            theme: Theme::Light,
            glass_enabled: true,
            opacity: 0.86,
            view_mode: ViewMode::Grid,
            thumb_size: 168,
            grid_columns: None,
            folder_preview_percent: 60,
            folder_preview_delay_ms: 150,
            sort_by: SortBy::Name,
            sort_asc: true,
            dirs_first: true,
            show_hidden: false,
            restore_session: true,
            cache_max_mb: 512,
            window_width: 1240,
            window_height: 800,
            terminal_cmd: String::new(),
            pinned_paths: Vec::new(),
            pinned_groups: Vec::new(),
        }
    }
}

enum Change<'a> {
    Pin(&'a Path, bool),
    Layout(Vec<PathBuf>, Vec<Span>),
    Restore(bool),
}

impl Config {
    pub const MIN_THUMB: u32 = 96;
    // End of the automatic density range; larger zoom levels persist a column count.
    pub const AUTO_THUMB_LIMIT: u32 = 320;
    pub const MIN_PREVIEW_PERCENT: u32 = 30;
    pub const MAX_PREVIEW_DELAY_MS: u32 = 1000;

    pub fn home_dir() -> PathBuf {
        if let Some(val) = std::env::var_os("HFILE_HOME") {
            if !val.is_empty() {
                return PathBuf::from(val);
            }
        }
        let user_home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        user_home.join(".hfile")
    }

    pub fn config_path() -> PathBuf {
        Self::home_dir().join("config.toml")
    }

    pub fn thumb_cache_dir() -> PathBuf {
        Self::home_dir().join("cache").join("thumb")
    }

    pub fn strip_cache_dir() -> PathBuf {
        Self::home_dir().join("cache").join("strip")
    }

    pub fn ensure_dirs() -> std::io::Result<()> {
        fs::create_dir_all(Self::thumb_cache_dir())?;
        fs::create_dir_all(Self::strip_cache_dir())?;
        Ok(())
    }

    pub fn load() -> Self {
        let _ = Self::ensure_dirs();
        let path = Self::config_path();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let mut cfg: Config = toml::from_str(&text).unwrap_or_default();
                cfg.sanitize();
                cfg
            }
            Err(_) => {
                let cfg = Config::default();
                let _ = cfg.save();
                cfg
            }
        }
    }

    pub fn sanitize(&mut self) {
        self.opacity = self.opacity.clamp(0.55, 1.0);
        self.thumb_size = self
            .thumb_size
            .clamp(Self::MIN_THUMB, Self::AUTO_THUMB_LIMIT);
        self.grid_columns = self.grid_columns.filter(|&n| n > 0);
        self.folder_preview_percent = self
            .folder_preview_percent
            .clamp(Self::MIN_PREVIEW_PERCENT, 100);
        self.folder_preview_delay_ms = self.folder_preview_delay_ms.min(Self::MAX_PREVIEW_DELAY_MS);
        self.cache_max_mb = self.cache_max_mb.clamp(64, 8192);
        self.window_width = self.window_width.clamp(640, 3840);
        self.window_height = self.window_height.clamp(420, 2160);
    }

    pub fn effective_opacity(&self) -> f64 {
        if self.glass_enabled {
            self.opacity.clamp(0.55, 1.0)
        } else {
            1.0
        }
    }

    pub fn save(&self) -> std::io::Result<()> {
        self.persist(None).map(|_| ())
    }

    pub fn set_pinned(&mut self, path: &Path, pinned: bool) -> std::io::Result<()> {
        (self.pinned_paths, self.pinned_groups) = self.persist(Some(Change::Pin(path, pinned)))?;
        Ok(())
    }

    pub fn set_pin_layout(
        &mut self,
        paths: Vec<PathBuf>,
        groups: Vec<Span>,
    ) -> std::io::Result<()> {
        (self.pinned_paths, self.pinned_groups) =
            self.persist(Some(Change::Layout(paths, groups)))?;
        Ok(())
    }

    pub fn set_restore_session(&mut self, enabled: bool) -> std::io::Result<()> {
        self.persist(Some(Change::Restore(enabled)))?;
        self.restore_session = enabled;
        Ok(())
    }

    pub fn restore_enabled(dir: &Path) -> std::io::Result<bool> {
        let text = fs::read_to_string(dir.join("config.toml"))?;
        let cfg: Self = toml::from_str(&text).map_err(std::io::Error::other)?;
        Ok(cfg.restore_session)
    }

    // Merge shared preferences under a stable lock: config.toml itself is replaced by rename.
    fn persist(&self, change: Option<Change<'_>>) -> std::io::Result<(Vec<PathBuf>, Vec<Span>)> {
        let dir = Self::home_dir();
        fs::create_dir_all(&dir)?;
        let lock = fs::File::open(&dir)?;
        lock.lock()?;
        let path = Self::config_path();
        let mut cfg = self.clone();
        match fs::read_to_string(&path) {
            Ok(text) => {
                let latest: Config = toml::from_str(&text).map_err(std::io::Error::other)?;
                cfg.pinned_paths = latest.pinned_paths;
                cfg.pinned_groups = latest.pinned_groups;
                cfg.restore_session = latest.restore_session;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        match change {
            Some(Change::Layout(paths, groups)) => {
                if cfg.pinned_paths != self.pinned_paths || cfg.pinned_groups != self.pinned_groups
                {
                    return Err(std::io::Error::other("其他窗口已更新收藏，请重试"));
                }
                cfg.pinned_paths = paths;
                cfg.pinned_groups = groups;
            }
            Some(Change::Pin(path, false)) => {
                if let Some(i) = cfg.pinned_paths.iter().position(|p| p == path) {
                    cfg.pinned_paths.remove(i);
                    remove_pin(&mut cfg.pinned_groups, i);
                }
            }
            Some(Change::Pin(path, true)) if !cfg.pinned_paths.iter().any(|p| p == path) => {
                cfg.pinned_paths.push(path.to_owned());
            }
            Some(Change::Restore(enabled)) => {
                if !enabled {
                    crate::session::clear(&dir)?;
                }
                cfg.restore_session = enabled;
            }
            _ => (),
        }
        let tmp = dir.join(format!(".config.toml.{}.tmp", std::process::id()));
        let text = toml::to_string_pretty(&cfg).map_err(std::io::Error::other)?;
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &path)?;
        Ok((cfg.pinned_paths, cfg.pinned_groups))
    }

    pub fn default_start_dir() -> PathBuf {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
            .unwrap_or_else(|| PathBuf::from("/"))
    }
}

pub fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn shorten_home(path: &Path) -> String {
    let home = user_home();
    if let Ok(rel) = path.strip_prefix(&home) {
        if rel.as_os_str().is_empty() {
            return "~".to_string();
        }
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}
