//! Executable lookup and metadata used to invalidate cached build state.

use std::io::{self, Read, Seek};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, ExitStatus, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{ffi::OsStr, fs};

pub const PROGRESS_INTERVAL: Duration = Duration::from_secs(10);

pub fn exit_code(status: ExitStatus) -> ExitCode {
    match status.code() {
        Some(code) => ExitCode::from(code.clamp(0, 255) as u8),
        None => ExitCode::FAILURE,
    }
}

/// Sleep until the child exits or the caller needs to check on it again.
/// The caller still reaps the child, including any per-process usage data.
pub fn child_waiter(child: &Child, fallback: Duration) -> impl Fn(Duration) + use<> {
    #[cfg(target_os = "linux")]
    let fd = rustix::process::pidfd_open(
        rustix::process::Pid::from_child(child),
        rustix::process::PidfdFlags::empty(),
    )
    .ok();
    #[cfg(not(target_os = "linux"))]
    let _ = child;
    move |delay| {
        #[cfg(target_os = "linux")]
        if let Some(fd) = &fd
            && let Ok(timeout) = rustix::event::Timespec::try_from(delay)
        {
            use rustix::event::{PollFd, PollFlags, poll};

            let mut fds = [PollFd::new(fd, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(rustix::io::Errno::INTR) => return,
                Ok(_) if fds[0].revents().intersects(PollFlags::IN | PollFlags::HUP) => return,
                _ => {}
            }
        }
        std::thread::sleep(delay.min(fallback));
    }
}

/// Wait for a child to exit and report elapsed time at regular intervals.
pub fn wait_with_progress(
    child: &mut Child,
    interval: Duration,
    mut progress: impl FnMut(Duration),
) -> io::Result<ExitStatus> {
    let start = Instant::now();
    let mut next = interval;
    let wait = child_waiter(child, Duration::from_millis(10));
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        let elapsed = start.elapsed();
        if elapsed >= next {
            progress(elapsed);
            next = elapsed + interval;
        }
        wait(next.saturating_sub(start.elapsed()));
    }
}

/// Capture output while reporting progress. Files keep both output streams
/// separate without filling a pipe while the parent waits.
pub fn output_with_progress(
    command: &mut Command,
    progress: impl FnMut(Duration),
) -> io::Result<Output> {
    let (Ok(mut stdout), Ok(mut stderr)) = (tempfile::tempfile(), tempfile::tempfile()) else {
        return command.output();
    };
    let mut child = command
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .spawn()?;
    let status = wait_with_progress(&mut child, PROGRESS_INTERVAL, progress)?;
    let mut output = Output {
        status,
        stdout: Vec::new(),
        stderr: Vec::new(),
    };
    stdout.rewind()?;
    stderr.rewind()?;
    stdout.read_to_end(&mut output.stdout)?;
    stderr.read_to_end(&mut output.stderr)?;
    Ok(output)
}

pub fn in_path(program: &str) -> bool {
    find_in_path(program).is_some()
}

pub fn find_in_path(program: &str) -> Option<PathBuf> {
    executable_in_path(program).map(|path| fs::canonicalize(&path).unwrap_or(path))
}

pub fn executable_in_path(program: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    which::which_in_global(program, Some(paths))
        .ok()?
        .next()
        .and_then(|path| std::path::absolute(path).ok())
}

/// Preserve explicit executable paths, including intentional wrappers.
/// For bare compiler names, bypass cache symlinks for the module scanner
/// while keeping the driver spelling (clang++ can be a symlink to clang).
pub fn compiler_in_path(program: &str) -> Option<PathBuf> {
    let path = Path::new(program);
    if path.components().count() > 1 {
        return executable_file(path);
    }
    let driver = executable_in_path(program)?;
    if let Ok(resolved) = driver.canonicalize()
        && let Some(cache) = compiler_cache(&resolved)
    {
        return cached_driver(path, cache);
    }
    Some(driver)
}

fn compiler_cache(path: &Path) -> Option<&str> {
    path.file_name()?
        .to_str()
        .filter(|name| matches!(*name, "ccache" | "sccache"))
}

fn cached_driver(program: &Path, cache: &str) -> Option<PathBuf> {
    let name = program.file_name()?.to_str()?;
    let paths = (cache == "ccache")
        .then(|| std::env::var_os("CCACHE_PATH"))
        .flatten()
        .filter(|value| !value.is_empty())
        .or_else(|| std::env::var_os("PATH"))?;
    find_compiler(name, &paths)
}

fn find_compiler(program: &str, paths: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(paths).find_map(|dir| {
        let path = executable_file(&dir.join(program))?;
        let path = std::path::absolute(path).ok()?;
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        compiler_cache(&canonical).is_none().then_some(path)
    })
}

#[cfg(unix)]
fn executable_file(path: &Path) -> Option<PathBuf> {
    (path.is_file() && rustix::fs::access(path, rustix::fs::Access::EXEC_OK).is_ok())
        .then(|| path.to_path_buf())
}

#[cfg(windows)]
fn executable_file(path: &Path) -> Option<PathBuf> {
    if path.extension().is_none() {
        let path = path.with_extension("exe");
        path.is_file().then_some(path)
    } else {
        path.is_file().then(|| path.to_path_buf())
    }
}

pub fn program_path(program: &OsStr) -> Option<PathBuf> {
    if Path::new(program).components().count() > 1 {
        fs::canonicalize(program).ok()
    } else {
        program.to_str().and_then(find_in_path)
    }
}

pub fn program_identity(program: impl AsRef<OsStr>) -> String {
    let program = program.as_ref();
    let path = program_path(program);
    let mut identity = format!(
        "{} {path:?} {}",
        program.to_string_lossy(),
        file_stamp(path.as_deref())
    );
    // A distribution can install clang or gcc as a link to a cache. The
    // launcher stays unchanged when the compiler behind it is upgraded.
    if let Some(cache) = path.as_deref().and_then(compiler_cache)
        && Path::new(program).file_name() != Some(OsStr::new(cache))
    {
        let driver = cached_driver(Path::new(program), cache);
        identity.push_str(&format!(
            " driver={driver:?} {}",
            file_stamp(driver.as_deref())
        ));
    }
    identity
}

/// Copying or restoring a file can preserve its mtime. Unix ctime still
/// records the edit, except that adding a link also changes ctime on the
/// read-only objects shared between experiment snapshots.
pub fn input_time(meta: &fs::Metadata) -> io::Result<SystemTime> {
    let modified = meta.modified()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if !(meta.is_file() && meta.nlink() > 1 && meta.permissions().readonly())
            && let Ok(seconds) = u64::try_from(meta.ctime())
            && let Some(changed) =
                UNIX_EPOCH.checked_add(Duration::new(seconds, meta.ctime_nsec() as u32))
        {
            return Ok(modified.max(changed));
        }
    }
    Ok(modified)
}

/// Track links reached inside a link target, e.g. stable -> current/include.
/// For a dangling link, the directory containing the first missing component
/// records its removal. Otherwise ignore ordinary directory times.
pub fn symlink_time(path: &Path, link: &fs::Metadata) -> io::Result<SystemTime> {
    let mut changed = input_time(link)?;
    let mut target = path.with_file_name(fs::read_link(path)?);
    // Bound the walk even if a link is replaced with a cycle during the check.
    'resolve: for _ in 0..64 {
        let mut prefix = PathBuf::new();
        let mut parts = target.components();
        while let Some(part) = parts.next() {
            prefix.push(part);
            if !matches!(part, std::path::Component::Normal(_)) {
                continue;
            }
            let entry = match fs::symlink_metadata(&prefix) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    let parent = prefix.with_file_name(".");
                    return Ok(changed.max(input_time(&fs::metadata(parent)?)?));
                }
                result => result?,
            };
            if entry.is_symlink() {
                changed = changed.max(input_time(&entry)?);
                target = prefix
                    .with_file_name(fs::read_link(&prefix)?)
                    .join(parts.as_path());
                continue 'resolve;
            }
        }
        return Ok(changed);
    }
    Err(io::Error::other("too many symbolic links in build input"))
}

/// Replacing a symlink can select a target older than the last build.
/// Ordinary inputs still need only one metadata lookup.
pub fn input_metadata(path: &Path) -> io::Result<(fs::Metadata, SystemTime)> {
    let entry = fs::symlink_metadata(path)?;
    if !entry.is_symlink() {
        let changed = input_time(&entry)?;
        return Ok((entry, changed));
    }
    let target = fs::metadata(path)?;
    let modified = input_time(&target)?;
    Ok((target, symlink_time(path, &entry)?.max(modified)))
}

/// Input time and size of a file or folder, or "missing".
pub fn file_stamp(path: Option<&Path>) -> String {
    let Some((meta, changed)) = path.and_then(|p| input_metadata(p).ok()) else {
        return "missing".into();
    };
    let mtime = changed
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{mtime} {}", meta.len())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn symlink_time_rejects_cycles() {
        let temp = tempfile::tempdir().unwrap();
        let stable = temp.path().join("stable");
        symlink("current", &stable).unwrap();
        symlink("stable", temp.path().join("current")).unwrap();
        let entry = fs::symlink_metadata(&stable).unwrap();
        assert!(symlink_time(&stable, &entry).is_err());
    }

    #[test]
    fn compiler_lookup_skips_non_executables_and_caches_but_keeps_driver_name() {
        let temp = tempfile::tempdir().unwrap();
        let dirs =
            ["blocked", "ccache", "sccache", "sdk with spaces"].map(|name| temp.path().join(name));
        for dir in &dirs {
            fs::create_dir(dir).unwrap();
        }
        let blocked = dirs[0].join("clang++");
        fs::write(&blocked, "").unwrap();
        assert_eq!(compiler_in_path(blocked.to_str().unwrap()), None);
        for (dir, name) in dirs[1..].iter().zip(["ccache", "sccache", "clang"]) {
            let binary = dir.join(name);
            fs::write(&binary, "").unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o755)).unwrap();
            let explicit = dir.join("clang++");
            symlink(name, &explicit).unwrap();
            assert_eq!(compiler_in_path(explicit.to_str().unwrap()), Some(explicit));
        }
        let paths = std::env::join_paths(&dirs).unwrap();
        assert_eq!(
            find_compiler("clang++", &paths),
            Some(dirs[3].join("clang++"))
        );
        let paths = std::env::join_paths(&dirs[..3]).unwrap();
        assert_eq!(find_compiler("clang++", &paths), None);
    }
}
