use crate::error::SessionError;
use crate::types::{SessionEntry, SessionHeader};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Byte range of a single serialized entry record inside an append-only store (such as JSONL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntryLocation {
    pub offset: u64,
    pub len: usize,
}

/// Single line record deserialized from JSONL storage.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum SessionRecord {
    Header(SessionHeader),
    Entry(SessionEntry),
}

/// Borrowed serialization wrapper avoiding `SessionEntry::clone()` on every append.
#[derive(Serialize)]
#[serde(tag = "record", rename_all = "snake_case")]
enum SessionRecordRef<'a> {
    Header(&'a SessionHeader),
    Entry(&'a SessionEntry),
}

/// Result payload of [`SessionStore::load_indexed`].
pub type IndexedSessionLoad = (
    Option<SessionHeader>,
    Vec<(SessionEntry, Option<EntryLocation>)>,
);

/// Append-only persistence backend for [`crate::SessionManager`].
pub trait SessionStore: Send + Sync {
    /// Whether this store supports O(1) random-access hydration (`read_entry_at`) for evicted
    /// disk-backed payloads.
    fn supports_random_access(&self) -> bool {
        false
    }

    /// Optional on-disk transcript file path (for post-compaction lookup hints).
    fn transcript_path(&self) -> Option<&Path> {
        None
    }

    /// Load existing header (if initialized) and all appended entries in write order.
    fn load(&self) -> Result<(Option<SessionHeader>, Vec<SessionEntry>), SessionError>;

    /// Load header and all entries together with optional random-access byte locations.
    /// Disk-backed stores (such as [`JsonlSessionStore`]) override this so [`crate::SessionManager`]
    /// can evict cold entry payloads from RAM and hydrate them on demand in O(1).
    fn load_indexed(&self) -> Result<IndexedSessionLoad, SessionError> {
        let (header, entries) = self.load()?;
        Ok((header, entries.into_iter().map(|e| (e, None)).collect()))
    }

    /// Stream header and indexed entries one record at a time so callers can index metadata and
    /// immediately evict heavyweight payloads without ever buffering the whole session file in RAM.
    fn stream_indexed(
        &self,
        on_entry: &mut dyn FnMut(SessionEntry, Option<EntryLocation>),
    ) -> Result<Option<SessionHeader>, SessionError> {
        let (header, entries) = self.load_indexed()?;
        for (entry, location) in entries {
            on_entry(entry, location);
        }
        Ok(header)
    }

    /// Persist the session header record.
    fn write_header(&self, header: &SessionHeader) -> Result<(), SessionError>;

    /// Append a single session entry record.
    fn append_entry(&self, entry: &SessionEntry) -> Result<(), SessionError>;

    /// Append a single session entry record and optionally return its random-access location.
    fn append_entry_located(
        &self,
        entry: &SessionEntry,
    ) -> Result<Option<EntryLocation>, SessionError> {
        self.append_entry(entry)?;
        Ok(None)
    }

    /// Hydrate a single previously stored entry by its [`EntryLocation`].
    fn read_entry_at(&self, _location: EntryLocation) -> Result<SessionEntry, SessionError> {
        Err(SessionError::InvalidSessionFile(
            "session store does not support random-access entry reads".to_string(),
        ))
    }
}

/// Thread-safe in-memory [`SessionStore`] for ephemeral sessions and tests.
#[derive(Debug, Default)]
pub struct MemorySessionStore {
    inner: Mutex<(Option<SessionHeader>, Vec<SessionEntry>)>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl SessionStore for MemorySessionStore {
    fn load(&self) -> Result<(Option<SessionHeader>, Vec<SessionEntry>), SessionError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        Ok((guard.0.clone(), guard.1.clone()))
    }

    fn write_header(&self, header: &SessionHeader) -> Result<(), SessionError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.0 = Some(header.clone());
        Ok(())
    }

    fn append_entry(&self, entry: &SessionEntry) -> Result<(), SessionError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.1.push(entry.clone());
        Ok(())
    }
}

/// Strict LF-delimited (`\n`) append-only JSONL file [`SessionStore`].
#[derive(Debug)]
pub struct JsonlSessionStore {
    path: PathBuf,
    write_lock: Mutex<()>,
}

impl JsonlSessionStore {
    /// Create or open a JSONL session store at `path`. Parent directories are created on write.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            write_lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn append_record_ref(
        &self,
        record: &SessionRecordRef<'_>,
    ) -> Result<EntryLocation, SessionError> {
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut buf = Vec::with_capacity(256);
        serde_json::to_writer(&mut buf, record)?;
        buf.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let offset = file.metadata()?.len();
        file.write_all(&buf)?;
        file.flush()?;
        Ok(EntryLocation {
            offset,
            len: buf.len(),
        })
    }
}

impl SessionStore for JsonlSessionStore {
    fn supports_random_access(&self) -> bool {
        true
    }

    fn load(&self) -> Result<(Option<SessionHeader>, Vec<SessionEntry>), SessionError> {
        let (header, indexed) = self.load_indexed()?;
        Ok((header, indexed.into_iter().map(|(e, _)| e).collect()))
    }

    fn load_indexed(&self) -> Result<IndexedSessionLoad, SessionError> {
        let mut entries = Vec::new();
        let header = self.stream_indexed(&mut |entry, location| {
            entries.push((entry, location));
        })?;
        Ok((header, entries))
    }

    fn stream_indexed(
        &self,
        on_entry: &mut dyn FnMut(SessionEntry, Option<EntryLocation>),
    ) -> Result<Option<SessionHeader>, SessionError> {
        const MAX_RETAINED_LINE_BUF_BYTES: usize = 64 * 1024;
        let _guard = self.write_lock.lock().unwrap_or_else(|e| e.into_inner());
        if !self.path.exists() {
            return Ok(None);
        }
        let file = fs::File::open(&self.path)?;
        let mut reader = BufReader::new(file);
        let mut header: Option<SessionHeader> = None;
        let mut line_buf = String::new();
        let mut offset: u64 = 0;
        let mut line_idx: usize = 0;

        loop {
            if line_buf.capacity() > MAX_RETAINED_LINE_BUF_BYTES {
                line_buf = String::new();
            } else {
                line_buf.clear();
            }
            let bytes_read = reader.read_line(&mut line_buf)?;
            if bytes_read == 0 {
                break;
            }
            let line_offset = offset;
            offset = offset.saturating_add(bytes_read as u64);
            let current_line = line_idx;
            line_idx += 1;

            let trimmed = line_buf.trim();
            if trimmed.is_empty() {
                continue;
            }
            let record: SessionRecord = serde_json::from_str(trimmed).map_err(|err| {
                SessionError::InvalidSessionFile(format!(
                    "line {}: failed to parse JSONL record: {err}",
                    current_line + 1
                ))
            })?;
            match record {
                SessionRecord::Header(h) => {
                    if header.is_none() {
                        header = Some(h);
                    }
                }
                SessionRecord::Entry(e) => {
                    on_entry(
                        e,
                        Some(EntryLocation {
                            offset: line_offset,
                            len: bytes_read,
                        }),
                    );
                }
            }
        }

        Ok(header)
    }

    fn write_header(&self, header: &SessionHeader) -> Result<(), SessionError> {
        self.append_record_ref(&SessionRecordRef::Header(header))?;
        Ok(())
    }

    fn append_entry(&self, entry: &SessionEntry) -> Result<(), SessionError> {
        self.append_record_ref(&SessionRecordRef::Entry(entry))?;
        Ok(())
    }

    fn append_entry_located(
        &self,
        entry: &SessionEntry,
    ) -> Result<Option<EntryLocation>, SessionError> {
        self.append_record_ref(&SessionRecordRef::Entry(entry))
            .map(Some)
    }

    fn transcript_path(&self) -> Option<&Path> {
        Some(&self.path)
    }

    fn read_entry_at(&self, location: EntryLocation) -> Result<SessionEntry, SessionError> {
        let mut file = fs::File::open(&self.path)?;
        file.seek(SeekFrom::Start(location.offset))?;
        let mut buf = vec![0u8; location.len];
        file.read_exact(&mut buf)?;
        let text = std::str::from_utf8(&buf).map_err(|err| {
            SessionError::InvalidSessionFile(format!(
                "invalid UTF-8 at offset {}: {err}",
                location.offset
            ))
        })?;
        let record: SessionRecord = serde_json::from_str(text.trim()).map_err(|err| {
            SessionError::InvalidSessionFile(format!(
                "failed to parse JSONL record at offset {}: {err}",
                location.offset
            ))
        })?;
        match record {
            SessionRecord::Entry(e) => Ok(e),
            SessionRecord::Header(_) => Err(SessionError::InvalidSessionFile(format!(
                "expected entry record at offset {}, found header",
                location.offset
            ))),
        }
    }
}
