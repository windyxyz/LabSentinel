//! One process-local ledger for managed storage writes, used by HTTP and jobs.
use std::{
    fs, io,
    ops::RangeInclusive,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use ls_store::Store;
use rusqlite::{Connection, OptionalExtension};

pub const QUOTA_MB_KEY: &str = "storage.max_total_mb";
const DEFAULT_QUOTA_MB: u64 = 2048;
const RECOUNT: Duration = Duration::from_secs(30);
pub const DATABASE_HEADROOM: u64 = 64 * 1024 * 1024;

#[derive(Clone, Default)]
pub struct DiskBudget(Arc<Mutex<BudgetState>>);

#[derive(Debug)]
pub struct BudgetStats {
    pub used: u64,
    pub reserved: u64,
    pub denied: u64,
    pub last_denial: Option<&'static str>,
}

impl DiskBudget {
    pub fn stats(&self) -> BudgetStats {
        let state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        BudgetStats {
            used: state.used,
            reserved: state.reserved,
            denied: state.denied,
            last_denial: state.last_denial,
        }
    }
}

#[derive(Default)]
struct BudgetState {
    used: u64,
    reserved: u64,
    measured: Option<Instant>,
    generation: u64,
    denied: u64,
    last_denial: Option<&'static str>,
    reclaiming: bool,
}

/// Keeps managed writers out while native SQLite needs temporary space to shrink.
pub struct ReclaimGuard {
    budget: DiskBudget,
}

impl Drop for ReclaimGuard {
    fn drop(&mut self) {
        let mut state = self
            .budget
            .0
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.measured = None;
        state.reclaiming = false;
        state.generation = state.generation.wrapping_add(1);
    }
}

pub struct WriteReservation {
    budget: Arc<Mutex<BudgetState>>,
    maximum: u64,
    committed: u64,
}

impl WriteReservation {
    pub fn maximum(&self) -> u64 {
        self.maximum
    }

    pub fn commit(mut self, written: u64) {
        assert!(written <= self.maximum);
        self.committed = written;
    }

    pub fn note_denial(&self, reason: &'static str) {
        self.budget
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .deny(reason);
    }

    pub fn trim(&mut self, retained: u64) {
        assert!(retained <= self.maximum);
        let mut state = self
            .budget
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.reserved -= self.maximum - retained;
        state.generation = state.generation.wrapping_add(1);
        self.maximum = retained;
    }
}

impl BudgetState {
    fn deny(&mut self, reason: &'static str) {
        self.denied = self.denied.saturating_add(1);
        self.last_denial = Some(reason);
    }
}

impl Drop for WriteReservation {
    fn drop(&mut self) {
        let mut state = self
            .budget
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        state.reserved -= self.maximum;
        state.used = state.used.saturating_add(self.committed);
        state.generation = state.generation.wrapping_add(1);
    }
}

impl DiskBudget {
    pub fn try_begin_reclaim(&self) -> Option<ReclaimGuard> {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        if state.reclaiming || state.reserved != 0 {
            return None;
        }
        state.reclaiming = true;
        Some(ReclaimGuard {
            budget: self.clone(),
        })
    }

    pub fn reserve(
        &self,
        root: &Path,
        limit: u64,
        requested: RangeInclusive<u64>,
        free_space: impl FnOnce(&Path) -> io::Result<u64>,
    ) -> Result<WriteReservation, &'static str> {
        let (need_recount, generation) = {
            let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if state.reclaiming {
                state.deny("storage_busy");
                return Err("storage_busy");
            }
            // Do not count live temporary files and their reservations twice.
            let need_recount =
                state.reserved == 0 && state.measured.is_none_or(|time| time.elapsed() >= RECOUNT);
            (need_recount, state.generation)
        };

        let measured_used = if need_recount {
            match measure_bytes(root) {
                Ok(bytes) => Some(bytes),
                Err(_) => {
                    self.0
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .deny("storage_budget_unavailable");
                    return Err("storage_budget_unavailable");
                }
            }
        } else {
            None
        };

        {
            let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
            if state.reclaiming {
                state.deny("storage_busy");
                return Err("storage_busy");
            }
            if let Some(used) =
                measured_used.filter(|_| state.reserved == 0 && state.generation == generation)
            {
                state.used = used;
                state.measured = Some(Instant::now());
            }
            let by_quota = limit
                .saturating_sub(state.used)
                .saturating_sub(DATABASE_HEADROOM)
                .saturating_sub(state.reserved);
            if by_quota < *requested.start() {
                state.deny("storage_quota");
                return Err("storage_quota");
            }
        }

        let free = match free_space(root) {
            Ok(bytes) => bytes,
            Err(_) => {
                self.0
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .deny("storage_budget_unavailable");
                return Err("storage_budget_unavailable");
            }
        };

        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        let decision = (|| {
            if state.reclaiming {
                return Err("storage_busy");
            }
            let by_quota = limit
                .saturating_sub(state.used)
                .saturating_sub(DATABASE_HEADROOM)
                .saturating_sub(state.reserved);
            if by_quota < *requested.start() {
                return Err("storage_quota");
            }
            let by_space = free
                .saturating_sub(DATABASE_HEADROOM)
                .saturating_sub(state.reserved);
            if by_space < *requested.start() {
                return Err("storage_space");
            }
            Ok((*requested.end()).min(by_quota).min(by_space))
        })();
        match decision {
            Ok(maximum) => {
                state.reserved += maximum;
                state.generation = state.generation.wrapping_add(1);
                Ok(WriteReservation {
                    budget: self.0.clone(),
                    maximum,
                    committed: 0,
                })
            }
            Err(reason) => {
                state.deny(reason);
                Err(reason)
            }
        }
    }

    pub fn invalidate_measurement(&self) {
        let mut state = self.0.lock().unwrap_or_else(|error| error.into_inner());
        state.measured = None;
        state.generation = state.generation.wrapping_add(1);
    }
}

pub fn quota_bytes(store: &Store) -> u64 {
    read_quota_bytes(store.conn()).unwrap_or(DEFAULT_QUOTA_MB * 1024 * 1024)
}

pub fn read_quota_bytes(conn: &Connection) -> rusqlite::Result<u64> {
    let value = conn
        .query_row(
            "SELECT value FROM app_settings WHERE key=?1",
            [QUOTA_MB_KEY],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let mb = value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_QUOTA_MB)
        .clamp(256, 512 * 1024);
    Ok(mb * 1024 * 1024)
}

pub fn dir_size_bytes(dir: &Path) -> u64 {
    measure_bytes(dir).unwrap_or(0)
}

fn measure_bytes(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let p = entry?.path();
        let md = match fs::symlink_metadata(&p) {
            Ok(md) => md,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if md.file_attributes() & 0x400 != 0 {
                continue;
            } // Do not descend into reparse points.
        }
        if md.is_file() {
            total = total.saturating_add(md.len());
        } else if md.is_dir() {
            match measure_bytes(&p) {
                Ok(bytes) => total = total.saturating_add(bytes),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
    }
    Ok(total)
}

/// Allows ZIP seek-back for headers without ever extending beyond its lease.
pub struct CappedFile {
    file: fs::File,
    offset: u64,
    cap: u64,
}

impl CappedFile {
    pub fn new(file: fs::File, cap: u64) -> Self {
        Self {
            file,
            offset: 0,
            cap,
        }
    }

    pub fn into_file(self) -> fs::File {
        self.file
    }
}

impl io::Write for CappedFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.offset.saturating_add(buf.len() as u64) > self.cap {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let n = self.file.write(buf)?;
        self.offset += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl io::Seek for CappedFile {
    fn seek(&mut self, from: io::SeekFrom) -> io::Result<u64> {
        self.offset = self.file.seek(from)?;
        Ok(self.offset)
    }
}
