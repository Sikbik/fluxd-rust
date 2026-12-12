//! Durable, private writes for node configuration, peer state and wallet data.
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) static PRIVATE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
pub(crate) fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let dir = File::open(parent)?;
    match dir.sync_all() {
        // Some Unix filesystems explicitly reject fsync on directory descriptors.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::InvalidInput
            ) =>
        {
            static WARN: std::sync::Once = std::sync::Once::new();
            WARN.call_once(|| log_warn!("Filesystem does not support directory sync. Private file renames may not survive power loss."));
            Ok(())
        }
        result => result,
    }
}

// std::fs has no portable directory handle for fsync outside Unix.
// The file itself is still synced before publication.
#[cfg(not(unix))]
pub(crate) fn sync_parent_dir(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

pub(crate) fn sync_published_file(path: &Path) -> std::io::Result<()> {
    sync_parent_dir(path).map_err(|err| {
        std::io::Error::new(
            err.kind(),
            format!("private file is visible but directory sync failed: {err}"),
        )
    })
}

/// Atomically writes a secret file with owner-only permissions (`0o600`) from creation,
/// `sync_all()` before rename, parent-directory fsync, and a unique temp filename.
/// Never deletes the existing destination file if rename fails.
pub fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "refusing to write private file through symlink",
            ));
        }
    }
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("secret");
    let seq = PRIVATE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut rand_tag = [0u8; 4];
    crate::crypto_rng::fill_os_random(&mut rand_tag).map_err(std::io::Error::other)?;
    let tmp = path.with_file_name(format!(
        "{file_name}.tmp.{}.{:02x}{:02x}{:02x}{:02x}.{seq}",
        std::process::id(),
        rand_tag[0],
        rand_tag[1],
        rand_tag[2],
        rand_tag[3],
    ));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let write_res = (|| -> Result<(), std::io::Error> {
        let mut file = opts.open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(err);
    }
    sync_published_file(path)
}
