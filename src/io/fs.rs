use std::error::Error;
use std::io::Read;
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::{file_io_budget_error, Io};

/// Prefix an operating-system error with the path the operation was issued
/// against, e.g. `"/tmp/missing.txt: No such file or directory (os error 2)"`.
///
/// The original [`std::io::ErrorKind`] is preserved so callers can still branch
/// on it while users can see which path failed.
fn error_with_path(path: &Path, error: std::io::Error) -> Box<dyn Error> {
    std::io::Error::new(error.kind(), format!("{}: {error}", path.display())).into()
}

/// Reject file types whose `open(2)` can block indefinitely (FIFO without a
/// peer, UNIX socket). Regular files, directories, device nodes, and still-
/// missing paths pass through: the subsequent `open` either succeeds or fails
/// with the same `io::Error` the caller would have seen without this check.
#[cfg(unix)]
fn reject_blocking_file_type(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::FileTypeExt;
    match std::fs::metadata(path) {
        Ok(metadata) => {
            let file_type = metadata.file_type();
            if file_type.is_fifo() || file_type.is_socket() {
                Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to operate on a FIFO or socket (would block)",
                ))
            } else {
                Ok(())
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(not(unix))]
fn reject_blocking_file_type(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct StdIo;

impl Io for StdIo {
    fn is_available(&self) -> bool {
        true
    }

    fn read(&self, path: &Path, max_bytes: Option<usize>) -> Result<Vec<u8>, Box<dyn Error>> {
        reject_blocking_file_type(path).map_err(|e| error_with_path(path, e))?;
        let mut file = std::fs::File::open(path).map_err(|e| error_with_path(path, e))?;
        if let Ok(metadata) = file.metadata() {
            if let Some(limit) = max_bytes {
                if metadata.len() > limit as u64 {
                    return Err(file_io_budget_error(limit).into());
                }
            }
        }
        let mut buf = Vec::new();
        match max_bytes {
            Some(limit) => {
                // `usize::MAX` is a valid explicit budget (notably on 64-bit
                // hosts). Adding one must not overflow in debug builds or
                // wrap to `take(0)` (silently reading nothing) in release.
                let mut take = file.take((limit as u64).saturating_add(1));
                take.read_to_end(&mut buf)
                    .map_err(|e| error_with_path(path, e))?;
                if buf.len() > limit {
                    return Err(file_io_budget_error(limit).into());
                }
            }
            None => {
                file.read_to_end(&mut buf)
                    .map_err(|e| error_with_path(path, e))?;
            }
        }
        Ok(buf)
    }

    fn write(
        &mut self,
        path: &Path,
        content: &[u8],
        max_bytes: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        // The budget must be checked before touching the filesystem so an
        // over-budget write never creates directories or replaces a file.
        if let Some(limit) = max_bytes {
            if content.len() > limit {
                return Err(file_io_budget_error(limit).into());
            }
        }
        // Follow a symlink to its target before doing anything else: renaming
        // over the link path would replace the link instead of updating the
        // file it points at, which is what `std::fs::write` used to do.
        let destination = resolve_destination(path).map_err(|e| error_with_path(path, e))?;
        reject_blocking_file_type(&destination).map_err(|e| error_with_path(path, e))?;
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
    if let Err(error) = OpenOptions::new().write(true).open(path) {
        if error.kind() != std::io::ErrorKind::NotFound {
            return Err(error);
        }
    }
    // Only regular files (and still-missing destinations) get the atomic
    // temp-file + rename path. Writing to a device node, FIFO, or socket
    // through a rename would silently replace the special file with a regular
    // one; fall back to a direct write so these work like the original
    // `std::fs::write`.
    if let Ok(metadata) = std::fs::metadata(path) {
        if !metadata.file_type().is_file() {
            return std::fs::write(path, content);
        }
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
        assert!(err.contains("max file io bytes (2)"), "{err}");
    }
}
