use std::error::Error;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::fs::{File, FileType, Metadata, OpenOptions};
#[cfg(unix)]
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::{check_file_size, Io};

/// Prefix an operating-system error with the path the operation was issued
/// against, e.g. `"/tmp/missing.txt: No such file or directory (os error 2)"`.
///
/// The original [`std::io::ErrorKind`] is preserved so callers can still branch
/// on it while users can see which path failed.
fn error_with_path(path: &Path, error: std::io::Error) -> Box<dyn Error> {
    std::io::Error::new(error.kind(), format!("{}: {error}", path.display())).into()
}

/// The stream of this process that `path` names, wherever it goes.
fn standard_stream(path: &Path) -> Option<Box<dyn Write>> {
    match path.to_str()? {
        "/dev/stdout" => Some(Box::new(std::io::stdout())),
        "/dev/stderr" => Some(Box::new(std::io::stderr())),
        _ => None,
    }
}

/// Open `path` without waiting, and only if the file has an allowed type.
///
/// The type of the open file decides, because `path` may name another file by
/// the time it is opened. The check before that is for the error: opening a
/// socket or a FIFO fails for reasons that do not name them.
#[cfg(unix)]
fn open_checked(
    options: &mut OpenOptions,
    path: &Path,
    allowed: impl Fn(&FileType) -> bool,
) -> std::io::Result<File> {
    let check = |metadata: Metadata| {
        let file_type = metadata.file_type();
        if allowed(&file_type) {
            return Ok(());
        }
        let kind = if file_type.is_dir() {
            "directory"
        } else if file_type.is_fifo() {
            "FIFO"
        } else if file_type.is_socket() {
            "socket"
        } else {
            "device"
        };
        Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("refusing to operate on a {kind}"),
        ))
    };
    check(std::fs::metadata(path)?)?;
    let file = options
        .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    check(file.metadata()?)?;
    Ok(file)
}

#[derive(Debug, Clone, Default)]
pub struct StdIo;

impl Io for StdIo {
    fn is_available(&self) -> bool {
        true
    }

    fn read(&self, path: &Path, max_bytes: Option<usize>) -> Result<Vec<u8>, Box<dyn Error>> {
        #[cfg(unix)]
        let opened = open_checked(OpenOptions::new().read(true), path, FileType::is_file);
        #[cfg(not(unix))]
        let opened = std::fs::File::open(path);
        let file = opened.map_err(|e| error_with_path(path, e))?;
        if let Ok(metadata) = file.metadata() {
            let bytes = usize::try_from(metadata.len()).unwrap_or(usize::MAX);
            check_file_size(bytes, max_bytes)?;
        }
        // The file can be larger than its metadata says, for example when
        // something is still writing to it.
        let readable = max_bytes.map_or(u64::MAX, |max| (max as u64).saturating_add(1));
        let mut content = Vec::new();
        file.take(readable)
            .read_to_end(&mut content)
            .map_err(|e| error_with_path(path, e))?;
        check_file_size(content.len(), max_bytes)?;
        Ok(content)
    }

    fn write(
        &mut self,
        path: &Path,
        content: &[u8],
        max_bytes: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        // The budget must be checked before touching the filesystem so an
        // over-budget write never creates directories or replaces a file.
        check_file_size(content.len(), max_bytes)?;
        // Opened as a file, the end of a pipe would be refused, and a file that
        // the output is redirected to would be replaced.
        if let Some(mut stream) = standard_stream(path) {
            return stream
                .write_all(content)
                .and_then(|()| stream.flush())
                .map_err(|e| error_with_path(path, e));
        }
        // Follow a symlink to its target before doing anything else: renaming
        // over the link path would replace the link instead of updating the
        // file it points at, which is what `std::fs::write` used to do.
        let destination = resolve_destination(path).map_err(|e| error_with_path(path, e))?;
        if let Some(parent) = destination.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|e| error_with_path(path, e))?;
            }
        }
        write_destination(&destination, content).map_err(|e| error_with_path(path, e))?;
        Ok(())
    }
}

/// Maximum number of symlinks followed while resolving a destination. Mirrors
/// the Linux limit (`SYMLOOP_MAX`, 40) so a symlink loop fails instead of
/// spinning.
#[cfg(unix)]
const MAX_SYMLINK_DEPTH: usize = 40;

/// Resolve the final symlink component of `path`, if any.
///
/// Relative link targets are resolved against the directory containing the
/// link. The loop keeps resolving chains so the returned path names a regular
/// destination (or a dangling link's target, which lets the atomic write create
/// it through the link, matching `std::fs::write`).
#[cfg(unix)]
fn resolve_destination(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..=MAX_SYMLINK_DEPTH {
        let metadata = match std::fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(current),
            Err(error) => return Err(error),
        };
        if !metadata.file_type().is_symlink() {
            return Ok(current);
        }
        let target = std::fs::read_link(&current)?;
        current = if target.is_absolute() {
            target
        } else {
            let parent = current.parent().unwrap_or_else(|| Path::new(""));
            parent.join(target)
        };
    }
    Err(std::io::Error::other("too many levels of symbolic links"))
}

/// Replace `path` with `content`.
///
/// On POSIX systems the content is written to a fresh temporary file in the
/// destination directory, synced, and then renamed over the destination. A
/// failure at any point removes the temporary file and leaves the previous
/// destination untouched: a truncated destination is never observable.
///
/// When the destination already exists, its permission bits are copied onto the
/// temporary file before the rename so replacing a private (e.g. 0600) backup or
/// config file does not widen its permissions to the temp file's defaults.
#[cfg(unix)]
fn write_destination(path: &Path, content: &[u8]) -> std::io::Result<()> {
    // Rename only needs write permission on the containing directory, so an
    // existing destination must be checked explicitly: opening it for writing
    // (without truncating) reproduces the permission semantics of the former
    // `std::fs::write`, which failed with PermissionDenied for read-only files.
    // A dangling symlink target does not exist yet and is expected to be
    // created, so NotFound is skipped.
    match open_checked(OpenOptions::new().write(true), path, |file_type| {
        file_type.is_file() || file_type.is_char_device() || file_type.is_block_device()
    }) {
        // A rename would replace the device with a regular file. `file` cannot
        // take the content: without blocking, a busy terminal refuses it.
        Ok(file) if !file.metadata()?.is_file() => {
            return std::fs::write(path, content);
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let destination_permissions = std::fs::metadata(path)
        .ok()
        .map(|metadata| metadata.permissions());
    // Create the temporary file with the destination's mode (when it exists) so
    // private content is never briefly readable under an umask-derived default
    // mode while it is being written. New destinations keep the previous
    // default create mode.
    let create_mode = destination_permissions
        .as_ref()
        .map_or(0o666, PermissionsExt::mode);
    let (temp_path, mut temp_file) = create_temp_file(path, create_mode)?;
    let write_result = (|| -> std::io::Result<()> {
        temp_file.write_all(content)?;
        if let Some(permissions) = destination_permissions.as_ref() {
            temp_file.set_permissions(permissions.clone())?;
        }
        temp_file.sync_all()
    })();
    drop(temp_file);
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp_path, path) {
        let _ = std::fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

/// Windows cannot atomically rename over an existing file with
/// [`std::fs::rename`], so keep the previous direct-write behavior there. The
/// supported POSIX targets (Linux/macOS) always take the atomic path above.
#[cfg(not(unix))]
fn write_destination(path: &Path, content: &[u8]) -> std::io::Result<()> {
    std::fs::write(path, content)
}

/// On non-POSIX platforms the direct write already follows symlinks, so the
/// destination path is used as-is.
#[cfg(not(unix))]
fn resolve_destination(path: &Path) -> std::io::Result<PathBuf> {
    Ok(path.to_path_buf())
}

#[cfg(unix)]
static NEXT_TEMP_FILE_ID: AtomicU64 = AtomicU64::new(0);

/// Create an empty, uniquely named temporary file next to `path` with the given
/// creation mode (still subject to the process umask).
///
/// The name is hidden (leading `.`) and carries the process id plus a
/// process-local counter, and `create_new` guards against collisions with a
/// stale or concurrently created entry.
#[cfg(unix)]
fn create_temp_file(path: &Path, mode: u32) -> std::io::Result<(PathBuf, std::fs::File)> {
    let parent = path.parent().unwrap_or_else(|| Path::new(""));
    for _ in 0..32 {
        let id = NEXT_TEMP_FILE_ID.fetch_add(1, Ordering::Relaxed);
        // The name is independent of the destination's own file name so a
        // 255-byte destination (NAME_MAX) can still be written through this
        // path without `File name too long`. A leading `.` keeps the file
        // hidden; pid + process-local counter keep it unique.
        let temp_name = OsString::from(format!(".fl-tmp.{}.{}", std::process::id(), id));
        let temp_path = parent.join(temp_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&temp_path)
        {
            Ok(file) => return Ok((temp_path, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "could not create a unique temporary file",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_accepts_usize_max_as_an_unbounded_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("data.txt");
        std::fs::write(&path, b"abc").unwrap();
        let io = StdIo;
        assert_eq!(io.read(&path, Some(usize::MAX)).unwrap(), b"abc");
        assert_eq!(io.read(&path, Some(usize::MAX - 1)).unwrap(), b"abc");
        assert_eq!(io.read(&path, Some(3)).unwrap(), b"abc");
        let err = io.read(&path, Some(2)).unwrap_err().to_string();
        assert_eq!(err, "file size limit exceeded (max 2)");
    }

    /// A process that is killed leaves its temporary file behind, and another
    /// one can get the same number later.
    #[cfg(unix)]
    #[test]
    fn a_temporary_file_does_not_replace_one_that_is_left_over() {
        let dir = tempfile::tempdir().unwrap();
        // Other tests take some of the next numbers at the same time.
        let next = NEXT_TEMP_FILE_ID.load(Ordering::Relaxed);
        let left_over: Vec<_> = (next..next + 16)
            .map(|id| {
                dir.path()
                    .join(format!(".fl-tmp.{}.{id}", std::process::id()))
            })
            .collect();
        for path in &left_over {
            std::fs::write(path, b"left over").unwrap();
        }
        let path = dir.path().join("data.txt");
        StdIo.write(&path, b"new", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
        for path in &left_over {
            assert_eq!(std::fs::read(path).unwrap(), b"left over");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_that_is_not_possible_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, b"").unwrap();
        let err = StdIo.write(&file.join("data.txt"), b"new", None);
        let err = err.unwrap_err().to_string();
        assert!(err.contains("Not a directory"), "{err}");
        let err = create_temp_file(&dir.path().join("missing/data.txt"), 0o600);
        assert_eq!(err.unwrap_err().kind(), std::io::ErrorKind::NotFound);
    }
}
