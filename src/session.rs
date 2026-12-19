//! Only the first untargeted window owns the session. The lock stays on a
//! separate inode because each save replaces the snapshot by rename.
use crate::config::Config;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

const HISTORY: usize = 20;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TabSnapshot {
    pub path: PathBuf,
    pub pin: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub back: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forward: Vec<PathBuf>,
}

impl TabSnapshot {
    pub fn new(path: PathBuf, back: &[PathBuf], forward: &[PathBuf]) -> Self {
        let tail = |paths: &[PathBuf]| paths[paths.len().saturating_sub(HISTORY)..].to_vec();
        Self {
            path,
            pin: None,
            back: tail(back),
            forward: tail(forward),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    // Index in tabs, excluding idle bookmarks; not an index into the GTK strip.
    pub active: usize,
    pub tabs: Vec<TabSnapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups: Vec<crate::tab_groups::Span>,
}

pub struct Owner {
    _lock: File,
    dir: PathBuf,
}

impl Owner {
    pub fn acquire(dir: PathBuf) -> io::Result<Option<Self>> {
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("session.lock"))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self { _lock: lock, dir })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn load(&self) -> io::Result<Option<Session>> {
        let text = match fs::read_to_string(self.dir.join("session.toml")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        let session: Session = toml::from_str(&text).map_err(io::Error::other)?;
        // Do not stat paths here: an inactive tab may be on an offline volume.
        if session.active >= session.tabs.len()
            || session.tabs.iter().any(|t| !t.path.is_absolute())
        {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "无效的会话标签"));
        }
        Ok(Some(session))
    }

    pub fn save(&self, session: &Session) -> io::Result<()> {
        let text = toml::to_string(session).map_err(io::Error::other)?;
        // Serialize with explicit changes to the shared restore preference. A
        // stale window must not recreate a snapshot after the user opted out.
        let lock = File::open(&self.dir)?;
        lock.lock()?;
        if !Config::restore_enabled(&self.dir)? {
            return Ok(());
        }
        let tmp = self.dir.join(".session.toml.tmp");
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?
            .write_all(text.as_bytes())?;
        fs::rename(tmp, self.dir.join("session.toml"))
    }
}

pub fn clear(dir: &Path) -> io::Result<()> {
    match fs::remove_file(dir.join("session.toml")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_keeps_nearest_twenty_in_stack_order() {
        let paths: Vec<_> = (0..32).map(|n| PathBuf::from(format!("/{n}"))).collect();
        let tab = TabSnapshot::new("/current".into(), &paths, &paths[..21]);
        assert_eq!(tab.back, paths[12..]);
        assert_eq!(tab.forward, paths[1..21]);
    }

    #[test]
    fn exclusive_owner_roundtrips_offline_tabs_and_respects_opt_out() {
        let dir = std::env::temp_dir().join(format!("hfile-session-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let config = dir.join("config.toml");
        fs::write(&config, "pinned_paths = []").unwrap(); // pre-session config
        let acquire = || Owner::acquire(dir.clone()).unwrap();
        let owner = acquire().unwrap();
        assert!(owner.load().unwrap().is_none());
        let mut pin = TabSnapshot::new(dir.join("usb/sub"), &[dir.join("usb")], &[]);
        pin.pin = Some(dir.join("usb"));
        let session = Session {
            active: 1,
            groups: vec![],
            tabs: vec![
                pin,
                TabSnapshot::new(dir.join("工作"), &[], &[dir.join("next")]),
            ],
        };
        owner.save(&session).unwrap();
        assert!(acquire().is_none());
        drop(owner);
        let owner = acquire().unwrap();
        assert_eq!(owner.load().unwrap().unwrap(), session);
        fs::write(dir.join("session.toml"), "active = 3\ntabs = []").unwrap();
        assert!(owner.load().is_err());
        fs::write(&config, "restore_session = false").unwrap();
        clear(&dir).unwrap();
        owner.save(&session).unwrap();
        assert!(owner.load().unwrap().is_none());
        drop(owner);
        fs::remove_dir_all(dir).unwrap();
    }
}
