use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OpenFlags};

use crate::{vec, Store};

const MAX_READERS: usize = 4;
const READ_POOL_BUSY: &str = "read_pool_busy";

/// Distinguish local pool saturation from SQLite lock contention.
pub fn is_read_pool_busy(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::SqliteFailure(code, Some(reason))
        if code.code == rusqlite::ErrorCode::DatabaseBusy && reason == READ_POOL_BUSY)
}

#[derive(Default)]
struct Readers {
    leased: usize,
    idle: Vec<Store>,
}

struct ReaderLease<'a> {
    readers: &'a Mutex<Readers>,
    store: Option<Store>,
}

impl Drop for ReaderLease<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // Close before re-admitting a reader, so even the failure path
            // cannot have more live connections than the bound.
            drop(self.store.take());
        }
        let mut readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(store) = self.store.take() {
            readers.idle.push(store);
        }
        readers.leased -= 1;
    }
}

/// Single-writer + bounded read-only SQLite connection pool (WAL + foreign_keys=ON).
/// Eliminates per-request `Store::open` storms while keeping memory bounded.
#[derive(Clone)]
pub struct StorePool {
    path: PathBuf,
    is_memory: bool,
    writer: Arc<Mutex<Store>>,
    readers: Arc<Mutex<Readers>>,
}

impl StorePool {
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        let is_memory = path == ":memory:" || path.starts_with("file::memory:");
        let writer = Store::open(path)?;
        Ok(Self {
            path: PathBuf::from(path),
            is_memory,
            writer: Arc::new(Mutex::new(writer)),
            readers: Arc::new(Mutex::new(Readers::default())),
        })
    }

    pub fn path(&self) -> &std::path::Path {
        &self.path
    }

    pub fn with_write<T>(
        &self,
        f: impl FnOnce(&Store) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    pub fn with_read<T>(
        &self,
        f: impl FnOnce(&Store) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        if self.is_memory {
            return self.with_write(f);
        }
        let mut lease = {
            let mut readers = self.readers.lock().unwrap_or_else(|e| e.into_inner());
            if readers.leased == MAX_READERS {
                // Callers include synchronous query sections on async workers;
                // don't block them waiting for a connection or open a fifth.
                return Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                    Some(READ_POOL_BUSY.into()),
                ));
            }
            readers.leased += 1;
            ReaderLease {
                readers: &self.readers,
                store: readers.idle.pop(),
            }
        };
        if lease.store.is_none() {
            lease.store = Some(open_readonly(&self.path)?);
        }
        f(lease.store.as_ref().expect("reader opened"))
    }
}

fn open_readonly(path: &std::path::Path) -> rusqlite::Result<Store> {
    vec::register()?;
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let _ = conn.pragma_update(None, "query_only", "ON");
    let _ = conn.pragma_update(None, "foreign_keys", "ON");
    Ok(Store { conn })
}
