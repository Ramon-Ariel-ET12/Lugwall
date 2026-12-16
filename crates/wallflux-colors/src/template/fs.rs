//! File helpers for rendered output.
//!
//! Every theme file is written through [`write_if_changed`]: identical content
//! is left untouched, so a repeated render neither rewrites the file nor wakes
//! the watchers that shells and terminal emulators put on it.

use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether writing `bytes` to `path` would change anything (a missing file
/// always differs). Used to decide whether hooks have to run.
pub fn differs(path: &Path, bytes: &[u8]) -> bool {
    !matches!(std::fs::read(path), Ok(existing) if existing == bytes)
}

/// Write `bytes` to `path` only when the file content differs.
///
/// Returns whether anything was written. With `in_place`, an existing file is
/// truncated and rewritten so its inode survives (a shell watching the file
/// keeps its watch); otherwise the write goes through a sibling temp file and a
/// rename, so readers never observe a half-written file.
pub fn write_if_changed(path: &Path, bytes: &[u8], in_place: bool) -> io::Result<bool> {
    // A missing file must be written even when `bytes` is empty.
    if let Ok(existing) = std::fs::read(path) {
        if existing == bytes {
            return Ok(false);
        }
    }
    if in_place {
        std::fs::write(path, bytes)?;
        return Ok(true);
    }
    write_atomic(path, bytes)?;
    Ok(true)
}

fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    // A symlinked destination (dotfile managers) must keep pointing at its
    // target: a rename would silently replace the link with a regular file.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return std::fs::write(path, bytes);
        }
    }
    // O_EXCL|O_NOFOLLOW: a pre-created symlink or file at the temporary name
    // must never redirect the write to another path.
    let (tmp, mut file) = (0..64)
        .find_map(|_| {
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut name = path.file_name().unwrap_or_default().to_os_string();
            name.push(format!(".tmp.{}.{seq}", std::process::id()));
            let tmp = path.with_file_name(name);
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                // Create private; the destination mode is applied to the open
                // handle before rename when the destination already exists.
                opts.mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
            }
            match opts.open(&tmp) {
                Ok(file) => Some(Ok((tmp, file))),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e)),
            }
        })
        .ok_or_else(|| {
            io::Error::new(io::ErrorKind::AlreadyExists, "cannot allocate temp file")
        })??;
    let result = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        file.flush()?;
        // Keep the destination's mode (the temp was created 0600, so a 0644
        // destination is still restored from metadata below).
        if let Ok(meta) = std::fs::metadata(path) {
            file.set_permissions(meta.permissions())?;
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                // New files follow the conventional 0644 & ~umask?
                // Keep the private 0600 mode on the open handle; callers that
                // need a broader mode can chmod after creation.
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Remove stale `*.tmp.<pid>...` residue in `dir` (best effort).
pub fn cleanup_temp_files(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.contains(".tmp.") {
            let stale = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok())
                .map(|age| age > std::time::Duration::from_secs(60))
                .unwrap_or(false);
            if stale {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;

    fn dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("wf-fs-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn differs_sees_content_and_missing_files() {
        let d = dir("differs");
        let p = d.join("a.css");
        assert!(differs(&p, b"one"), "a missing file differs");
        std::fs::write(&p, b"one").unwrap();
        assert!(!differs(&p, b"one"));
        assert!(differs(&p, b"two"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn identical_content_is_not_rewritten() {
        let d = dir("same");
        let p = d.join("a.css");
        assert!(write_if_changed(&p, b"one", false).unwrap());
        let first = std::fs::metadata(&p).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert!(!write_if_changed(&p, b"one", false).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().modified().unwrap(), first);
        assert!(write_if_changed(&p, b"two", false).unwrap());
        assert_eq!(std::fs::read(&p).unwrap(), b"two");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn in_place_keeps_the_inode() {
        let d = dir("inode");
        let p = d.join("bar.scss");
        std::fs::write(&p, b"old").unwrap();
        let inode = std::fs::metadata(&p).unwrap().ino();
        assert!(write_if_changed(&p, b"new", true).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().ino(), inode);
        assert_eq!(std::fs::read(&p).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn existing_mode_and_symlinks_survive_a_write() {
        use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};
        let d = dir("mode");
        let p = d.join("private.css");
        std::fs::write(&p, b"old").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert!(write_if_changed(&p, b"new", false).unwrap());
        assert_eq!(std::fs::metadata(&p).unwrap().mode() & 0o777, 0o600);

        let target = d.join("real.css");
        std::fs::write(&target, b"old").unwrap();
        let link = d.join("link.css");
        symlink(&target, &link).unwrap();
        assert!(write_if_changed(&link, b"new", false).unwrap());
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_file_is_created() {
        let d = dir("missing");
        let p = d.join("deep/nested/x.css");
        assert!(write_if_changed(&p, b"", false).unwrap());
        assert_eq!(std::fs::read(&p).unwrap(), b"");
        let _ = std::fs::remove_dir_all(&d);
    }
}
