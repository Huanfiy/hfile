//! One address-bar session: shallow discovery plus explicit, unbounded destinations.
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Write};
use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
use std::path::{Path, PathBuf};

const DEPTH: usize = 4;
const RECENT: usize = 100;
const LIMIT: usize = 10;

pub fn explicit_path(input: &str, home: &Path, current: &Path) -> Option<PathBuf> {
    let path = Path::new(input.trim());
    if let Ok(rest) = path.strip_prefix("~") {
        return Some(if rest.as_os_str().is_empty() {
            home.to_owned()
        } else {
            home.join(rest)
        });
    }
    (path.is_absolute() || path.starts_with(".") || path.starts_with(".."))
        .then(|| current.join(path))
}

// NUL separates Unix paths, including those containing newlines or non-UTF8 bytes.
fn recent(store: &Path) -> io::Result<Vec<PathBuf>> {
    let data = match fs::read(store.join("recent_dirs")) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        result => result?,
    };
    Ok(data
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| PathBuf::from(OsStr::from_bytes(s)))
        .collect())
}

pub fn remember(store: &Path, path: &Path) -> io::Result<()> {
    // Separate windows are separate processes. Merge one visit under the config lock.
    let lock = fs::File::open(store)?;
    lock.lock()?;
    let mut paths = recent(store)?;
    if paths.first().is_some_and(|p| p == path) {
        return Ok(());
    }
    paths.retain(|p| p != path);
    paths.insert(0, path.to_owned());
    let mut data = Vec::new();
    for dir in paths.iter().take(RECENT) {
        data.extend_from_slice(dir.as_os_str().as_bytes());
        data.push(0);
    }
    let tmp = store.join(".recent_dirs.tmp");
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)?
        .write_all(&data)?;
    fs::rename(tmp, store.join("recent_dirs"))
}

struct Candidate {
    path: PathBuf,
    name: String,
    context: String,
    pinned: bool,
    recency: usize,
    depth: usize,
}

pub struct Directories(Vec<Candidate>);

impl Directories {
    pub fn scan(home: &Path, store: &Path, pins: &[PathBuf], hidden: bool) -> Self {
        let pins: HashSet<_> = pins.iter().cloned().collect();
        let mut seen = HashSet::new();
        let mut entries = Vec::new();
        let mut add = |path: PathBuf, recency| {
            if !seen.insert(path.clone()) {
                return;
            }
            let relative = path.strip_prefix(home).unwrap_or(&path);
            entries.push(Candidate {
                name: path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase(),
                context: relative.to_string_lossy().to_lowercase(),
                pinned: pins.contains(&path),
                recency,
                depth: relative.components().count(),
                path,
            });
        };
        // Keep recent paths first and in visit order for the empty query.
        let history = recent(store).unwrap_or_default();
        let visits = history
            .iter()
            .enumerate()
            .chain(pins.iter().map(|p| (RECENT, p)));
        for (rank, path) in visits {
            let relative = path.strip_prefix(home).unwrap_or(path);
            if !hidden && relative.iter().any(is_hidden) {
                continue;
            }
            if path.is_dir() {
                add(path.clone(), rank);
            }
        }
        walk(home, DEPTH, hidden, &mut |path| add(path, RECENT));
        Self(entries)
    }

    pub fn results(&self, input: &str, current: &Path) -> Vec<PathBuf> {
        let query = input.to_lowercase();
        let mut words = query.split_whitespace();
        let Some(last) = words.next_back() else {
            return self
                .0
                .iter()
                .take_while(|c| c.recency < RECENT)
                .filter(|c| c.path != current)
                .take(LIMIT)
                .map(|c| c.path.clone())
                .collect();
        };
        let mut matches: Vec<_> = self
            .0
            .iter()
            .filter(|c| c.name.contains(last) && words.clone().all(|word| c.context.contains(word)))
            .collect();
        matches.sort_unstable_by_key(|c| {
            (
                c.name != last,
                !c.name.starts_with(last),
                !c.pinned,
                c.recency,
                c.depth,
                &c.path,
            )
        });
        matches
            .into_iter()
            .take(LIMIT)
            .map(|c| c.path.clone())
            .collect()
    }
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_bytes().first() == Some(&b'.')
}

fn walk(root: &Path, depth: usize, hidden: bool, add: &mut impl FnMut(PathBuf)) {
    let Ok(children) = fs::read_dir(root) else {
        return;
    };
    for child in children.flatten() {
        if (!hidden && is_hidden(&child.file_name()))
            || !child.file_type().is_ok_and(|t| t.is_dir())
        {
            continue;
        }
        let path = child.path();
        if depth > 1 {
            walk(&path, depth - 1, hidden, add);
        }
        add(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_explicit_prefixes_bypass_search() {
        let home = Path::new("/home/test");
        let current = Path::new("/work");
        for input in ["", "ai comfy", "pc_cfg", ".hidden", "~notes"] {
            assert_eq!(explicit_path(input, home, current), None);
        }
        for (input, expected) in [
            ("~", home),
            ("~/two words", Path::new("/home/test/two words")),
            (".", current),
            ("./dir", Path::new("/work/dir")),
            ("../x", Path::new("/work/../x")),
            ("/tmp", Path::new("/tmp")),
        ] {
            assert_eq!(
                explicit_path(input, home, current).as_deref(),
                Some(expected)
            );
        }
    }

    #[test]
    fn shallow_scan_merges_deep_destinations_and_ranks_by_name_first() {
        let store = std::env::temp_dir().join(format!("hfile-jump-scan-{}", std::process::id()));
        let home = store.join("home");
        let deep = home.join("a/b/c/d");
        let pin = deep.join("Src");
        let visited = deep.join("other/src");
        let hidden = home.join(".private/src");
        let shallow = home.join("a/src");
        for path in [
            &pin,
            &visited,
            &hidden,
            &shallow,
            &deep.join("no/src"),
            &home.join("src-extra"),
            &home.join("my-src"),
        ] {
            fs::create_dir_all(path).unwrap();
        }
        fs::write(home.join("src-file"), b"").unwrap();
        std::os::unix::fs::symlink(&deep, home.join("alias")).unwrap();
        for path in [&visited, &shallow, &hidden, &visited] {
            remember(&store, path).unwrap();
        }
        let scan = |show| Directories::scan(&home, &store, std::slice::from_ref(&pin), show);
        let dirs = scan(false);
        assert_eq!(dirs.results("", &visited), vec![shallow.clone()]);
        assert_eq!(
            dirs.results("sRC", &home),
            vec![
                pin.clone(),
                visited.clone(),
                shallow,
                home.join("src-extra"),
                home.join("my-src")
            ]
        );
        assert_eq!(dirs.results("OTHER  src", &home), vec![visited]);
        assert_eq!(dirs.results("a/b d", &home), vec![deep]);
        assert_eq!(scan(true).results("private src", &home), vec![hidden]);
        fs::remove_dir_all(store).unwrap();
    }

    #[test]
    fn history_moves_to_front_and_caps_distinct_visits() {
        let store = std::env::temp_dir().join(format!("hfile-jump-recent-{}", std::process::id()));
        fs::create_dir(&store).unwrap();
        for i in 0..=RECENT {
            remember(&store, &store.join(i.to_string())).unwrap();
        }
        remember(&store, &store.join("1")).unwrap();
        let paths = recent(&store).unwrap();
        assert_eq!(paths.len(), RECENT);
        assert_eq!(paths[0], store.join("1"));
        assert_eq!(paths[1], store.join(RECENT.to_string()));
        assert!(!paths.contains(&store.join("0")));
        fs::remove_dir_all(store).unwrap();
    }
}
