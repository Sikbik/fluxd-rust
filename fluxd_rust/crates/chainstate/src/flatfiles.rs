use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

const FLATFILE_WRITE_BUF_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileLocation {
    pub file_id: u32,
    pub offset: u64,
    pub len: u32,
}

impl FileLocation {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..4].copy_from_slice(&self.file_id.to_le_bytes());
        out[4..12].copy_from_slice(&self.offset.to_le_bytes());
        out[12..16].copy_from_slice(&self.len.to_le_bytes());
        out
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 16 {
            return None;
        }
        let file_id = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
        let offset = u64::from_le_bytes(bytes[4..12].try_into().ok()?);
        let len = u32::from_le_bytes(bytes[12..16].try_into().ok()?);
        Some(Self {
            file_id,
            offset,
            len,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locate_active_file_uses_highest_id_with_holes() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join("data00000.dat"), vec![0u8; 10]).expect("write 0");
        std::fs::write(dir.path().join("data00002.dat"), vec![0u8; 20]).expect("write 2");

        let store = FlatFileStore::new(dir.path(), 1_000_000).expect("flatfiles");
        let loc = store.append(b"hello").expect("append");
        assert_eq!(loc.file_id, 2);
        assert_eq!(loc.offset, 20);
        assert_eq!(store.read(loc).expect("read"), b"hello");
    }

    #[test]
    fn truncate_after_removes_uncommitted_tail_and_rollover_files() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FlatFileStore::new(dir.path(), 32).expect("flatfiles");
        let loc0 = store.append(b"0123456789").expect("append 0");
        assert_eq!(loc0.file_id, 0);
        let committed_len = loc0.offset + 4 + u64::from(loc0.len);

        // Simulate uncommitted appends that spill into file 1 before a crash.
        let loc1 = store.append(b"uncommitted_a").expect("append 1");
        assert_eq!(loc1.file_id, 0);
        let loc2 = store.append(b"uncommitted_rollover").expect("append 2");
        assert_eq!(loc2.file_id, 1);

        let cleaned = store
            .truncate_after(0, committed_len)
            .expect("truncate_after");
        assert_eq!(cleaned, 2);
        assert_eq!(store.file_len(0).expect("len 0"), Some(committed_len));
        assert_eq!(store.file_len(1).expect("len 1"), None);
        assert!(store.location_fits(loc0).expect("fits 0"));
        assert!(!store.location_fits(loc1).expect("does not fit 1"));

        // Subsequent append must resume cleanly at committed_len.
        let loc_next = store.append(b"next").expect("append next");
        assert_eq!(loc_next.file_id, 0);
        assert_eq!(loc_next.offset, committed_len);
        assert_eq!(store.read(loc_next).expect("read next"), b"next");
    }

    #[test]
    fn truncate_after_detects_missing_or_short_committed_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = FlatFileStore::new(dir.path(), 1_000_000).expect("flatfiles");
        let loc0 = store.append(b"hello").expect("append");
        let committed_len = loc0.offset + 4 + u64::from(loc0.len);
        assert!(matches!(
            store.truncate_after(0, committed_len + 10),
            Err(FlatFileError::LengthMismatch)
        ));
        assert!(matches!(
            store.truncate_after(2, 10),
            Err(FlatFileError::LengthMismatch)
        ));
    }

    #[test]
    fn buffered_appends_are_coherent_for_reads_rollover_and_truncate() {
        let dir = tempfile::tempdir().expect("tempdir");
        let store =
            FlatFileStore::new_with_prefix_and_sync(dir.path(), "blk", 40, false).expect("store");

        let loc0 = store.append(b"first_block").expect("append 0");
        let loc1 = store.append(b"second_block").expect("append 1");
        assert_eq!(loc0.file_id, 0);
        assert_eq!(loc1.file_id, 0);

        // Reads and metadata checks must see buffered writes even before explicit sync().
        assert!(store.location_fits(loc0).expect("fits 0"));
        assert!(store.location_fits(loc1).expect("fits 1"));
        assert_eq!(store.read(loc0).expect("read 0"), b"first_block");
        assert_eq!(store.read(loc1).expect("read 1"), b"second_block");

        // Rollover into file 1 must flush and sync file 0 cleanly.
        let loc2 = store.append(b"third_block_rollover").expect("append 2");
        assert_eq!(loc2.file_id, 1);
        assert_eq!(store.read(loc2).expect("read 2"), b"third_block_rollover");

        // Explicit sync and truncate_after work cleanly on buffered files.
        store.sync().expect("sync");
        let committed_len = loc0.offset + 4 + u64::from(loc0.len);
        let cleaned = store
            .truncate_after(0, committed_len)
            .expect("truncate_after");
        assert_eq!(cleaned, 2);
        assert_eq!(store.read(loc0).expect("read 0 after truncate"), b"first_block");
        assert!(store.file_len(1).expect("len 1").is_none());
    }
}

#[derive(Debug)]
pub enum FlatFileError {
    Io(std::io::Error),
    InvalidLocation,
    LengthMismatch,
}

impl std::fmt::Display for FlatFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlatFileError::Io(err) => write!(f, "{err}"),
            FlatFileError::InvalidLocation => write!(f, "invalid flatfile location"),
            FlatFileError::LengthMismatch => write!(f, "flatfile length mismatch"),
        }
    }
}

impl std::error::Error for FlatFileError {}

impl From<std::io::Error> for FlatFileError {
    fn from(err: std::io::Error) -> Self {
        FlatFileError::Io(err)
    }
}

pub struct FlatFileStore {
    dir: PathBuf,
    prefix: String,
    max_file_size: u64,
    sync_on_append: AtomicBool,
    state: Mutex<FlatFileState>,
}

struct ActiveFlatFile {
    file_id: u32,
    writer: BufWriter<File>,
    cursor: u64,
    dirty: bool,
}

impl std::fmt::Debug for ActiveFlatFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveFlatFile")
            .field("file_id", &self.file_id)
            .field("cursor", &self.cursor)
            .field("dirty", &self.dirty)
            .finish()
    }
}

#[derive(Debug)]
struct FlatFileState {
    current_file: u32,
    current_len: u64,
    active_file: Option<ActiveFlatFile>,
}

impl FlatFileStore {
    pub fn new(dir: impl Into<PathBuf>, max_file_size: u64) -> Result<Self, FlatFileError> {
        Self::new_with_prefix(dir, "data", max_file_size)
    }

    pub fn new_with_prefix(
        dir: impl Into<PathBuf>,
        prefix: impl Into<String>,
        max_file_size: u64,
    ) -> Result<Self, FlatFileError> {
        Self::new_with_prefix_and_sync(dir, prefix, max_file_size, true)
    }

    pub fn new_with_prefix_and_sync(
        dir: impl Into<PathBuf>,
        prefix: impl Into<String>,
        max_file_size: u64,
        sync_on_append: bool,
    ) -> Result<Self, FlatFileError> {
        let dir = dir.into();
        let prefix = prefix.into();
        std::fs::create_dir_all(&dir)?;
        let (current_file, current_len) = Self::locate_active_file(&dir, &prefix, max_file_size)?;
        Ok(Self {
            dir,
            prefix,
            max_file_size,
            sync_on_append: AtomicBool::new(sync_on_append),
            state: Mutex::new(FlatFileState {
                current_file,
                current_len,
                active_file: None,
            }),
        })
    }

    pub fn set_sync_on_append(&self, enabled: bool) {
        self.sync_on_append.store(enabled, Ordering::Release);
        if enabled {
            if let Ok(mut state) = self.state.lock() {
                if let Some(active) = state.active_file.as_mut() {
                    if active.dirty && active.writer.flush().is_ok() {
                        let _ = active.writer.get_ref().sync_data();
                        active.dirty = false;
                    }
                }
            }
        }
    }

    pub fn sync_on_append(&self) -> bool {
        self.sync_on_append.load(Ordering::Acquire)
    }

    pub fn append(&self, bytes: &[u8]) -> Result<FileLocation, FlatFileError> {
        let len = u32::try_from(bytes.len()).map_err(|_| FlatFileError::InvalidLocation)?;
        let needed = 4u64
            .checked_add(u64::from(len))
            .ok_or(FlatFileError::InvalidLocation)?;
        let mut state = self.state.lock().expect("flatfile lock");
        if state.current_len > 0 && state.current_len.saturating_add(needed) > self.max_file_size {
            if let Some(mut active) = state.active_file.take() {
                if active.dirty {
                    active.writer.flush()?;
                }
                let _ = active.writer.get_ref().sync_data();
            }
            state.current_file = state
                .current_file
                .checked_add(1)
                .ok_or(FlatFileError::InvalidLocation)?;
            state.current_len = 0;
        }
        let file_id = state.current_file;
        let offset = state.current_len;
        let need_open = match &state.active_file {
            Some(active) => active.file_id != file_id,
            None => true,
        };
        if need_open {
            if let Some(mut prev) = state.active_file.take() {
                if prev.dirty {
                    prev.writer.flush()?;
                }
            }
            let path = self.file_path(file_id);
            let mut file = OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)?;
            file.seek(SeekFrom::Start(offset))?;
            state.active_file = Some(ActiveFlatFile {
                file_id,
                writer: BufWriter::with_capacity(FLATFILE_WRITE_BUF_BYTES, file),
                cursor: offset,
                dirty: false,
            });
        }

        let sync_now = self.sync_on_append.load(Ordering::Acquire);
        let active = state
            .active_file
            .as_mut()
            .expect("active file initialized");
        let write_result = (|| -> std::io::Result<()> {
            if active.cursor != offset {
                if active.dirty {
                    active.writer.flush()?;
                    active.dirty = false;
                }
                active.writer.get_mut().seek(SeekFrom::Start(offset))?;
                active.cursor = offset;
            }
            active.writer.write_all(&len.to_le_bytes())?;
            active.writer.write_all(bytes)?;
            active.cursor = offset + needed;
            active.dirty = true;
            if sync_now {
                active.writer.flush()?;
                active.writer.get_ref().sync_data()?;
                active.dirty = false;
            }
            Ok(())
        })();
        if let Err(err) = write_result {
            if let Some(active) = state.active_file.take() {
                let _ = active.writer.get_ref().set_len(offset);
                let _ = active.writer.get_ref().sync_data();
            }
            return Err(FlatFileError::Io(err));
        }
        state.current_len = offset + needed;
        Ok(FileLocation {
            file_id,
            offset,
            len,
        })
    }

    pub fn sync(&self) -> Result<(), FlatFileError> {
        let mut state = self.state.lock().expect("flatfile lock");
        if let Some(active) = state.active_file.as_mut() {
            if active.dirty {
                active.writer.flush()?;
                active.dirty = false;
            }
            active.writer.get_ref().sync_data()?;
        }
        Ok(())
    }

    pub fn file_len(&self, file_id: u32) -> Result<Option<u64>, FlatFileError> {
        {
            let mut state = self.state.lock().expect("flatfile lock");
            if let Some(active) = state.active_file.as_mut() {
                if active.file_id == file_id && active.dirty {
                    active.writer.flush()?;
                    active.dirty = false;
                }
            }
        }
        let path = self.file_path(file_id);
        match std::fs::metadata(&path) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(FlatFileError::Io(err)),
        }
    }

    pub fn location_fits(&self, location: FileLocation) -> Result<bool, FlatFileError> {
        if location.len == 0 {
            return Ok(false);
        }
        let Some(end) = location
            .offset
            .checked_add(4)
            .and_then(|v| v.checked_add(u64::from(location.len)))
        else {
            return Ok(false);
        };
        let Some(file_len) = self.file_len(location.file_id)? else {
            return Ok(false);
        };
        Ok(end <= file_len)
    }

    /// Truncates or removes flatfile bytes written past `(committed_file, committed_len)`.
    ///
    /// Returns the number of files truncated or removed. Fails with
    /// `FlatFileError::LengthMismatch` if `committed_file` is missing (when `committed_len > 0`)
    /// or shorter than `committed_len`.
    pub fn truncate_after(
        &self,
        committed_file: u32,
        committed_len: u64,
    ) -> Result<usize, FlatFileError> {
        let mut state = self.state.lock().expect("flatfile lock");
        if let Some(mut active) = state.active_file.take() {
            if active.file_id == committed_file && active.dirty {
                let _ = active.writer.flush();
            }
        }

        let mut cleaned = 0usize;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with(&self.prefix) || !name.ends_with(".dat") {
                continue;
            }
            let id_part = &name[self.prefix.len()..name.len().saturating_sub(4)];
            let Ok(file_id) = id_part.parse::<u32>() else {
                continue;
            };
            if file_id > committed_file {
                std::fs::remove_file(entry.path())?;
                cleaned = cleaned.saturating_add(1);
            }
        }

        let committed_path = self.file_path(committed_file);
        match std::fs::metadata(&committed_path) {
            Ok(meta) => {
                let actual_len = meta.len();
                if actual_len < committed_len {
                    return Err(FlatFileError::LengthMismatch);
                }
                if actual_len > committed_len {
                    let file = OpenOptions::new().write(true).open(&committed_path)?;
                    file.set_len(committed_len)?;
                    file.sync_data()?;
                    cleaned = cleaned.saturating_add(1);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                if committed_len > 0 {
                    return Err(FlatFileError::LengthMismatch);
                }
            }
            Err(err) => return Err(FlatFileError::Io(err)),
        }

        state.current_file = committed_file;
        state.current_len = committed_len;
        Ok(cleaned)
    }

    pub fn read(&self, location: FileLocation) -> Result<Vec<u8>, FlatFileError> {
        if location.len == 0 {
            return Err(FlatFileError::InvalidLocation);
        }
        {
            let mut state = self.state.lock().expect("flatfile lock");
            if let Some(active) = state.active_file.as_mut() {
                if active.file_id == location.file_id && active.dirty {
                    active.writer.flush()?;
                    active.dirty = false;
                }
            }
        }
        let path = self.file_path(location.file_id);
        let mut file = File::open(&path)?;
        file.seek(SeekFrom::Start(location.offset))?;
        let mut len_bytes = [0u8; 4];
        file.read_exact(&mut len_bytes)?;
        let stored_len = u32::from_le_bytes(len_bytes);
        if stored_len != location.len {
            return Err(FlatFileError::LengthMismatch);
        }
        let mut buffer = vec![0u8; stored_len as usize];
        file.read_exact(&mut buffer)?;
        Ok(buffer)
    }

    fn file_path(&self, file_id: u32) -> PathBuf {
        self.dir.join(format!("{}{file_id:05}.dat", self.prefix))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn remove_files_below(&self, min_file_id: u32) -> Result<usize, FlatFileError> {
        let mut state = self.state.lock().expect("flatfile lock");
        if matches!(&state.active_file, Some(active) if active.file_id < min_file_id) {
            state.active_file = None;
        }
        let mut removed = 0usize;
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with(&self.prefix) || !name.ends_with(".dat") {
                continue;
            }
            let id_part = &name[self.prefix.len()..name.len().saturating_sub(4)];
            let Ok(file_id) = id_part.parse::<u32>() else {
                continue;
            };
            if file_id < min_file_id {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => removed = removed.saturating_add(1),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(FlatFileError::Io(err)),
                }
            }
        }
        Ok(removed)
    }

    pub fn remove_file(&self, file_id: u32) -> Result<(), FlatFileError> {
        let mut state = self.state.lock().expect("flatfile lock");
        if matches!(&state.active_file, Some(active) if active.file_id == file_id) {
            state.active_file = None;
        }
        let path = self.file_path(file_id);
        std::fs::remove_file(&path)?;
        Ok(())
    }

    fn locate_active_file(
        dir: &Path,
        prefix: &str,
        max_file_size: u64,
    ) -> Result<(u32, u64), FlatFileError> {
        let mut last_existing: Option<(u32, u64)> = None;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if !file_type.is_file() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with(prefix) || !name.ends_with(".dat") {
                continue;
            }
            let id_part = &name[prefix.len()..name.len().saturating_sub(4)];
            let Ok(file_id) = id_part.parse::<u32>() else {
                continue;
            };
            let len = entry.metadata()?.len();
            match last_existing {
                Some((current, _)) if file_id <= current => {}
                _ => last_existing = Some((file_id, len)),
            }
        }

        match last_existing {
            Some((last_id, len)) if len >= max_file_size => Ok((last_id + 1, 0)),
            Some((last_id, len)) => Ok((last_id, len)),
            None => Ok((0, 0)),
        }
    }
}
