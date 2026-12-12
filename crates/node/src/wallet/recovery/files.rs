//! Private, same-filesystem staging for both directions of wallet recovery.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Component, Path, PathBuf};

use super::super::WalletError;
use WalletError::InvalidData;

pub(super) const STAGE_PREFIX: &str = ".wallet-recovery-";

pub(super) fn directory(path: &Path) -> Result<PathBuf, WalletError> {
    // A trailing separator or "/." can make lstat follow the last symlink.
    let path: PathBuf = path.components().collect();
    let meta = fs::symlink_metadata(&path)?;
    if !meta.is_dir() {
        return Err(InvalidData("expected a real directory, not a link"));
    }
    // Never stage secrets where another account can replace our temporary directory.
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
            || (meta.uid() != crate::current_effective_uid() && meta.uid() != 0)
        {
            return Err(InvalidData(
                "recovery directory must not be writable by other users",
            ));
        }
    }
    Ok(fs::canonicalize(path)?)
}

pub(super) fn exists(path: &Path) -> Result<bool, WalletError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true), // Includes dangling symlinks.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn open_regular(path: &Path) -> Result<File, WalletError> {
    let before = fs::symlink_metadata(path)?;
    if !before.is_file() {
        return Err(InvalidData("recovery requires regular, non-link files"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    // O_NONBLOCK | O_NOFOLLOW, including if the entry changes after lstat.
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        #[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
        opts.custom_flags(0o4000 | 0o100000);
        #[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
        opts.custom_flags(0o4000 | 0o400000);
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(0x0004 | 0x0100);
    }
    let file = opts.open(path)?;
    let after = file.metadata()?;
    if !after.is_file() {
        return Err(InvalidData("recovery requires regular files"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if after.nlink() != 1 || (before.dev(), before.ino()) != (after.dev(), after.ino()) {
            return Err(InvalidData("recovery refuses linked or replaced files"));
        }
    }
    Ok(file)
}

pub(super) fn new_file(path: &Path) -> Result<File, WalletError> {
    let mut opts = OpenOptions::new();
    opts.write(true).read(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if file.metadata()?.mode() & 0o777 != 0o600 {
            return Err(InvalidData("recovery requires owner-only files (0600)"));
        }
    }
    Ok(file)
}

pub(super) fn new_dir(path: &Path) -> Result<(), WalletError> {
    if !cfg!(any(target_os = "linux", target_os = "macos")) {
        return Err(InvalidData(
            "exclusive recovery publication unavailable on this platform",
        ));
    }
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fs::symlink_metadata(path)?.mode() & 0o777 != 0o700 {
            return Err(InvalidData(
                "recovery requires owner-only directories (0700)",
            ));
        }
    }
    Ok(())
}

pub(super) struct Stage {
    pub path: PathBuf,
    pub destination: PathBuf,
    parent: File,
    published: bool,
}

impl Stage {
    pub fn new(destination: &Path, bundle: Option<&Path>) -> Result<Self, WalletError> {
        if destination.components().any(|c| c == Component::ParentDir) {
            return Err(InvalidData(
                "recovery destination must not contain parent traversal",
            ));
        }
        let name = destination
            .file_name()
            .ok_or(InvalidData("invalid recovery destination"))?;
        let parent = directory(
            destination
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
        )?;
        let destination = parent.join(name);
        if exists(&destination)? {
            return Err(InvalidData(
                "recovery destination already exists, choose a new name",
            ));
        }
        if bundle.is_some_and(|b| parent.starts_with(b)) {
            return Err(InvalidData("cannot restore inside the recovery bundle"));
        }
        let tag = crate::crypto_rng::random_array::<16>()
            .map_err(|_| InvalidData("recovery staging entropy unavailable"))?;
        let path = parent.join(format!(
            "{STAGE_PREFIX}{}.tmp",
            crate::ssp::hex_encode(&*tag)
        ));
        let parent = File::open(parent)?;
        new_dir(&path)?;
        Ok(Self {
            path,
            destination,
            parent,
            published: false,
        })
    }

    pub fn publish(mut self) -> Result<(), WalletError> {
        // Flush every new directory entry, then publish all files in one operation.
        File::open(&self.path)?.sync_all()?;
        rename_new(&self.path, &self.destination)?;
        self.published = true;
        self.parent.sync_all().map_err(|_| {
            InvalidData(
                "recovery directory published but parent sync failed, verify before relying on it",
            )
        })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

// std::fs::rename on Unix can silently replace a directory created after preflight.
// Use exclusive rename on supported release platforms, including for empty targets.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_new(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::{c_char, CString};
    use std::os::unix::ffi::OsStrExt;
    let src = CString::new(src.as_os_str().as_bytes())?;
    let dst = CString::new(dst.as_os_str().as_bytes())?;
    #[cfg(target_os = "linux")]
    let rc = {
        extern "C" {
            fn renameat2(
                oldfd: i32,
                old: *const c_char,
                newfd: i32,
                new: *const c_char,
                flags: u32,
            ) -> i32;
        }
        const AT_FDCWD: i32 = -100;
        const RENAME_NOREPLACE: u32 = 1;
        // SAFETY: Both absolute, NUL-terminated paths stay alive throughout the call.
        unsafe {
            renameat2(
                AT_FDCWD,
                src.as_ptr(),
                AT_FDCWD,
                dst.as_ptr(),
                RENAME_NOREPLACE,
            )
        }
    };
    #[cfg(target_os = "macos")]
    let rc = {
        extern "C" {
            fn renamex_np(old: *const c_char, new: *const c_char, flags: u32) -> i32;
        }
        const RENAME_EXCL: u32 = 0x4;
        // SAFETY: Both absolute, NUL-terminated paths stay alive throughout the call.
        unsafe { renamex_np(src.as_ptr(), dst.as_ptr(), RENAME_EXCL) }
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn rename_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "exclusive directory publication unavailable",
    ))
}
