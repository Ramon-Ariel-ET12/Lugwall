//! File helpers for rendered output.
//!
//! Every theme file is written through [`write_if_changed`]: identical content
//! is left untouched, so a repeated render neither rewrites the file nor wakes
//! the watchers that shells and terminal emulators put on it.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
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

/// One staged destination for [`commit_transaction`].
pub(crate) struct TransactionWrite {
    pub path: PathBuf,
    pub bytes: Vec<u8>,
    pub in_place: bool,
}

/// Test-only failure injection for transaction stages.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TransactionFault {
    #[default]
    None,
    Stage(usize),
    Backup(usize),
    Publish(usize),
    /// Fail after an in-place destination was opened/truncated, simulating a
    /// partial write error.
    PublishWrite(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HookPhase {
    Before,
    After,
}

struct TxEntry {
    original: PathBuf,
    target: PathBuf,
    bytes: Vec<u8>,
    in_place: bool,
    temp: Option<PathBuf>,
    backup: Option<PathBuf>,
    published: bool,
}

fn unique_sibling(path: &Path, tag: &str) -> PathBuf {
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".tmp.{}.{seq}.{tag}", std::process::id()));
    path.with_file_name(name)
}

fn create_private(path: &Path) -> io::Result<std::fs::File> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
    }
    opts.open(path)
}

fn create_temp_sibling(target: &Path, tag: &str) -> io::Result<(PathBuf, std::fs::File)> {
    for _ in 0..64 {
        let candidate = unique_sibling(target, tag);
        match create_private(&candidate) {
            Ok(file) => return Ok((candidate, file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "cannot allocate transaction temp file",
    ))
}

/// Follow a destination symlink (dotfile managers) so the link survives and the
/// real file is replaced atomically in its own directory.
fn resolve_destination(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..32 {
        match std::fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link = std::fs::read_link(&current)?;
                current = if link.is_absolute() {
                    link
                } else {
                    current
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .join(link)
                };
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(current),
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("too many symlinks resolving {}", path.display()),
    ))
}

fn cleanup_entry(entry: &mut TxEntry) {
    if let Some(path) = entry.temp.take() {
        let _ = std::fs::remove_file(path);
    }
    if let Some(path) = entry.backup.take() {
        let _ = std::fs::remove_file(path);
    }
}

fn restore_published(entry: &mut TxEntry) -> Result<(), String> {
    if !entry.published {
        return Ok(());
    }
    let result = if let Some(backup) = entry.backup.clone() {
        if entry.in_place {
            let old = std::fs::read(&backup).map_err(|e| e.to_string());
            match old {
                Ok(old) => {
                    let mut opts = std::fs::OpenOptions::new();
                    opts.write(true).truncate(true);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::OpenOptionsExt;
                        opts.custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                    }
                    match opts.open(&entry.target) {
                        Ok(mut file) => match file
                            .write_all(&old)
                            .and_then(|_| file.flush())
                            .map_err(|e| e.to_string())
                        {
                            Ok(()) => {
                                let _ = std::fs::remove_file(&backup);
                                entry.backup = None;
                                Ok(())
                            }
                            Err(e) => Err(e),
                        },
                        Err(e) => Err(e.to_string()),
                    }
                }
                Err(e) => Err(e),
            }
        } else {
            std::fs::rename(&backup, &entry.target)
                .map(|_| entry.backup = None)
                .map_err(|e| e.to_string())
        }
    } else {
        std::fs::remove_file(&entry.target)
            .or_else(|e| {
                if e.kind() == io::ErrorKind::NotFound {
                    Ok(())
                } else {
                    Err(e)
                }
            })
            .map_err(|e| e.to_string())
    };
    entry.published = false;
    result
}

/// Publish a batch of files with rollback on recoverable failure.
///
/// Every changed destination is rendered to a private sibling temp file first,
/// existing destinations are copied to sibling backups, and only then are the
/// files published in order. `hook(index, phase)` runs immediately before and
/// after each publication; a hook failure rolls back every published file.
/// Cross-filesystem atomicity across independent directories is not possible
/// with ordinary rename; this transaction guarantees all-or-nothing behaviour
/// for process-level failures and documents that a crash between renames can
/// leave completed files plus `.tmp.<pid>` backups on disk (removed later by
/// [`cleanup_temp_files`]).
pub(crate) fn commit_transaction<F>(
    writes: &[TransactionWrite],
    fault: TransactionFault,
    mut hook: F,
) -> Result<Vec<PathBuf>, String>
where
    F: FnMut(usize, HookPhase) -> Result<(), String>,
{
    if writes.is_empty() {
        return Ok(Vec::new());
    }
    let mut entries: Vec<TxEntry> = Vec::with_capacity(writes.len());
    let mut prepare_error: Option<String> = None;
    for (index, write) in writes.iter().enumerate() {
        if fault == TransactionFault::Stage(index) {
            prepare_error = Some(format!("injected transaction stage failure at {index}"));
            break;
        }
        let target = match resolve_destination(&write.path) {
            Ok(target) => target,
            Err(e) => {
                prepare_error = Some(format!("{}: {e}", write.path.display()));
                break;
            }
        };
        if let Some(parent) = target.parent() {
            if !parent.as_os_str().is_empty() {
                if let Err(e) = std::fs::create_dir_all(parent) {
                    prepare_error = Some(format!("{}: {e}", write.path.display()));
                    break;
                }
            }
        }
        let existing_meta = match std::fs::metadata(&target) {
            Ok(meta) => {
                if !meta.is_file() {
                    prepare_error = Some(format!(
                        "{}: destination is not a regular file",
                        write.path.display()
                    ));
                    break;
                }
                Some(meta)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => {
                prepare_error = Some(format!("{}: {e}", write.path.display()));
                break;
            }
        };
        let existed = existing_meta.is_some();
        let (temp, mut temp_file) = match create_temp_sibling(&target, "stage") {
            Ok(pair) => pair,
            Err(e) => {
                prepare_error = Some(format!("{}: stage: {e}", write.path.display()));
                break;
            }
        };
        let staged = (|| -> io::Result<()> {
            temp_file.write_all(&write.bytes)?;
            temp_file.flush()?;
            if let Some(meta) = &existing_meta {
                temp_file.set_permissions(meta.permissions())?;
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    temp_file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                }
            }
            Ok(())
        })();
        drop(temp_file);
        if let Err(e) = staged {
            let _ = std::fs::remove_file(&temp);
            prepare_error = Some(format!("{}: stage: {e}", write.path.display()));
            break;
        }
        let mut backup = None;
        if existed {
            if fault == TransactionFault::Backup(index) {
                let _ = std::fs::remove_file(&temp);
                prepare_error = Some(format!("injected backup failure at {index}"));
                break;
            }
            let backup_result = (|| -> io::Result<PathBuf> {
                let (backup_path, mut backup_file) = create_temp_sibling(&target, "bak")?;
                let mut source = std::fs::File::open(&target)?;
                io::copy(&mut source, &mut backup_file)?;
                backup_file.flush()?;
                if let Some(meta) = &existing_meta {
                    backup_file.set_permissions(meta.permissions())?;
                }
                Ok(backup_path)
            })();
            match backup_result {
                Ok(path) => backup = Some(path),
                Err(e) => {
                    let _ = std::fs::remove_file(&temp);
                    prepare_error = Some(format!("{}: backup: {e}", write.path.display()));
                    break;
                }
            }
        }
        entries.push(TxEntry {
            original: write.path.clone(),
            target,
            bytes: write.bytes.clone(),
            in_place: write.in_place,
            temp: Some(temp),
            backup,
            published: false,
        });
    }
    if let Some(error) = prepare_error {
        for entry in &mut entries {
            cleanup_entry(entry);
        }
        return Err(error);
    }

    let mut rollback_error: Option<String> = None;
    let mut failure: Option<String> = None;
    for (index, entry) in entries.iter_mut().enumerate() {
        if let Err(e) = hook(index, HookPhase::Before) {
            failure = Some(e);
            break;
        }
        if fault == TransactionFault::Publish(index) {
            failure = Some(format!("injected transaction publish failure at {index}"));
            break;
        }
        let publish_result: io::Result<()> = if entry.in_place {
            // Opening with truncate(true) makes the entry dirty before the
            // write can fail; mark it published so rollback restores the backup
            // (or removes a newly created file) on partial-write errors too.
            entry.published = true;
            (|| -> io::Result<()> {
                let mut opts = std::fs::OpenOptions::new();
                opts.write(true).create(true).truncate(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    opts.mode(0o600)
                        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC);
                }
                let mut file = opts.open(&entry.target)?;
                if fault == TransactionFault::PublishWrite(index) {
                    return Err(io::Error::other("injected in-place write failure"));
                }
                file.write_all(&entry.bytes)?;
                file.flush()
            })()
        } else {
            let temp = entry.temp.as_ref().expect("staged temp");
            std::fs::rename(temp, &entry.target)
        };
        match publish_result {
            Ok(()) => {
                if !entry.in_place {
                    entry.temp = None;
                    entry.published = true;
                }
            }
            Err(e) => {
                failure = Some(format!("{}: publish: {e}", entry.original.display()));
                break;
            }
        }
        if let Err(e) = hook(index, HookPhase::After) {
            failure = Some(e);
            break;
        }
    }

    if let Some(error) = failure {
        for entry in entries.iter_mut().rev() {
            if let Err(e) = restore_published(entry) {
                // Never delete the only surviving copy of the previous file
                // when restoring it failed; move it out of `cleanup_entry` and
                // report its path.
                if let Some(backup) = entry.backup.take() {
                    rollback_error.get_or_insert_with(|| {
                        format!(
                            "{}: {e}; previous file kept at {}",
                            entry.target.display(),
                            backup.display()
                        )
                    });
                } else {
                    rollback_error
                        .get_or_insert_with(|| format!("{}: {e}", entry.target.display()));
                }
            }
        }
        for entry in &mut entries {
            cleanup_entry(entry);
        }
        return Err(match rollback_error {
            Some(rollback) => format!("{error}; rollback failed: {rollback}"),
            None => error,
        });
    }

    for entry in &mut entries {
        // Published non-in-place entries consumed their temp via rename; the
        // in-place staged copy and the backups are no longer needed.
        cleanup_entry(entry);
    }
    Ok(entries.into_iter().map(|entry| entry.original).collect())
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

    #[cfg(unix)]
    #[test]
    fn transaction_preserves_symlinks_inodes_and_rolls_back() {
        use std::os::unix::fs::{symlink, MetadataExt};
        let d = dir("txlinks");
        let target = d.join("real.css");
        std::fs::write(&target, b"old").unwrap();
        let link = d.join("link.css");
        symlink(&target, &link).unwrap();
        let writes = [TransactionWrite {
            path: link.clone(),
            bytes: b"new".to_vec(),
            in_place: false,
        }];
        // Injected publish failure leaves the target untouched and the link a link.
        assert!(commit_transaction(&writes, TransactionFault::Publish(0), |_, _| Ok(())).is_err());
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        // Successful commit updates the target without replacing the symlink.
        commit_transaction(&writes, TransactionFault::None, |_, _| Ok(())).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());

        // In-place publish preserves the inode and restores old content on a
        // post-hook failure.
        let in_place_path = d.join("watched.scss");
        std::fs::write(&in_place_path, b"old-inplace").unwrap();
        let inode = std::fs::metadata(&in_place_path).unwrap().ino();
        let requests = [TransactionWrite {
            path: in_place_path.clone(),
            bytes: b"new-inplace".to_vec(),
            in_place: true,
        }];
        // A write failure after truncate must still restore the old bytes.
        let write_failed =
            commit_transaction(&requests, TransactionFault::PublishWrite(0), |_, _| Ok(()));
        assert!(write_failed.is_err());
        assert_eq!(std::fs::read(&in_place_path).unwrap(), b"old-inplace");
        assert_eq!(std::fs::metadata(&in_place_path).unwrap().ino(), inode);

        let failed = commit_transaction(&requests, TransactionFault::None, |_, phase| {
            if phase == HookPhase::After {
                Err("post hook failed".into())
            } else {
                Ok(())
            }
        });
        assert!(failed.is_err());
        assert_eq!(std::fs::read(&in_place_path).unwrap(), b"old-inplace");
        assert_eq!(std::fs::metadata(&in_place_path).unwrap().ino(), inode);
        commit_transaction(&requests, TransactionFault::None, |_, _| Ok(())).unwrap();
        assert_eq!(std::fs::read(&in_place_path).unwrap(), b"new-inplace");
        assert_eq!(std::fs::metadata(&in_place_path).unwrap().ino(), inode);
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
