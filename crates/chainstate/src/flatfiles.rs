use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use fluxd_storage::Durability;

const FLATFILE_WRITE_BUF_BYTES: usize = 256 * 1024;

#[cfg(unix)]
fn sync_directory(path: &Path) -> std::io::Result<()> {
    File::open(path)?.sync_all()
}

// Like Fjall, use the file's own flush on platforms without Unix directory fsync.
#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> std::io::Result<()> {
    Ok(())
}

fn ensure_directory(dir: &Path) -> std::io::Result<()> {
    let mut parents = Vec::new();
    for path in dir.ancestors() {
        let Some(parent) = path.parent() else { break };
        parents.push(if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        });
        if parent.try_exists()? {
            break;
        }
    }
    std::fs::create_dir_all(dir)?;
    // Also covers directories left visible by a previous interrupted creation.
    for parent in parents {
        sync_directory(parent)?;
    }
    Ok(())
}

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
        assert_eq!(
            store.read(loc0).expect("read 0 after truncate"),
            b"first_block"
        );
        assert!(store.file_len(1).expect("len 1").is_none());
    }

    #[test]
    fn rollover_sync_failure_after_read_never_releases_the_outgoing_file() {
        for fault in [SyncFault::Data, SyncFault::Directory] {
            let dir = tempfile::tempdir().unwrap();
            let store =
                FlatFileStore::new_with_prefix_and_sync(dir.path(), "blk", 10, false).unwrap();
            let first = store.append(b"first").unwrap();
            assert_eq!(store.read(first).unwrap(), b"first");
            *store.fail_sync.lock().unwrap() = Some(fault);
            assert!(store.append(b"second").is_err());
            assert!(!store.file_path(1).exists());
            let state = store.state.lock().unwrap();
            assert_eq!(state.current_file, 0);
            assert!(state.active_file.as_ref().unwrap().dirty);
            drop(state);
            // The injected fault was one-shot. Retrying fdatasync after a
            // writeback error cannot establish whether the old data survived.
            assert!(store.sync().is_err());
            assert!(store.append(b"later").is_err());
        }
    }

    #[test]
    fn tip_and_ibd_directory_sync_failures_seal_the_database() {
        use fluxd_storage::{
            memory::MemoryStore, overlay::WriteOverlayStore, Column, KeyValueStore,
        };

        for ibd in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = WriteOverlayStore::new(MemoryStore::new());
            let store = FlatFileStore::new_with_prefix_and_sync(dir.path(), "blk", 1000, !ibd)
                .unwrap()
                .with_durability(Arc::clone(db.durability()));
            *store.fail_sync.lock().unwrap() = Some(SyncFault::Directory);
            if ibd {
                db.enable_buffering().unwrap();
                for _ in 0..20 {
                    let loc = store.append(b"buffered").unwrap();
                    db.put(Column::Meta, b"last", &loc.encode()).unwrap();
                }
                assert!(store.set_sync_on_append(true).is_err());
                assert!(!store.sync_on_append());
            } else {
                assert!(store.append(b"tip").is_err());
            }
            assert!(db.sync().is_err());
            assert!(db.disable_and_flush().is_err());
            assert!(db.put(Column::Meta, b"last", b"new").is_err());
            assert_eq!(db.inner().get(Column::Meta, b"last").unwrap(), None);
        }
    }

    #[test]
    fn buffered_data_barrier_runs_once_per_dirty_batch() {
        let dir = tempfile::tempdir().unwrap();
        let store =
            FlatFileStore::new_with_prefix_and_sync(dir.path(), "blk", 4096, false).unwrap();
        for _ in 0..64 {
            store.append(b"record").unwrap();
        }
        assert_eq!(std::fs::metadata(store.file_path(0)).unwrap().len(), 0);
        store.sync().unwrap();
        *store.fail_sync.lock().unwrap() = Some(SyncFault::Data);
        store.sync().expect("clean barrier does no file I/O");
        let next = store.append(b"after sync").unwrap();
        assert!(store.location_fits(next).unwrap());
        assert!(store.sync().is_err(), "metadata read must leave data dirty");
    }

    #[test]
    fn marker_failure_prevents_prune_unlink() {
        let dir = tempfile::tempdir().unwrap();
        let store = FlatFileStore::new(dir.path(), 9).unwrap();
        store.append(b"first").unwrap();
        store.append(b"second").unwrap();
        std::fs::create_dir(dir.path().join(".pruned")).unwrap();
        assert!(store.mark_pruned().is_err());
        assert!(store.remove_file(0).is_err());
        assert!(store.file_path(0).exists());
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
    durability: Arc<Durability>,
    state: Mutex<FlatFileState>,
    #[cfg(test)]
    fail_sync: Mutex<Option<SyncFault>>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq)]
enum SyncFault {
    Data,
    Directory,
}

struct ActiveFlatFile {
    file_id: u32,
    writer: BufWriter<File>,
    // Reads may drain the buffer. Only a successful file and directory
    // sync can clear these obligations.
    dirty: bool,
    directory_dirty: bool,
}

impl std::fmt::Debug for ActiveFlatFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveFlatFile")
            .field("file_id", &self.file_id)
            .field("dirty", &self.dirty)
            .field("directory_dirty", &self.directory_dirty)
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
        ensure_directory(&dir)?;
        let (current_file, current_len) = Self::locate_active_file(&dir, &prefix, max_file_size)?;
        Ok(Self {
            dir,
            prefix,
            max_file_size,
            sync_on_append: AtomicBool::new(sync_on_append),
            durability: Arc::default(),
            #[cfg(test)]
            fail_sync: Mutex::new(None),
            state: Mutex::new(FlatFileState {
                current_file,
                current_len,
                active_file: None,
            }),
        })
    }

    pub fn with_durability(mut self, durability: Arc<Durability>) -> Self {
        self.durability = durability;
        self
    }

    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut FlatFileState) -> Result<T, FlatFileError>,
    ) -> Result<T, FlatFileError> {
        let mut state = self.state.lock().map_err(|_| {
            self.durability.fail("flatfile lock poisoned");
            std::io::Error::other("flatfile lock poisoned")
        })?;
        self.durability.check().map_err(std::io::Error::other)?;
        operation(&mut state).inspect_err(|err| {
            if let FlatFileError::Io(_) = err {
                self.durability
                    .fail(format_args!("{} flatfile: {err}", self.prefix));
            }
        })
    }

    pub fn set_sync_on_append(&self, enabled: bool) -> Result<(), FlatFileError> {
        self.with_state(|state| {
            if enabled {
                self.sync_active(state)?;
            }
            self.sync_on_append.store(enabled, Ordering::Release);
            Ok(())
        })
    }

    pub fn sync_on_append(&self) -> bool {
        self.sync_on_append.load(Ordering::Acquire)
    }

    pub fn append(&self, bytes: &[u8]) -> Result<FileLocation, FlatFileError> {
        let len = u32::try_from(bytes.len()).map_err(|_| FlatFileError::InvalidLocation)?;
        let needed = 4u64
            .checked_add(u64::from(len))
            .ok_or(FlatFileError::InvalidLocation)?;
        self.with_state(|state| self.append_locked(state, bytes, len, needed))
    }

    fn append_locked(
        &self,
        state: &mut FlatFileState,
        bytes: &[u8],
        len: u32,
        needed: u64,
    ) -> Result<FileLocation, FlatFileError> {
        if state.current_len > 0 && state.current_len.saturating_add(needed) > self.max_file_size {
            self.sync_active(state)?;
            state.current_file = state
                .current_file
                .checked_add(1)
                .ok_or(FlatFileError::InvalidLocation)?;
            state.active_file = None;
            state.current_len = 0;
        }
        let file_id = state.current_file;
        let offset = state.current_len;
        let end = offset
            .checked_add(needed)
            .ok_or(FlatFileError::InvalidLocation)?;
        if state.active_file.is_none() {
            let path = self.file_path(file_id);
            let mut file = OpenOptions::new()
                .create(offset == 0)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&path)?;
            if file.metadata()?.len() != offset {
                return Err(std::io::Error::other("unexpected flatfile length on append").into());
            }
            file.seek(SeekFrom::Start(offset))?;
            state.active_file = Some(ActiveFlatFile {
                file_id,
                writer: BufWriter::with_capacity(FLATFILE_WRITE_BUF_BYTES, file),
                dirty: false,
                directory_dirty: true,
            });
        }

        let active = state.active_file.as_mut().expect("active file initialized");
        active.dirty = true;
        active.writer.write_all(&len.to_le_bytes())?;
        active.writer.write_all(bytes)?;
        if self.sync_on_append() {
            self.sync_active(state)?;
        }
        state.current_len = end;
        Ok(FileLocation {
            file_id,
            offset,
            len,
        })
    }

    pub fn sync(&self) -> Result<(), FlatFileError> {
        self.with_state(|state| self.sync_active(state))
    }

    fn sync_active(&self, state: &mut FlatFileState) -> Result<(), FlatFileError> {
        if let Some(active) = state.active_file.as_mut() {
            if active.dirty {
                active.writer.flush()?;
                #[cfg(test)]
                self.inject_sync_failure(SyncFault::Data)?;
                active.writer.get_ref().sync_data()?;
                if active.directory_dirty {
                    #[cfg(test)]
                    self.inject_sync_failure(SyncFault::Directory)?;
                    sync_directory(&self.dir)?;
                    active.directory_dirty = false;
                }
                active.dirty = false;
            }
        }
        Ok(())
    }

    #[cfg(test)]
    fn inject_sync_failure(&self, point: SyncFault) -> std::io::Result<()> {
        let mut fault = self.fail_sync.lock().unwrap();
        if *fault == Some(point) {
            *fault = None;
            return Err(std::io::Error::other("injected sync failure"));
        }
        Ok(())
    }

    fn flush_for_read(&self, file_id: u32) -> Result<(), FlatFileError> {
        self.with_state(|state| {
            if let Some(active) = state.active_file.as_mut() {
                if active.file_id == file_id && !active.writer.buffer().is_empty() {
                    active.writer.flush()?;
                }
            }
            Ok(())
        })
    }

    pub fn file_len(&self, file_id: u32) -> Result<Option<u64>, FlatFileError> {
        self.flush_for_read(file_id)?;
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
        self.with_state(|state| {
            self.sync_active(state)?;
            state.active_file = None;
            let cleaned = self.truncate_tail(committed_file, committed_len)?;
            state.current_file = committed_file;
            state.current_len = committed_len;
            Ok(cleaned)
        })
    }

    fn truncate_tail(
        &self,
        committed_file: u32,
        committed_len: u64,
    ) -> Result<usize, FlatFileError> {
        let mut cleaned = 0usize;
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

        cleaned += self.remove_matching(|id| id > committed_file)?;
        Ok(cleaned)
    }

    pub fn read(&self, location: FileLocation) -> Result<Vec<u8>, FlatFileError> {
        if location.len == 0 {
            return Err(FlatFileError::InvalidLocation);
        }
        self.flush_for_read(location.file_id)?;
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

    pub(crate) fn mark_pruned(&self) -> Result<(), FlatFileError> {
        self.with_state(|_| {
            let marker = OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(self.dir.join(".pruned"))?;
            marker.sync_all()?;
            sync_directory(&self.dir)?;
            Ok(())
        })
    }

    pub fn remove_files_below(&self, min_file_id: u32) -> Result<usize, FlatFileError> {
        self.with_state(|state| {
            if min_file_id > state.current_file {
                return Err(std::io::Error::other("prune boundary past active flatfile").into());
            }
            self.remove_matching(|id| id < min_file_id)
        })
    }

    fn remove_matching(&self, matches: impl Fn(u32) -> bool) -> Result<usize, FlatFileError> {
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
            if matches(file_id) {
                match std::fs::remove_file(entry.path()) {
                    Ok(()) => removed = removed.saturating_add(1),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(FlatFileError::Io(err)),
                }
            }
        }
        if removed != 0 {
            sync_directory(&self.dir)?;
        }
        Ok(removed)
    }

    pub fn remove_file(&self, file_id: u32) -> Result<(), FlatFileError> {
        self.with_state(|state| {
            if file_id >= state.current_file {
                return Err(std::io::Error::other("refusing to prune active flatfile").into());
            }
            match std::fs::remove_file(self.file_path(file_id)) {
                Ok(()) => sync_directory(&self.dir)?,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(err.into()),
            }
            Ok(())
        })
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
            Some((last_id, len)) if len >= max_file_size => Ok((
                last_id
                    .checked_add(1)
                    .ok_or(FlatFileError::InvalidLocation)?,
                0,
            )),
            Some((last_id, len)) => Ok((last_id, len)),
            None => Ok((0, 0)),
        }
    }
}
