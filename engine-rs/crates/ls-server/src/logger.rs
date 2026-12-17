//! Size-bounded, date-stamped runtime logs. Age retention is owned by storage.rs.

use std::{
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

static LOGGER: OnceLock<LogFiles> = OnceLock::new();
const FILE_LIMIT: u64 = 4 * 1024 * 1024;
const TOTAL_LIMIT: u64 = 32 * 1024 * 1024;
const LINE_LIMIT: usize = 8192;
const CRASH_LOG_FILE: &str = "crash.log";
const CRASH_LOG_LIMIT: u64 = 512 * 1024;
const CRASH_LINE_LIMIT: usize = 2048;

struct LogFiles {
    dir: PathBuf,
    usage: Mutex<Option<u64>>,
    per_file: u64,
    total: u64,
}

pub fn init(data_dir: &Path) -> Option<PathBuf> {
    let dir = data_dir.join("logs");
    fs::create_dir_all(&dir).ok()?;
    if !ls_jobs::paths::safe_within(&dir, data_dir) {
        return None;
    }
    let state = LOGGER.get_or_init(|| LogFiles {
        dir,
        usage: Mutex::new(None),
        per_file: FILE_LIMIT,
        total: TOTAL_LIMIT,
    });
    Some(state.dir.join(log_name(&today_local(), 0)))
}

fn log_name(day: &str, generation: u8) -> String {
    if generation == 0 {
        format!("server-{day}.log")
    } else {
        format!("server-{day}.{generation}.log")
    }
}

/// Date and generation; zero is the active file for that date.
pub(crate) fn managed_name(name: &str) -> Option<(&str, u8)> {
    let stem = name.strip_prefix("server-")?.strip_suffix(".log")?;
    let (day, generation) = match stem.split_once('.') {
        None => (stem, 0),
        Some((day, "1")) => (day, 1),
        Some((day, "2")) => (day, 2),
        _ => return None,
    };
    (day.len() == 8 && day.bytes().all(|byte| byte.is_ascii_digit())).then_some((day, generation))
}

fn today_local() -> String {
    ls_core::time::local_today_compact()
}

fn regular_file(path: &Path) -> io::Result<Option<fs::Metadata>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if meta.file_attributes() & 0x400 != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
    }
    Ok(Some(meta))
}

/// Newest first, skipping links and unrelated names.
fn managed_files(dir: &Path) -> io::Result<Vec<(PathBuf, String, u8, u64)>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(dir)? {
        let item = item?;
        let name = item.file_name();
        let Some((day, generation)) = name.to_str().and_then(managed_name) else {
            continue;
        };
        if let Ok(Some(meta)) = regular_file(&item.path()) {
            entries.push((item.path(), day.to_owned(), generation, meta.len()));
        }
    }
    entries.sort_unstable_by(|a, b| b.1.cmp(&a.1).then(a.2.cmp(&b.2)));
    Ok(entries)
}

pub(crate) fn read_tail(root: &Path, max_lines: usize) -> (String, Vec<String>) {
    let dir = root.join("logs");
    if !ls_jobs::paths::safe_within(&dir, root) {
        return (log_name(&today_local(), 0), Vec::new());
    }
    tail(&dir, max_lines, 2 * 1024 * 1024)
}

fn tail(dir: &Path, max_lines: usize, max_bytes: u64) -> (String, Vec<String>) {
    let mut name = log_name(&today_local(), 0);
    let mut recent = Vec::new();
    let mut remaining = max_bytes;
    for (path, _, _, size) in managed_files(dir).unwrap_or_default() {
        if remaining == 0 || recent.len() == max_lines {
            break;
        }
        if size == 0 {
            continue;
        }
        let Ok(mut file) = fs::File::open(&path) else {
            continue;
        };
        let start = size.saturating_sub(remaining);
        if file.seek(SeekFrom::Start(start)).is_err() {
            continue;
        }
        let mut buffer = Vec::new();
        if file.take(size - start).read_to_end(&mut buffer).is_err() || buffer.is_empty() {
            continue;
        }
        if remaining == max_bytes {
            name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
        }
        remaining -= buffer.len() as u64;
        let complete = if start == 0 {
            buffer.as_slice()
        } else {
            // Omit the first line if the read starts inside a buffer of older records.
            buffer
                .iter()
                .position(|byte| *byte == b'\n')
                .map_or(&[][..], |index| &buffer[index + 1..])
        };
        recent.extend(
            String::from_utf8_lossy(complete)
                .lines()
                .rev()
                .take(max_lines - recent.len())
                .map(str::to_owned),
        );
    }
    recent.reverse();
    (name, recent)
}

impl LogFiles {
    fn write_locked(&self, usage: &mut Option<u64>, day: &str, line: &[u8]) -> io::Result<()> {
        let wanted = line.len() as u64;
        if wanted > self.per_file || wanted > self.total {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let active = self.dir.join(log_name(day, 0));
        let size = regular_file(&active)?.map_or(0, |meta| meta.len());
        if size.saturating_add(wanted) > self.per_file {
            *usage = None;
            let prev = self.dir.join(log_name(day, 1));
            let oldest = self.dir.join(log_name(day, 2));
            if regular_file(&oldest)?.is_some() {
                fs::remove_file(&oldest)?;
            }
            if regular_file(&prev)?.is_some() {
                fs::rename(prev, oldest)?;
            }
            fs::rename(&active, self.dir.join(log_name(day, 1)))?;
        }
        if usage.is_none_or(|used| used.saturating_add(wanted) > self.total) {
            let entries = managed_files(&self.dir)?;
            let mut used = entries
                .iter()
                .fold(0u64, |sum, entry| sum.saturating_add(entry.3));
            for (path, _, _, size) in entries.into_iter().rev() {
                if used.saturating_add(wanted) <= self.total {
                    break;
                }
                if path != active && fs::remove_file(&path).is_ok() {
                    used = used.saturating_sub(size);
                }
            }
            *usage = Some(used);
        }
        let used = usage.unwrap_or_default();
        if used.saturating_add(wanted) > self.total {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let free = ls_jobs::paths::disk_free_bytes(&self.dir)?;
        if wanted > free.saturating_sub(ls_jobs::disk_budget::DATABASE_HEADROOM) {
            return Err(io::ErrorKind::StorageFull.into());
        }
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(active)?;
        *usage = None; // On a partial write, recount before attempting another write.
        file.write_all(line)?;
        *usage = Some(used + wanted);
        Ok(())
    }
}

fn log_line(level: &str, msg: &str) -> String {
    // Truncate before formatting so an unusual input cannot amplify memory and disk.
    let len = msg.floor_char_boundary(LINE_LIMIT.saturating_sub(128));
    let suffix = if len != msg.len() {
        " …（已截断）"
    } else {
        ""
    };
    format!(
        "{} [{level}] {}{suffix}\n",
        crate::util::iso_now(),
        &msg[..len]
    )
}

fn append(level: &str, msg: &str) {
    let Some(log) = LOGGER.get() else { return };
    let line = log_line(level, msg);
    // A panic could occur while holding this lock; never wait from the panic hook.
    if level == "PANIC" {
        if let Ok(mut guard) = log.usage.try_lock() {
            let _ = log.write_locked(&mut guard, &today_local(), line.as_bytes());
        }
    } else if let Ok(mut guard) = log.usage.lock() {
        let _ = log.write_locked(&mut guard, &today_local(), line.as_bytes());
    }
}

pub fn info(msg: &str) {
    println!("{msg}");
    append("INFO", msg);
}

pub fn warn(msg: &str) {
    eprintln!("{msg}");
    append("WARN", msg);
}

pub fn error(msg: &str) {
    eprintln!("{msg}");
    append("ERROR", msg);
}

/// 对崩溃摘要做基础敏感凭据脱敏（RTSP/HTTP 账号密码、URL 查询参数、Bearer Token、常见密钥参数），绝不落盘明文凭据。
pub(crate) fn redact_crash_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for word in raw.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        if lower.contains("://") {
            let masked = crate::util::mask_rtsp_creds(word);
            if let Some((base, _)) = masked.split_once('?') {
                out.push_str(base);
                out.push_str("?***");
            } else {
                out.push_str(&masked);
            }
        } else if [
            "token", "secret", "password", "api_key", "apikey", "webhook", "pass=",
        ]
        .iter()
        .any(|k| lower.contains(k))
        {
            if let Some((k, _)) = word.split_once('=') {
                out.push_str(k);
                out.push_str("=***");
            } else if let Some((k, _)) = word.split_once(':') {
                out.push_str(k);
                out.push_str(":***");
            } else {
                out.push_str("***");
            }
        } else {
            out.push_str(word);
        }
    }
    out
}

/// 将崩溃摘要以有界大小落盘至 `<logs_dir>/crash.log`（超过上限时保留后半段防止无限增长）。
pub(crate) fn write_crash_record(
    dir: &Path,
    thread_name: &str,
    loc: &str,
    msg: &str,
) -> io::Result<()> {
    let path = dir.join(CRASH_LOG_FILE);
    let existing_size = regular_file(&path)?.map_or(0, |meta| meta.len());
    let clean = redact_crash_text(msg);
    let len = clean.floor_char_boundary(CRASH_LINE_LIMIT.saturating_sub(160));
    let suffix = if len != clean.len() {
        " …（已截断）"
    } else {
        ""
    };
    let line = format!(
        "{} [PANIC] thread={thread_name} at={loc} msg={}{suffix}\n",
        crate::util::iso_now(),
        &clean[..len]
    );
    let wanted = line.len() as u64;
    if existing_size.saturating_add(wanted) > CRASH_LOG_LIMIT {
        let keep_bytes = (CRASH_LOG_LIMIT / 2).saturating_sub(wanted);
        let kept = if keep_bytes > 0 {
            read_file_tail(&path, keep_bytes).unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut file = fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&path)?;
        if !kept.is_empty() {
            file.write_all(&kept)?;
        }
        file.write_all(line.as_bytes())?;
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    file.write_all(line.as_bytes())
}

fn read_file_tail(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let meta = regular_file(path).ok()??;
    let size = meta.len();
    if size == 0 || max_bytes == 0 {
        return Some(Vec::new());
    }
    let mut file = fs::File::open(path).ok()?;
    let start = size.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = Vec::new();
    file.take(size - start).read_to_end(&mut buf).ok()?;
    if start > 0 {
        if let Some(pos) = buf.iter().position(|b| *b == b'\n') {
            buf.drain(..=pos);
        }
    }
    Some(buf)
}

/// 读取 `<data_dir>/logs/crash.log` 尾部最多 `max_bytes` 字节（脱敏诊断包使用，拒绝符号链接）。
pub(crate) fn read_crash_tail(data_dir: &Path, max_bytes: u64) -> Option<String> {
    let dir = data_dir.join("logs");
    if !ls_jobs::paths::safe_within(&dir, data_dir) {
        return None;
    }
    let bytes = read_file_tail(&dir.join(CRASH_LOG_FILE), max_bytes)?;
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// panic hook：崩溃现场写入当日主日志并有界落盘至 `logs/crash.log`（GUI 模式无控制台可看）。
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "<unknown>".into());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "panic".into());
        let thread_name = std::thread::current()
            .name()
            .unwrap_or("unnamed")
            .to_string();
        let clean_msg = redact_crash_text(&msg);
        append(
            "PANIC",
            &format!("thread={thread_name} at {loc}: {clean_msg}"),
        );
        if let Some(log) = LOGGER.get() {
            let _ = write_crash_record(&log.dir, &thread_name, &loc, &clean_msg);
        }
        default_hook(info);
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn today_local_format_is_yyyymmdd() {
        let s = today_local();
        assert_eq!(s.len(), 8);
        assert!(s.bytes().all(|b| b.is_ascii_digit()));
    }

    #[test]
    fn init_creates_dir_and_writes() {
        let dir = tempfile::tempdir().unwrap();
        let f = init(dir.path()).expect("init 成功");
        error("测试错误行");
        let content = std::fs::read_to_string(&f).unwrap();
        assert!(content.contains("[ERROR] 测试错误行"));
        assert!(!content.contains("[PANIC"));
    }

    #[test]
    fn rolls_logs_and_bounds_total_and_tail_without_touching_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let state = LogFiles {
            dir: dir.path().into(),
            usage: Mutex::new(None),
            per_file: 12,
            total: 24,
        };
        let dir = &state.dir;
        fs::write(dir.join("server-other.log"), b"not managed").unwrap();
        let mut usage = state.usage.lock().unwrap();
        for (day, line) in [
            ("20261204", b"older\n" as &[u8]),
            ("20261205", b"one!\n"),
            ("20261205", b"two!\n"),
            ("20261205", b"three\n"),
            ("20261205", b"four\n"),
            ("20261205", b"five\n"),
        ] {
            state.write_locked(&mut usage, day, line).unwrap();
        }
        assert_eq!(
            fs::read(dir.join("server-20261205.log")).unwrap(),
            b"five\n"
        );
        assert_eq!(
            fs::read(dir.join("server-20261205.1.log")).unwrap(),
            b"three\nfour\n"
        );
        assert!(!dir.join("server-20261204.log").exists());
        assert!(!dir.join("server-20261205.2.log").exists());
        assert_eq!(
            fs::read(dir.join("server-other.log")).unwrap(),
            b"not managed"
        );
        assert_eq!(tail(dir, 2, 64).1, ["four", "five"]);
        assert_eq!(tail(dir, 20, 12).1, ["four", "five"]);
        assert_eq!(tail(dir, 20, 64).1, ["three", "four", "five"]);
        println!("log total=16 bytes, active=5, previous=11, capped tail spans files");
        assert_eq!(*usage, Some(16));
    }

    #[test]
    fn crash_log_writes_redacted_bounded_record_and_reads_tail() {
        let dir = tempfile::tempdir().unwrap();
        let logs = dir.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        write_crash_record(
            &logs,
            "worker-1",
            "src/worker.rs:42",
            "connect failed rtsp://admin:superpass@10.0.0.8:554/stream token=secret_xyz",
        )
        .unwrap();
        let tail = read_crash_tail(dir.path(), 4096).expect("crash.log readable");
        assert!(tail.contains("[PANIC] thread=worker-1 at=src/worker.rs:42"));
        assert!(
            !tail.contains("superpass"),
            "RTSP password must be redacted"
        );
        assert!(!tail.contains("secret_xyz"), "token must be redacted");
    }
}
