use crate::fs_ops::{command_with_original_env, unique_dest_path};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static EXTRACT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArchiveFormat {
    Zip,
    Tar,
    TarGz,
    TarBz2,
    TarXz,
    TarZst,
    SevenZ,
    Rar,
    Gz,
    Bz2,
    Xz,
    Zst,
}

impl ArchiveFormat {
    pub fn from_path(path: &Path) -> Option<Self> {
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        for (suffix, fmt) in [
            (".tar.gz", Self::TarGz),
            (".tar.bz2", Self::TarBz2),
            (".tar.xz", Self::TarXz),
            (".tar.zst", Self::TarZst),
            (".tgz", Self::TarGz),
            (".tbz2", Self::TarBz2),
            (".tbz", Self::TarBz2),
            (".txz", Self::TarXz),
            (".tzst", Self::TarZst),
            (".zip", Self::Zip),
            (".cbz", Self::Zip),
            (".tar", Self::Tar),
            (".7z", Self::SevenZ),
            (".cb7", Self::SevenZ),
            (".rar", Self::Rar),
            (".cbr", Self::Rar),
            (".gz", Self::Gz),
            (".bz2", Self::Bz2),
            (".xz", Self::Xz),
            (".zst", Self::Zst),
        ] {
            if name.ends_with(suffix) && name.len() > suffix.len() {
                return Some(fmt);
            }
        }
        None
    }
}

pub fn is_extractable(path: &Path) -> bool {
    ArchiveFormat::from_path(path).is_some()
}

/// Strip archive extension (including compound `.tar.*` suffixes) for output folder naming.
pub fn archive_stem(path: &Path) -> String {
    let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
        return "extracted".to_string();
    };
    let lower = name.to_ascii_lowercase();
    for suffix in [
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tgz", ".tbz2", ".tbz", ".txz", ".tzst",
        ".zip", ".cbz", ".tar", ".7z", ".cb7", ".rar", ".cbr", ".gz", ".bz2", ".xz", ".zst",
    ] {
        if lower.ends_with(suffix) && name.len() > suffix.len() {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    path.file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("extracted")
        .to_string()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompressFormat {
    Zip,
    TarGz,
    TarXz,
    TarZst,
    SevenZ,
}

impl CompressFormat {
    pub const ALL: [Self; 5] = [
        Self::Zip,
        Self::TarGz,
        Self::TarXz,
        Self::TarZst,
        Self::SevenZ,
    ];

    pub fn ext(self) -> &'static str {
        match self {
            Self::Zip => ".zip",
            Self::TarGz => ".tar.gz",
            Self::TarXz => ".tar.xz",
            Self::TarZst => ".tar.zst",
            Self::SevenZ => ".7z",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => ".zip（通用兼容）",
            Self::TarGz => ".tar.gz（gzip 归档）",
            Self::TarXz => ".tar.xz（高压缩率）",
            Self::TarZst => ".tar.zst（快速压缩）",
            Self::SevenZ => ".7z（7-Zip）",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArchiveError {
    PasswordRequired,
    Message(String),
}

impl fmt::Display for ArchiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PasswordRequired => write!(f, "压缩包已加密或密码错误"),
            Self::Message(msg) => write!(f, "{msg}"),
        }
    }
}

struct TempDirGuard(Option<PathBuf>);

impl TempDirGuard {
    fn create_in(dest_dir: &Path) -> Result<Self, ArchiveError> {
        for _ in 0..100 {
            let seq = EXTRACT_SEQ.fetch_add(1, Ordering::Relaxed);
            let candidate = dest_dir.join(format!(".hfile-extract-{}-{seq}", std::process::id()));
            match fs::create_dir(&candidate) {
                Ok(()) => return Ok(Self(Some(candidate))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(ArchiveError::Message(format!("无法创建临时目录：{e}"))),
            }
        }
        Err(ArchiveError::Message("无法创建临时解压目录".to_string()))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().expect("staging dir still owned")
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Extract an archive into `dest_dir` using Nautilus-style smart unwrapping:
/// - Single top-level item: move it directly into `dest_dir` with collision-free naming.
/// - Multiple top-level items: move into `<archive_stem>/` folder so `dest_dir` stays tidy.
pub fn extract_archive(
    archive: &Path,
    dest_dir: &Path,
    password: Option<&str>,
) -> Result<PathBuf, ArchiveError> {
    let format = ArchiveFormat::from_path(archive)
        .ok_or_else(|| ArchiveError::Message("不支持的压缩包格式".to_string()))?;
    if !archive.is_file() {
        return Err(ArchiveError::Message(format!(
            "文件不存在：{}",
            archive.display()
        )));
    }
    let archive_abs = fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf());
    let mut staging = TempDirGuard::create_in(dest_dir)?;

    match format {
        ArchiveFormat::Tar
        | ArchiveFormat::TarGz
        | ArchiveFormat::TarBz2
        | ArchiveFormat::TarXz
        | ArchiveFormat::TarZst => extract_tar(&archive_abs, staging.path())?,
        ArchiveFormat::Zip => extract_zip(&archive_abs, staging.path(), password)?,
        ArchiveFormat::SevenZ => extract_7z(&archive_abs, staging.path(), password)?,
        ArchiveFormat::Rar => extract_rar(&archive_abs, staging.path(), password)?,
        ArchiveFormat::Gz | ArchiveFormat::Bz2 | ArchiveFormat::Xz | ArchiveFormat::Zst => {
            extract_single_compressed(format, &archive_abs, staging.path())?
        }
    }

    let entries: Vec<fs::DirEntry> = fs::read_dir(staging.path())
        .map_err(|e| ArchiveError::Message(format!("无法读取解压结果：{e}")))?
        .collect::<Result<_, _>>()
        .map_err(|e| ArchiveError::Message(format!("无法读取解压结果：{e}")))?;

    if entries.is_empty() {
        return Err(ArchiveError::Message("压缩包为空".to_string()));
    }

    if entries.len() == 1 {
        let only = &entries[0];
        let name = only.file_name().to_string_lossy().into_owned();
        let is_dir = only.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let final_path = unique_dest_path(dest_dir, &name, is_dir);
        fs::rename(only.path(), &final_path)
            .map_err(|e| ArchiveError::Message(format!("移动解压结果失败：{e}")))?;
        Ok(final_path)
    } else {
        let stem = archive_stem(archive);
        let final_path = unique_dest_path(dest_dir, &stem, true);
        fs::rename(staging.path(), &final_path)
            .map_err(|e| ArchiveError::Message(format!("移动解压目录失败：{e}")))?;
        staging.disarm();
        Ok(final_path)
    }
}

pub fn compress_paths(
    sources: &[PathBuf],
    dest_dir: &Path,
    raw_name: &str,
    format: CompressFormat,
) -> Result<PathBuf, String> {
    if sources.is_empty() {
        return Err("未选择要压缩的项目".to_string());
    }
    let trimmed = raw_name.trim();
    if trimmed.is_empty() || trimmed.contains('/') || trimmed == "." || trimmed == ".." {
        return Err("压缩包名称无效".to_string());
    }
    let ext = format.ext();
    let file_name = if trimmed.to_ascii_lowercase().ends_with(ext) {
        trimmed.to_string()
    } else {
        format!("{trimmed}{ext}")
    };
    let dest_archive = dest_dir.join(&file_name);
    if dest_archive.symlink_metadata().is_ok() {
        return Err(format!("目标已存在：{file_name}"));
    }

    let mut names = Vec::with_capacity(sources.len());
    for src in sources {
        if src.symlink_metadata().is_err() {
            return Err(format!("源文件不存在：{}", src.display()));
        }
        let Some(name) = src.file_name() else {
            return Err(format!("无法获取文件名：{}", src.display()));
        };
        names.push(name.to_os_string());
    }

    let dest_abs = if dest_archive.is_absolute() {
        dest_archive.clone()
    } else {
        fs::canonicalize(dest_dir)
            .unwrap_or_else(|_| dest_dir.to_path_buf())
            .join(&file_name)
    };

    let result = match format {
        CompressFormat::Zip => compress_zip(dest_dir, &dest_abs, &names),
        CompressFormat::TarGz => compress_tar(dest_dir, &dest_abs, &names, &["-czf"]),
        CompressFormat::TarXz => compress_tar(dest_dir, &dest_abs, &names, &["-cJf"]),
        CompressFormat::TarZst => compress_tar(dest_dir, &dest_abs, &names, &["--zstd", "-cf"]),
        CompressFormat::SevenZ => compress_7z(dest_dir, &dest_abs, &names),
    };

    if result.is_err() {
        let _ = fs::remove_file(&dest_archive);
    }
    result.map(|()| dest_archive)
}

/// Suggest a default non-colliding archive base name (without extension).
pub fn default_archive_name(
    sources: &[PathBuf],
    dest_dir: &Path,
    format: CompressFormat,
) -> String {
    let base = if sources.len() == 1 {
        let src = &sources[0];
        if src.is_dir() {
            src.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("archive")
                .to_string()
        } else {
            src.file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or("archive")
                .to_string()
        }
    } else {
        dest_dir
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .unwrap_or("归档")
            .to_string()
    };

    let ext = format.ext();
    if dest_dir
        .join(format!("{base}{ext}"))
        .symlink_metadata()
        .is_err()
    {
        return base;
    }
    for i in 1u64.. {
        let candidate = format!("{base} ({i})");
        if dest_dir
            .join(format!("{candidate}{ext}"))
            .symlink_metadata()
            .is_err()
        {
            return candidate;
        }
    }
    unreachable!()
}

fn run_tool(mut cmd: Command) -> Result<Output, io::Error> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
}

fn find_7z() -> Option<&'static str> {
    for bin in ["7z", "7za", "7zz"] {
        if command_with_original_env(bin)
            .arg("--help")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
        {
            return Some(bin);
        }
    }
    None
}

fn is_password_error(output: &Output) -> bool {
    let combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
    .to_ascii_lowercase();
    combined.contains("wrong password")
        || combined.contains("incorrect password")
        || combined.contains("enter password")
        || combined.contains("encrypted archive")
        || combined.contains("encrypted file")
        || combined.contains("password is incorrect")
        || combined.contains("missing password")
}

fn summarize_error(tool: &str, output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("未知错误");
    format!("{tool} 执行失败：{detail}")
}

fn extract_tar(archive: &Path, staging: &Path) -> Result<(), ArchiveError> {
    let mut cmd = command_with_original_env("tar");
    cmd.arg("-xf").arg(archive).arg("-C").arg(staging);
    let out = run_tool(cmd).map_err(|e| ArchiveError::Message(format!("无法启动 tar：{e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ArchiveError::Message(summarize_error("tar", &out)))
    }
}

fn extract_7z_with_bin(
    bin: &str,
    archive: &Path,
    staging: &Path,
    password: Option<&str>,
) -> Result<(), ArchiveError> {
    let mut cmd = command_with_original_env(bin);
    cmd.arg("x").arg("-y");
    match password {
        Some(p) => cmd.arg(format!("-p{p}")),
        None => cmd.arg("-p"),
    };
    let mut out_arg = std::ffi::OsString::from("-o");
    out_arg.push(staging.as_os_str());
    cmd.arg(out_arg).arg("--").arg(archive);
    let out = run_tool(cmd).map_err(|e| ArchiveError::Message(format!("无法启动 {bin}：{e}")))?;
    if out.status.success() {
        Ok(())
    } else if is_password_error(&out) {
        Err(ArchiveError::PasswordRequired)
    } else {
        Err(ArchiveError::Message(summarize_error(bin, &out)))
    }
}

fn extract_7z(archive: &Path, staging: &Path, password: Option<&str>) -> Result<(), ArchiveError> {
    let bin = find_7z()
        .ok_or_else(|| ArchiveError::Message("未找到 7z / 7za / 7zz 解压工具".to_string()))?;
    extract_7z_with_bin(bin, archive, staging, password)
}

fn extract_zip(archive: &Path, staging: &Path, password: Option<&str>) -> Result<(), ArchiveError> {
    if let Some(bin) = find_7z() {
        return extract_7z_with_bin(bin, archive, staging, password);
    }
    let mut cmd = command_with_original_env("unzip");
    cmd.arg("-q")
        .arg("-o")
        .arg("-P")
        .arg(password.unwrap_or(""))
        .arg(archive)
        .arg("-d")
        .arg(staging);
    let out =
        run_tool(cmd).map_err(|e| ArchiveError::Message(format!("未找到 7z 或 unzip：{e}")))?;
    if out.status.success() {
        Ok(())
    } else if is_password_error(&out) {
        Err(ArchiveError::PasswordRequired)
    } else {
        Err(ArchiveError::Message(summarize_error("unzip", &out)))
    }
}

fn extract_rar(archive: &Path, staging: &Path, password: Option<&str>) -> Result<(), ArchiveError> {
    let mut cmd = command_with_original_env("unrar");
    cmd.arg("x").arg("-o+").arg("-y");
    match password {
        Some(p) => cmd.arg(format!("-p{p}")),
        None => cmd.arg("-p-"),
    };
    let mut dest_with_slash = staging.as_os_str().to_os_string();
    dest_with_slash.push("/");
    cmd.arg("--").arg(archive).arg(dest_with_slash);
    match run_tool(cmd) {
        Ok(out) => {
            if out.status.success() {
                Ok(())
            } else if is_password_error(&out) {
                Err(ArchiveError::PasswordRequired)
            } else {
                Err(ArchiveError::Message(summarize_error("unrar", &out)))
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => extract_7z(archive, staging, password),
        Err(e) => Err(ArchiveError::Message(format!("无法启动 unrar：{e}"))),
    }
}

fn extract_single_compressed(
    format: ArchiveFormat,
    archive: &Path,
    staging: &Path,
) -> Result<(), ArchiveError> {
    let bin = match format {
        ArchiveFormat::Gz => "gzip",
        ArchiveFormat::Bz2 => "bzip2",
        ArchiveFormat::Xz => "xz",
        ArchiveFormat::Zst => "zstd",
        _ => unreachable!(),
    };
    let out_name = archive_stem(archive);
    let out_path = staging.join(out_name);
    let file = File::create_new(&out_path)
        .map_err(|e| ArchiveError::Message(format!("无法创建输出文件：{e}")))?;
    let mut cmd = command_with_original_env(bin);
    cmd.arg("-dc")
        .arg("--")
        .arg(archive)
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::piped());
    let out = cmd
        .output()
        .map_err(|e| ArchiveError::Message(format!("无法启动 {bin}：{e}")))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ArchiveError::Message(summarize_error(bin, &out)))
    }
}

fn compress_tar(
    work_dir: &Path,
    dest_archive: &Path,
    names: &[std::ffi::OsString],
    flags: &[&str],
) -> Result<(), String> {
    let mut cmd = command_with_original_env("tar");
    for flag in flags {
        cmd.arg(flag);
    }
    cmd.arg(dest_archive).arg("-C").arg(work_dir).arg("--");
    for name in names {
        cmd.arg(name);
    }
    let out = run_tool(cmd).map_err(|e| format!("无法启动 tar：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(summarize_error("tar", &out))
    }
}

fn compress_zip(
    work_dir: &Path,
    dest_archive: &Path,
    names: &[std::ffi::OsString],
) -> Result<(), String> {
    let mut cmd = command_with_original_env("zip");
    cmd.current_dir(work_dir)
        .arg("-r")
        .arg("-y")
        .arg("-q")
        .arg(dest_archive);
    for name in names {
        // Info-ZIP interprets leading `-` as flags; prefixing `./` keeps archive paths relative.
        if name.as_encoded_bytes().starts_with(b"-") {
            let mut safe = std::ffi::OsString::from("./");
            safe.push(name);
            cmd.arg(safe);
        } else {
            cmd.arg(name);
        }
    }
    match run_tool(cmd) {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(summarize_error("zip", &out)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(bin) = find_7z() {
                compress_7z_with_type(bin, work_dir, dest_archive, names, Some("zip"))
            } else {
                Err("未找到 zip 或 7z 压缩工具".to_string())
            }
        }
        Err(e) => Err(format!("无法启动 zip：{e}")),
    }
}

fn compress_7z(
    work_dir: &Path,
    dest_archive: &Path,
    names: &[std::ffi::OsString],
) -> Result<(), String> {
    let bin = find_7z().ok_or_else(|| "未找到 7z / 7za / 7zz 压缩工具".to_string())?;
    compress_7z_with_type(bin, work_dir, dest_archive, names, None)
}

fn compress_7z_with_type(
    bin: &str,
    work_dir: &Path,
    dest_archive: &Path,
    names: &[std::ffi::OsString],
    archive_type: Option<&str>,
) -> Result<(), String> {
    let mut cmd = command_with_original_env(bin);
    cmd.current_dir(work_dir).arg("a").arg("-y");
    if let Some(ty) = archive_type {
        cmd.arg(format!("-t{ty}"));
    }
    cmd.arg("--").arg(dest_archive);
    for name in names {
        cmd.arg(name);
    }
    let out = run_tool(cmd).map_err(|e| format!("无法启动 {bin}：{e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(summarize_error(bin, &out))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let seq = EXTRACT_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "hfile-archive-test-{label}-{}-{seq}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn detects_formats_and_stems() {
        assert_eq!(
            ArchiveFormat::from_path(Path::new("/a/backup.tar.gz")),
            Some(ArchiveFormat::TarGz)
        );
        assert_eq!(
            ArchiveFormat::from_path(Path::new("/a/BOOK.CBZ")),
            Some(ArchiveFormat::Zip)
        );
        assert_eq!(
            ArchiveFormat::from_path(Path::new("/a/data.tar.zst")),
            Some(ArchiveFormat::TarZst)
        );
        assert_eq!(ArchiveFormat::from_path(Path::new("/a/.zip")), None);
        assert_eq!(ArchiveFormat::from_path(Path::new("/a/readme.txt")), None);

        assert_eq!(archive_stem(Path::new("/a/backup.tar.gz")), "backup");
        assert_eq!(archive_stem(Path::new("/a/v1.2.3.zip")), "v1.2.3");
        assert_eq!(archive_stem(Path::new("/a/comic.cb7")), "comic");
    }

    #[test]
    fn roundtrip_single_root_and_collision_avoidance() {
        let dir = temp_dir("single");
        let folder = dir.join("proj.v1");
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("hello.txt"), "world").unwrap();

        let archive =
            compress_paths(&[folder.clone()], &dir, "proj.v1", CompressFormat::Zip).unwrap();
        assert_eq!(archive, dir.join("proj.v1.zip"));

        // Extracting when `proj.v1` already exists creates `proj.v1 (1)` without overwriting.
        let extracted = extract_archive(&archive, &dir, None).unwrap();
        assert_eq!(extracted, dir.join("proj.v1 (1)"));
        assert_eq!(
            fs::read_to_string(extracted.join("hello.txt")).unwrap(),
            "world"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_root_archive_wraps_into_stem_folder() {
        let dir = temp_dir("multi");
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        fs::write(&f1, "A").unwrap();
        fs::write(&f2, "B").unwrap();

        let archive = compress_paths(&[f1, f2], &dir, "bundle", CompressFormat::TarZst).unwrap();
        assert_eq!(archive, dir.join("bundle.tar.zst"));

        let out_dir = dir.join("out");
        fs::create_dir(&out_dir).unwrap();
        let extracted = extract_archive(&archive, &out_dir, None).unwrap();
        assert_eq!(extracted, out_dir.join("bundle"));
        assert_eq!(fs::read_to_string(extracted.join("a.txt")).unwrap(), "A");
        assert_eq!(fs::read_to_string(extracted.join("b.txt")).unwrap(), "B");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn encrypted_7z_requests_password_and_unlocks() {
        let Some(bin) = find_7z() else {
            return;
        };
        let dir = temp_dir("enc");
        let secret = dir.join("secret.txt");
        fs::write(&secret, "top-secret").unwrap();
        let archive = dir.join("locked.7z");
        let status = command_with_original_env(bin)
            .current_dir(&dir)
            .args(["a", "-y", "-pmypass", "-mhe=on", "--"])
            .arg(&archive)
            .arg("secret.txt")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        let out_dir = dir.join("out");
        fs::create_dir(&out_dir).unwrap();
        assert_eq!(
            extract_archive(&archive, &out_dir, None),
            Err(ArchiveError::PasswordRequired)
        );
        let extracted = extract_archive(&archive, &out_dir, Some("mypass")).unwrap();
        assert_eq!(extracted, out_dir.join("secret.txt"));
        assert_eq!(fs::read_to_string(&extracted).unwrap(), "top-secret");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn single_file_gzip_decompresses_without_deleting_source() {
        let dir = temp_dir("gz");
        let src = dir.join("note.txt");
        fs::write(&src, "hello gzip").unwrap();
        let status = command_with_original_env("gzip")
            .args(["-k", "--"])
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success());
        let gz = dir.join("note.txt.gz");
        let out_dir = dir.join("out");
        fs::create_dir(&out_dir).unwrap();

        let extracted = extract_archive(&gz, &out_dir, None).unwrap();
        assert_eq!(extracted, out_dir.join("note.txt"));
        assert_eq!(fs::read_to_string(&extracted).unwrap(), "hello gzip");
        assert!(gz.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
