use crate::config::SortBy;
use gtk4::gio;
use gtk4::glib;
use gtk4::prelude::*;
use std::cmp::Ordering;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MediaKind {
    Folder = 0,
    Image = 1,
    Video = 2,
    Audio = 3,
    Document = 4,
    Archive = 5,
    Code = 6,
    Other = 7,
}

impl MediaKind {
    pub fn from_ext(ext_lower: &str) -> Self {
        match ext_lower {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico" | "svg"
            | "avif" | "heic" | "heif" | "jxl" => Self::Image,
            "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "flv" | "wmv" | "ts" | "mts"
            | "m2ts" | "3gp" | "ogv" | "mpg" | "mpeg" => Self::Video,
            "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "wma" => Self::Audio,
            "pdf" | "md" | "txt" | "doc" | "docx" | "xls" | "xlsx" | "ppt" | "pptx" | "odt"
            | "epub" | "csv" => Self::Document,
            "zip" | "tar" | "gz" | "bz2" | "xz" | "zst" | "7z" | "rar" | "deb" | "rpm" | "iso"
            | "tgz" | "tbz2" | "tbz" | "txz" | "tzst" | "cbz" | "cbr" | "cb7" => Self::Archive,
            "rs" | "c" | "h" | "cpp" | "hpp" | "cc" | "py" | "js" | "tsx" | "jsx" | "go"
            | "java" | "kt" | "sh" | "zsh" | "bash" | "toml" | "yaml" | "yml" | "json" | "xml"
            | "html" | "css" | "sql" | "lua" | "cmake" => Self::Code,
            _ => Self::Other,
        }
    }

    pub fn is_raster_image(ext_lower: &str) -> bool {
        matches!(
            ext_lower,
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "tif" | "tiff" | "ico"
        )
    }

    pub fn is_svg(ext_lower: &str) -> bool {
        ext_lower == "svg"
    }

    pub fn is_video(ext_lower: &str) -> bool {
        Self::from_ext(ext_lower) == Self::Video
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Folder => "文件夹",
            Self::Image => "图片",
            Self::Video => "视频",
            Self::Audio => "音频",
            Self::Document => "文档",
            Self::Archive => "压缩包",
            Self::Code => "代码",
            Self::Other => "文件",
        }
    }

    pub fn icon_name(self) -> &'static str {
        match self {
            Self::Folder => "folder-symbolic",
            Self::Image => "image-x-generic-symbolic",
            Self::Video => "video-x-generic-symbolic",
            Self::Audio => "audio-x-generic-symbolic",
            Self::Document => "x-office-document-symbolic",
            Self::Archive => "package-x-generic-symbolic",
            Self::Code => "text-x-script-symbolic",
            Self::Other => "text-x-generic-symbolic",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMeta {
    pub path: PathBuf,
    pub name: String,
    pub name_lower: String,
    pub ext_lower: String,
    pub kind: MediaKind,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub mtime_secs: i64,
    pub mtime_nanos: u32,
    pub hidden: bool,
}

impl FileMeta {
    pub fn from_dir_entry(entry: fs::DirEntry) -> Option<Self> {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let hidden = name.starts_with('.');

        let sym_meta = fs::symlink_metadata(&path).ok();
        let is_symlink = sym_meta
            .as_ref()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);

        // Follow symlink to determine whether target is a directory; fall back to symlink metadata if broken.
        let meta = if is_symlink {
            fs::metadata(&path).ok().or(sym_meta)
        } else {
            sym_meta
        };
        let (is_dir, size, mtime_secs, mtime_nanos) = match meta {
            Some(m) => {
                let (s, ns) = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| (d.as_secs() as i64, d.subsec_nanos()))
                    .unwrap_or((0, 0));
                (m.is_dir(), if m.is_dir() { 0 } else { m.len() }, s, ns)
            }
            None => (false, 0, 0, 0),
        };

        let name_lower = name.to_lowercase();
        let ext_lower = if is_dir {
            String::new()
        } else {
            path.extension()
                .and_then(|e| e.to_str())
                .map(|e| e.to_ascii_lowercase())
                .unwrap_or_default()
        };
        let kind = if is_dir {
            MediaKind::Folder
        } else {
            MediaKind::from_ext(&ext_lower)
        };

        Some(Self {
            path,
            name,
            name_lower,
            ext_lower,
            kind,
            is_dir,
            is_symlink,
            size,
            mtime_secs,
            mtime_nanos,
            hidden,
        })
    }

    pub fn supports_thumb(&self) -> bool {
        !self.is_dir
            && (MediaKind::is_raster_image(&self.ext_lower)
                || MediaKind::is_svg(&self.ext_lower)
                || MediaKind::is_video(&self.ext_lower))
    }
}

pub fn scan_directory(dir: &Path) -> Result<Vec<FileMeta>, String> {
    let rd = fs::read_dir(dir).map_err(|e| format!("无法读取目录 {}: {}", dir.display(), e))?;
    let mut out = Vec::with_capacity(128);
    for entry in rd.flatten() {
        if let Some(meta) = FileMeta::from_dir_entry(entry) {
            out.push(meta);
        }
    }
    Ok(out)
}

pub fn sort_entries(entries: &mut [FileMeta], sort_by: SortBy, sort_asc: bool, dirs_first: bool) {
    entries.sort_by(|a, b| {
        if dirs_first && a.is_dir != b.is_dir {
            return if a.is_dir {
                Ordering::Less
            } else {
                Ordering::Greater
            };
        }

        let ord = match sort_by {
            SortBy::Name => natural_cmp(&a.name_lower, &b.name_lower),
            SortBy::Modified => a
                .mtime_secs
                .cmp(&b.mtime_secs)
                .then_with(|| a.mtime_nanos.cmp(&b.mtime_nanos))
                .then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
            SortBy::Size => a
                .size
                .cmp(&b.size)
                .then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
            SortBy::Kind => a
                .kind
                .cmp(&b.kind)
                .then_with(|| a.ext_lower.cmp(&b.ext_lower))
                .then_with(|| natural_cmp(&a.name_lower, &b.name_lower)),
        };

        if sort_asc {
            ord
        } else {
            ord.reverse()
        }
    });
}

/// Natural ASCII-digit-aware comparison (`img_2.png` < `img_10.png`).
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut i, mut j) = (0, 0);

    while i < ab.len() && j < bb.len() {
        if ab[i].is_ascii_digit() && bb[j].is_ascii_digit() {
            let i0 = i;
            let j0 = j;
            while i < ab.len() && ab[i] == b'0' {
                i += 1;
            }
            while j < bb.len() && bb[j] == b'0' {
                j += 1;
            }
            let i_start = i;
            let j_start = j;
            while i < ab.len() && ab[i].is_ascii_digit() {
                i += 1;
            }
            while j < bb.len() && bb[j].is_ascii_digit() {
                j += 1;
            }
            let a_digits = &ab[i_start..i];
            let b_digits = &bb[j_start..j];
            let ord = a_digits
                .len()
                .cmp(&b_digits.len())
                .then_with(|| a_digits.cmp(b_digits));
            if ord != Ordering::Equal {
                return ord;
            }
            // Shorter leading zeros first for determinism
            let z_ord = (i - i0).cmp(&(j - j0));
            if z_ord != Ordering::Equal {
                return z_ord;
            }
        } else {
            if ab[i] != bb[j] {
                return ab[i].cmp(&bb[j]);
            }
            i += 1;
            j += 1;
        }
    }
    ab.len().cmp(&bb.len())
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    const TB: f64 = GB * 1024.0;
    let b = bytes as f64;
    if bytes < 1024 {
        format!("{} B", bytes)
    } else if b < MB {
        format!("{:.1} KB", b / KB)
    } else if b < GB {
        format!("{:.1} MB", b / MB)
    } else if b < TB {
        format!("{:.2} GB", b / GB)
    } else {
        format!("{:.2} TB", b / TB)
    }
}

pub fn format_duration(duration_ms: u32) -> String {
    if duration_ms == 0 {
        return String::new();
    }
    let total_secs = duration_ms / 1000;
    let h = total_secs / 3600;
    let m = (total_secs % 3600) / 60;
    let s = total_secs % 60;
    if h > 0 {
        format!("{}:{:02}:{:02}", h, m, s)
    } else {
        format!("{:02}:{:02}", m, s)
    }
}

pub fn format_mtime(mtime_secs: i64) -> String {
    if mtime_secs <= 0 {
        return String::from("-");
    }
    if let Ok(dt) = glib::DateTime::from_unix_local(mtime_secs) {
        if let Ok(s) = dt.format("%Y-%m-%d %H:%M") {
            return s.to_string();
        }
    }
    String::from("-")
}

fn launch_context_with_original_env() -> gio::AppLaunchContext {
    let context = gio::AppLaunchContext::new();
    for (key, value) in crate::ORIGINAL_ENV.get().into_iter().flatten() {
        match value {
            Some(v) => context.setenv(key, v),
            None => context.unsetenv(key),
        }
    }
    context
}

pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    let uri = gio::File::for_path(path).uri();
    let context = launch_context_with_original_env();
    gio::AppInfo::launch_default_for_uri(&uri, Some(&context))
        .map_err(|e| format!("无法打开 {}: {}", path.display(), e))
}

pub fn open_with_app(path: &Path, app: &gio::AppInfo) -> Result<(), String> {
    let file = gio::File::for_path(path);
    let context = launch_context_with_original_env();
    app.launch(&[file], Some(&context))
        .map_err(|e| format!("无法使用 {} 打开：{}", app.display_name(), e))
}

fn guess_content_type(path: &Path) -> glib::GString {
    let mut head = Vec::new();
    if let Ok(mut f) = fs::File::open(path) {
        let mut buf = [0u8; 4096];
        if let Ok(n) = f.read(&mut buf) {
            head.extend_from_slice(&buf[..n]);
        }
    }
    gio::content_type_guess(Some(path), &head).0
}

pub fn apps_for_file(path: &Path) -> (String, Vec<gio::AppInfo>) {
    let content_type = guess_content_type(path);
    let desc = gio::content_type_get_description(&content_type).to_string();
    let default_id = gio::AppInfo::default_for_type(&content_type, false)
        .and_then(|a| a.id().map(|s| s.to_string()));
    let mut apps = gio::AppInfo::all_for_type(&content_type);
    apps.retain(|a| a.should_show());
    if let Some(def) = default_id {
        if let Some(pos) = apps
            .iter()
            .position(|a| a.id().as_deref() == Some(def.as_str()))
        {
            let first = apps.remove(pos);
            apps.insert(0, first);
        }
    }
    (desc, apps)
}

pub fn content_type_description(path: &Path, is_dir: bool) -> String {
    if is_dir {
        return "文件夹".to_string();
    }
    let content_type = guess_content_type(path);
    let desc = gio::content_type_get_description(&content_type).to_string();
    if desc.is_empty() {
        content_type.to_string()
    } else {
        desc
    }
}

pub(crate) fn command_with_original_env(bin: &str) -> Command {
    let mut cmd = Command::new(bin);
    for (key, value) in crate::ORIGINAL_ENV.get().into_iter().flatten() {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    cmd
}

pub fn open_new_window(dir: &Path) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| format!("无法定位当前程序：{e}"))?;
    let mut cmd = Command::new(exe);
    for (key, value) in crate::ORIGINAL_ENV.get().into_iter().flatten() {
        match value {
            Some(v) => cmd.env(key, v),
            None => cmd.env_remove(key),
        };
    }
    cmd.arg(dir)
        .spawn()
        .map_err(|e| format!("无法打开新窗口：{e}"))?;
    Ok(())
}

pub fn open_in_terminal(dir: &Path, custom_cmd: &str) -> Result<(), String> {
    if !custom_cmd.trim().is_empty() {
        let mut parts = custom_cmd.split_whitespace();
        if let Some(bin) = parts.next() {
            let mut cmd = command_with_original_env(bin);
            for arg in parts {
                cmd.arg(arg);
            }
            cmd.current_dir(dir)
                .spawn()
                .map_err(|e| format!("启动终端失败 ({}): {}", bin, e))?;
            return Ok(());
        }
    }

    let candidates: &[(&str, &[&str])] = &[
        ("kitty", &["--directory"]),
        ("gnome-terminal", &["--working-directory"]),
        ("x-terminal-emulator", &[]),
    ];

    for (bin, flag) in candidates {
        let mut cmd = command_with_original_env(bin);
        if !flag.is_empty() {
            if *bin == "gnome-terminal" {
                cmd.arg(format!("{}={}", flag[0], dir.display()));
            } else {
                cmd.arg(flag[0]).arg(dir);
            }
        } else {
            cmd.current_dir(dir);
        }
        if cmd.spawn().is_ok() {
            return Ok(());
        }
    }

    Err("未找到可用终端（kitty / gnome-terminal / x-terminal-emulator）".to_string())
}

pub fn trash_paths(paths: &[PathBuf]) -> Result<usize, String> {
    let mut count = 0usize;
    let mut errors = Vec::new();
    for p in paths {
        let f = gio::File::for_path(p);
        match f.trash(gio::Cancellable::NONE) {
            Ok(_) => count += 1,
            Err(e) => errors.push(format!("{}: {}", p.display(), e)),
        }
    }
    if errors.is_empty() {
        Ok(count)
    } else {
        Err(errors.join("; "))
    }
}

pub fn delete_permanently(paths: &[PathBuf]) -> Result<usize, String> {
    let mut count = 0usize;
    let mut errors = Vec::new();
    for p in paths {
        let meta = match fs::symlink_metadata(p) {
            Ok(m) => m,
            Err(e) => {
                errors.push(format!("{}: {}", p.display(), e));
                continue;
            }
        };
        // Never follow symlinks when deleting: remove the link itself, not its target directory.
        let res = if meta.file_type().is_symlink() || !meta.is_dir() {
            fs::remove_file(p)
        } else {
            fs::remove_dir_all(p)
        };
        match res {
            Ok(()) => count += 1,
            Err(e) => errors.push(format!("{}: {}", p.display(), e)),
        }
    }
    if errors.is_empty() {
        Ok(count)
    } else {
        Err(errors.join("; "))
    }
}

pub fn rename_path(src: &Path, new_name: &str) -> Result<PathBuf, String> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed == "." || trimmed == ".." {
        return Err("文件名无效".to_string());
    }
    let parent = src.parent().ok_or_else(|| "无法获取父目录".to_string())?;
    let dst = parent.join(trimmed);
    if dst == src {
        return Ok(dst);
    }
    if dst.symlink_metadata().is_ok() {
        return Err(format!("目标已存在：{}", trimmed));
    }
    fs::rename(src, &dst).map_err(|e| format!("重命名失败：{}", e))?;
    Ok(dst)
}

pub fn create_folder(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed == "." || trimmed == ".." {
        return Err("文件夹名无效".to_string());
    }
    let dst = parent.join(trimmed);
    if dst.symlink_metadata().is_ok() {
        return Err(format!("已存在：{}", trimmed));
    }
    fs::create_dir(&dst).map_err(|e| format!("创建文件夹失败：{}", e))?;
    Ok(dst)
}

pub fn create_file(parent: &Path, name: &str) -> Result<PathBuf, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed == "." || trimmed == ".." {
        return Err("文件名无效".to_string());
    }
    let dst = parent.join(trimmed);
    if dst.symlink_metadata().is_ok() {
        return Err(format!("已存在：{}", trimmed));
    }
    fs::File::create_new(&dst).map_err(|e| format!("创建文件失败：{}", e))?;
    Ok(dst)
}

pub(crate) fn unique_dest_path(dest_dir: &Path, file_name: &str, is_dir: bool) -> PathBuf {
    let initial = dest_dir.join(file_name);
    if initial.symlink_metadata().is_err() {
        return initial;
    }
    if is_dir {
        for i in 1u64.. {
            let candidate = dest_dir.join(format!("{} ({})", file_name, i));
            if candidate.symlink_metadata().is_err() {
                return candidate;
            }
        }
        unreachable!()
    }
    let p = Path::new(file_name);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(file_name);
    let ext = p.extension().and_then(|s| s.to_str());
    for i in 1u64.. {
        let candidate_name = match ext {
            Some(e) if !e.is_empty() => format!("{} ({}).{}", stem, i, e),
            _ => format!("{} ({})", stem, i),
        };
        let candidate = dest_dir.join(candidate_name);
        if candidate.symlink_metadata().is_err() {
            return candidate;
        }
    }
    unreachable!()
}

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_src = entry.path();
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&child_src, &child_dst)?;
        }
    } else {
        let mut source = fs::File::open(src)?;
        let mut target = fs::File::create_new(dst)?;
        std::io::copy(&mut source, &mut target)?;
        target.set_permissions(meta.permissions())?;
    }
    Ok(())
}

pub fn paste_paths(sources: &[PathBuf], dest_dir: &Path, is_cut: bool) -> Result<usize, String> {
    let mut done = 0usize;
    let mut errs = Vec::new();
    for src in sources {
        if !src.exists() {
            errs.push(format!("源文件不存在：{}", src.display()));
            continue;
        }
        let Some(fname) = src.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        // Prevent moving/copying a directory into itself
        if src.is_dir()
            && !src.is_symlink()
            && dest_dir
                .canonicalize()
                .unwrap_or_else(|_| dest_dir.into())
                .starts_with(src.canonicalize().unwrap_or_else(|_| src.clone()))
        {
            errs.push(format!("不能把目录粘贴到自身内部：{}", fname));
            continue;
        }
        if is_cut && src.parent() == Some(dest_dir) {
            continue;
        }
        let dst = unique_dest_path(dest_dir, fname, src.is_dir() && !src.is_symlink());
        let res = if is_cut {
            match fs::rename(src, &dst) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() != std::io::ErrorKind::CrossesDevices => Err(e),
                Err(_) => copy_recursive(src, &dst).and_then(|_| {
                    if src.is_dir() && !src.is_symlink() {
                        fs::remove_dir_all(src)
                    } else {
                        fs::remove_file(src)
                    }
                }),
            }
        } else {
            copy_recursive(src, &dst)
        };

        match res {
            Ok(()) => done += 1,
            Err(e) => errs.push(format!("{}: {}", fname, e)),
        }
    }
    if errs.is_empty() {
        Ok(done)
    } else {
        Err(errs.join("; "))
    }
}

/// Encode file paths into `x-special/gnome-copied-files` payload (interoperable with Nautilus & X11 apps).
pub fn encode_gnome_copied_files(paths: &[PathBuf], is_cut: bool) -> Vec<u8> {
    let mut s = String::from(if is_cut { "cut" } else { "copy" });
    for p in paths {
        s.push('\n');
        s.push_str(&gio::File::for_path(p).uri());
    }
    s.into_bytes()
}

pub fn encode_uri_list(paths: &[PathBuf]) -> Vec<u8> {
    let mut s = String::new();
    for p in paths {
        s.push_str(&gio::File::for_path(p).uri());
        s.push_str("\r\n");
    }
    s.into_bytes()
}

pub fn parse_gnome_copied_files(data: &str) -> (bool, Vec<PathBuf>) {
    let mut lines = data.lines();
    let Some(first) = lines.next() else {
        return (false, Vec::new());
    };
    let is_cut = first.trim() == "cut";
    let mut paths = Vec::new();
    for line in lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(p) = gio::File::for_uri(trimmed).path() {
            paths.push(p);
        }
    }
    (is_cut, paths)
}

pub fn parse_uri_list(data: &str) -> Vec<PathBuf> {
    data.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|uri| gio::File::for_uri(uri).path())
        .collect()
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DirStats {
    pub files: u64,
    pub dirs: u64,
    pub bytes: u64,
}

pub fn compute_paths_stats(paths: &[PathBuf], cancel: &AtomicBool) -> DirStats {
    let mut stats = DirStats::default();
    let mut stack = Vec::new();
    for path in paths {
        if cancel.load(AtomicOrdering::Relaxed) {
            return stats;
        }
        let Ok(meta) = fs::symlink_metadata(path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            stats.files += 1;
            stats.bytes += meta.len();
        } else if meta.is_dir() {
            stack.push(path.clone());
        } else {
            stats.files += 1;
            stats.bytes += meta.len();
        }
    }
    while let Some(dir) = stack.pop() {
        if cancel.load(AtomicOrdering::Relaxed) {
            return stats;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            if cancel.load(AtomicOrdering::Relaxed) {
                return stats;
            }
            let Ok(meta) = fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                stats.files += 1;
                stats.bytes += meta.len();
            } else if meta.is_dir() {
                stats.dirs += 1;
                stack.push(entry.path());
            } else {
                stats.files += 1;
                stats.bytes += meta.len();
            }
        }
    }
    stats
}

#[cfg(unix)]
pub fn format_unix_mode(mode: u32) -> String {
    let bits = mode & 0o777;
    let mut s = String::with_capacity(9);
    for shift in [6, 3, 0] {
        let triad = (bits >> shift) & 0o7;
        s.push(if triad & 4 != 0 { 'r' } else { '-' });
        s.push(if triad & 2 != 0 { 'w' } else { '-' });
        s.push(if triad & 1 != 0 { 'x' } else { '-' });
    }
    format!("{s} ({bits:04o})")
}

#[cfg(unix)]
pub fn set_executable(path: &Path, executable: bool) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    let meta = fs::metadata(path).map_err(|e| format!("无法读取权限：{e}"))?;
    let mut mode = meta.permissions().mode();
    if executable {
        if mode & 0o400 != 0 {
            mode |= 0o100;
        }
        if mode & 0o040 != 0 {
            mode |= 0o010;
        }
        if mode & 0o004 != 0 {
            mode |= 0o001;
        }
        if mode & 0o111 == 0 {
            mode |= 0o100;
        }
    } else {
        mode &= !0o111;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("修改执行权限失败：{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn temp_dir(label: &str) -> PathBuf {
        let seq = SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hfile-fsops-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn unique_dest_preserves_dotted_dir_names() {
        let dir = temp_dir("unique");
        fs::create_dir(dir.join("release.1.0")).unwrap();
        fs::write(dir.join("notes.txt"), "hi").unwrap();

        assert_eq!(
            unique_dest_path(&dir, "release.1.0", true),
            dir.join("release.1.0 (1)")
        );
        assert_eq!(
            unique_dest_path(&dir, "notes.txt", false),
            dir.join("notes (1).txt")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_file_and_delete_permanently_keep_symlink_target_safe() {
        let dir = temp_dir("perm");
        let file = create_file(&dir, "hello.txt").unwrap();
        assert!(file.is_file());
        assert!(create_file(&dir, "hello.txt").is_err());

        let target_dir = dir.join("real_dir");
        fs::create_dir(&target_dir).unwrap();
        fs::write(target_dir.join("keep.txt"), "safe").unwrap();
        let link = dir.join("dir_link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target_dir, &link).unwrap();

        let removed = delete_permanently(&[file.clone(), link.clone()]).unwrap();
        assert_eq!(removed, 2);
        assert!(!file.exists());
        assert!(link.symlink_metadata().is_err());
        assert!(target_dir.join("keep.txt").is_file());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn computes_recursive_stats_and_toggles_executable() {
        let dir = temp_dir("stats");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        let f1 = dir.join("a.bin");
        let f2 = sub.join("b.bin");
        fs::write(&f1, [0u8; 10]).unwrap();
        fs::write(&f2, [0u8; 25]).unwrap();

        let cancel = AtomicBool::new(false);
        let stats = compute_paths_stats(&[dir.clone()], &cancel);
        assert_eq!(
            stats,
            DirStats {
                files: 2,
                dirs: 1,
                bytes: 35,
            }
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&f1, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(format_unix_mode(0o644), "rw-r--r-- (0644)");
            set_executable(&f1, true).unwrap();
            assert_eq!(
                fs::metadata(&f1).unwrap().permissions().mode() & 0o777,
                0o755
            );
            set_executable(&f1, false).unwrap();
            assert_eq!(
                fs::metadata(&f1).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
