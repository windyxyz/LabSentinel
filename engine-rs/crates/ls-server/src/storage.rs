use std::{
    collections::{BTreeMap, BTreeSet},
    fs, io,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use ls_jobs::disk_budget::{
    dir_size_bytes, quota_bytes, read_quota_bytes, CappedFile,
    WriteReservation as EvidenceReservation, QUOTA_MB_KEY,
};
use ls_store::Store;
use rusqlite::{Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{state::Shared, util::*};

const BATCH: usize = 500;
const POLICY: &str = "storage.retention";
const EVENT_RETENTION_DAYS: u16 = 30;
const VULKAN_CACHE_DIR: &str = "runtime-cache/vulkan";
pub(crate) const ORT_CACHE_DIR: &str = "ort-graph-cache";
const ORT_CACHE_VERSION_KEY: &str = "runtime.ort_cache_version";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, Ord, PartialEq, PartialOrd)]
#[serde(rename_all = "snake_case")]
enum Category {
    Logs,
    Cache,
    VulkanCache,
    OrtCache,
    Events,
    NormalChecks,
    Dataset,
    Backups,
}

impl Category {
    const ALL: [Self; 8] = [
        Self::Logs,
        Self::Cache,
        Self::VulkanCache,
        Self::OrtCache,
        Self::Events,
        Self::NormalChecks,
        Self::Dataset,
        Self::Backups,
    ];
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Selection {
    category: Category,
    days: u16,
}

impl Selection {
    fn valid(self) -> bool {
        (1..=3650).contains(&self.days)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Confirm {
    selection: Selection,
    preview: String,
}

pub(crate) struct StorageRuntime {
    mutation: Mutex<()>,
    archive_slots: Arc<tokio::sync::Semaphore>,
}

impl Default for StorageRuntime {
    fn default() -> Self {
        Self {
            mutation: Mutex::default(),
            archive_slots: Arc::new(tokio::sync::Semaphore::new(2)),
        }
    }
}

pub(crate) fn reserve_evidence(
    st: &Shared,
    path: &Path,
    bytes: RangeInclusive<u64>,
) -> Result<EvidenceReservation, &'static str> {
    let root = Path::new(&st.data_dir);
    let parent = path.parent().ok_or("write_failed")?;
    fs::create_dir_all(parent).map_err(|_| "write_failed")?;
    if !ls_jobs::paths::safe_within(parent, root) {
        return Err("write_failed");
    }
    let limit = st
        .pool
        .with_read(|store| read_quota_bytes(store.conn()))
        .map_err(|error| {
            if ls_store::pool::is_read_pool_busy(&error) {
                "read_pool_busy"
            } else {
                "storage_budget_unavailable"
            }
        })?;
    st.jobs
        .write_budget()
        .reserve(root, limit, bytes, ls_jobs::paths::disk_free_bytes)
}

pub(crate) fn write_evidence_jpeg(
    st: &Shared,
    path: &Path,
    bytes: &[u8],
) -> Result<(), &'static str> {
    use std::io::Write;
    let size = bytes.len() as u64;
    let reservation = reserve_evidence(st, path, size..=size)?;
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().ok_or("write_failed")?)
        .map_err(|_| "write_failed")?;
    temp.write_all(bytes).map_err(|_| "write_failed")?;
    temp.persist(path).map_err(|_| "write_failed")?;
    reservation.commit(size);
    Ok(())
}

/// Shared disk-backed ZIP staging. Seek may rewrite ZIP headers; it cannot
/// increase the file beyond its reservation. A download retains the lease
/// until the response body ends or is dropped.
pub(crate) struct StagedArchive {
    file: CappedFile,
    reservation: EvidenceReservation,
    slot: tokio::sync::OwnedSemaphorePermit,
    ceiling: u64,
    quota_denial_recorded: bool,
}

pub(crate) struct ArchiveAdmission(tokio::sync::OwnedSemaphorePermit);

impl ArchiveAdmission {
    pub(crate) fn stage(self, st: &Shared, ceiling: u64) -> io::Result<StagedArchive> {
        let place = Path::new(&st.data_dir)
            .join("export-scratch")
            .join("staging");
        let reservation = reserve_evidence(st, &place, 4096..=ceiling).map_err(|reason| {
            let kind = match reason {
                "storage_quota" | "storage_space" => io::ErrorKind::StorageFull,
                "storage_busy" => io::ErrorKind::WouldBlock,
                _ => io::ErrorKind::Other,
            };
            io::Error::new(kind, reason)
        })?;
        let file = CappedFile::new(
            tempfile::tempfile_in(place.parent().ok_or(io::ErrorKind::InvalidInput)?)?,
            reservation.maximum(),
        );
        Ok(StagedArchive {
            file,
            reservation,
            slot: self.0,
            ceiling,
            quota_denial_recorded: false,
        })
    }
}

impl StagedArchive {
    pub(crate) fn admit(st: &Shared) -> io::Result<ArchiveAdmission> {
        st.storage
            .archive_slots
            .clone()
            .try_acquire_owned()
            .map(ArchiveAdmission)
            .map_err(|_| io::ErrorKind::WouldBlock.into())
    }

    pub(crate) fn new(st: &Shared, ceiling: u64) -> io::Result<Self> {
        Self::admit(st)?.stage(st, ceiling)
    }

    pub(crate) fn into_download(self, filename: &str) -> io::Result<Response> {
        use futures_util::stream;
        use std::io::Seek;
        use tokio::io::AsyncReadExt;
        let Self {
            file,
            mut reservation,
            slot,
            ..
        } = self;
        let mut file = file.into_file();
        let size = file.metadata()?.len();
        file.rewind()?;
        reservation.trim(size);
        let chunks = stream::try_unfold(
            (tokio::fs::File::from_std(file), reservation, slot, size),
            |(mut file, reservation, slot, remaining)| async move {
                if remaining == 0 {
                    return Ok::<_, io::Error>(None);
                }
                let mut bytes = vec![0; remaining.min(64 * 1024) as usize];
                file.read_exact(&mut bytes).await?;
                let left = remaining - bytes.len() as u64;
                Ok(Some((
                    axum::body::Bytes::from(bytes),
                    (file, reservation, slot, left),
                )))
            },
        );
        use axum::http::header;
        Ok((
            [
                (header::CONTENT_TYPE, "application/zip".into()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename=\"{filename}\""),
                ),
                (header::CONTENT_LENGTH, size.to_string()),
                (header::CACHE_CONTROL, "no-store".into()),
            ],
            axum::body::Body::from_stream(chunks),
        )
            .into_response())
    }
}

impl io::Write for StagedArchive {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf).map_err(|error| {
            if error.kind() == io::ErrorKind::FileTooLarge
                && self.reservation.maximum() < self.ceiling
            {
                if !self.quota_denial_recorded {
                    self.reservation.note_denial("storage_quota");
                    self.quota_denial_recorded = true;
                }
                io::ErrorKind::StorageFull.into()
            } else {
                error
            }
        })
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

impl io::Seek for StagedArchive {
    fn seek(&mut self, from: io::SeekFrom) -> io::Result<u64> {
        self.file.seek(from)
    }
}

pub(crate) fn archive_write_error(error: &(dyn std::error::Error + 'static)) -> Response {
    let mut cause = Some(error);
    while let Some(error) = cause {
        if error
            .downcast_ref::<rusqlite::Error>()
            .is_some_and(ls_store::pool::is_read_pool_busy)
        {
            return read_pool_busy_response();
        }
        let io_error = error.downcast_ref::<io::Error>().or_else(|| {
            match error.downcast_ref::<zip::result::ZipError>() {
                Some(zip::result::ZipError::Io(error)) => Some(error),
                _ => None,
            }
        });
        if let Some(error) = io_error {
            if error.kind() == io::ErrorKind::Other
                && error
                    .get_ref()
                    .is_some_and(|source| source.to_string() == "read_pool_busy")
            {
                return read_pool_busy_response();
            }
            match error.kind() {
                io::ErrorKind::WouldBlock => {
                    return detail_err(StatusCode::TOO_MANY_REQUESTS, "正在导出，请稍后再试")
                }
                io::ErrorKind::StorageFull => {
                    return detail_err(
                        StatusCode::INSUFFICIENT_STORAGE,
                        "空间不足，未生成导出包。请缩小范围或清理缓存",
                    )
                }
                io::ErrorKind::FileTooLarge => {
                    return detail_err(
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "导出包超过单次上限，请缩小范围",
                    )
                }
                _ => {}
            }
        }
        cause = error.source();
    }
    server_err()
}

#[derive(Clone, Serialize)]
struct FileItem {
    path: PathBuf,
    bytes: u64,
    modified: SystemTime,
}

#[derive(Default, Serialize)]
struct Plan {
    events: Vec<i64>,
    checks: Vec<i64>,
    samples: Vec<i64>,
    files: Vec<FileItem>,
    #[serde(skip)]
    window: CleanupWindow,
    #[serde(skip)]
    rows: Vec<CandidateRow>,
    #[serde(skip)]
    retained: BTreeSet<String>,
}

type CandidateRow = (i64, Option<String>, Option<String>);

#[derive(Default)]
struct CleanupWindow {
    cutoff: String,
    expiry: String,
    automatic: bool,
}

impl Plan {
    fn records(&self) -> usize {
        self.events.len() + self.checks.len() + self.samples.len()
    }

    fn preview(&self, choice: Selection) -> String {
        sha256_hex(&serde_json::to_vec(&(choice, self)).expect("serializable storage preview"))
    }
}

fn file_item(root: &Path, path: &Path, dirs: &[&str]) -> Option<FileItem> {
    let path = root.join(path);
    let file = fs::symlink_metadata(&path).ok()?;
    if !file.is_file() {
        return None;
    }
    let real = path.canonicalize().ok()?;
    let parent = real.parent()?;
    if !dirs.iter().any(|dir| root.join(dir) == parent) {
        return None;
    }
    Some(FileItem {
        path: real,
        bytes: file.len(),
        modified: file.modified().ok()?,
    })
}

fn directory_files(root: &Path, dir: &str, name_ok: impl Fn(&str) -> bool) -> Vec<FileItem> {
    fs::read_dir(root.join(dir))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name().to_str().is_some_and(&name_ok))
        .filter_map(|entry| file_item(root, &entry.path(), &[dir]))
        .collect()
}

fn vulkan_cache_files(root: &Path) -> Vec<FileItem> {
    directory_files(
        root,
        VULKAN_CACHE_DIR,
        ls_infer::is_vulkan_pipeline_cache_name,
    )
}

fn ort_cache_files(root: &Path) -> Vec<FileItem> {
    directory_files(root, ORT_CACHE_DIR, ls_infer::is_ort_graph_cache_name)
}

/// LS-012：版本升级时自动清空旧版受管 ORT 优化图缓存（杜绝跨版本缓存堆积），并回写当前版本标记。
pub(crate) fn prepare_ort_cache_for_version(
    store: &Store,
    root: &Path,
    current_version: &str,
) -> usize {
    let dir = root.join(ORT_CACHE_DIR);
    let _ = fs::create_dir_all(&dir);
    if !ls_jobs::paths::safe_within(&dir, root) {
        return 0;
    }
    let prev = store
        .setting_get(ORT_CACHE_VERSION_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut removed = 0usize;
    if prev != current_version {
        if let Ok(canon_root) = root.canonicalize() {
            for item in ort_cache_files(&canon_root) {
                if remove_unchanged_file(&item) {
                    removed += 1;
                }
            }
        }
        let _ = store.setting_set(ORT_CACHE_VERSION_KEY, current_version);
    }
    removed
}

fn plan(
    store: &Store,
    root: &Path,
    selection: Selection,
    automatic: bool,
) -> rusqlite::Result<Plan> {
    let conn = store.conn();
    let window = CleanupWindow {
        cutoff: ls_core::time::local_days_ago_iso(i64::from(selection.days)),
        expiry: ls_core::time::local_days_ago_iso(i64::from(EVENT_RETENTION_DAYS)),
        automatic,
    };
    let mut plan = Plan {
        rows: candidate_rows(conn, selection.category, &window)?,
        window,
        ..Default::default()
    };
    let mut files = BTreeMap::new();
    let mut add_file = |path: &Path, dirs: &[&str]| {
        if let Some(file) = file_item(root, path, dirs) {
            files.insert(file.path.clone(), file);
        }
    };
    match selection.category {
        Category::Events => {
            for (id, snapshot, video) in &plan.rows {
                plan.events.push(*id);
                for path in [snapshot.as_deref(), video.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    add_file(Path::new(path), &["snapshots", "videos"]);
                }
                add_file(Path::new(&format!("thumbs/ev_{id}.jpg")), &["thumbs"]);
            }
        }
        Category::NormalChecks => {
            for (id, snapshot, _) in &plan.rows {
                plan.checks.push(*id);
                if let Some(snapshot) = snapshot {
                    add_file(Path::new(snapshot), &["snapshots"]);
                }
                add_file(Path::new(&format!("thumbs/img_{id}.jpg")), &["thumbs"]);
            }
        }
        Category::Dataset => {
            for (id, path, _) in &plan.rows {
                plan.samples.push(*id);
                if let Some(path) = path {
                    add_file(Path::new(path), &["dataset_pool"]);
                }
            }
        }
        category => {
            let today_log = format!("server-{}.log", ls_core::time::local_today_compact());
            let mut candidates = match category {
                Category::Logs => directory_files(root, "logs", |name| {
                    name != today_log && crate::logger::managed_name(name).is_some()
                }),
                Category::Cache => directory_files(root, "thumbs", |name| {
                    (name.starts_with("ev_") || name.starts_with("img_")) && name.ends_with(".jpg")
                }),
                Category::VulkanCache => vulkan_cache_files(root),
                Category::OrtCache => ort_cache_files(root),
                Category::Backups => directory_files(root, "backups", |name| {
                    name.starts_with("auto-") && name.ends_with(".zip")
                }),
                _ => unreachable!(),
            };
            candidates.sort_by(|a, b| (b.modified, &b.path).cmp(&(a.modified, &a.path)));
            if category == Category::Backups && !candidates.is_empty() {
                candidates.remove(0);
            }
            let age = Duration::from_secs(u64::from(selection.days) * 86_400);
            let now = SystemTime::now();
            for file in candidates
                .into_iter()
                .rev()
                .filter(|file| {
                    now.duration_since(file.modified)
                        .is_ok_and(|elapsed| elapsed >= age)
                })
                .take(BATCH)
            {
                files.insert(file.path.clone(), file);
            }
        }
    }
    if !files.is_empty() && plan.records() != 0 {
        plan.retained = retained_references(conn, &plan)?;
        for path in &plan.retained {
            if let Ok(real) = root.join(path).canonicalize() {
                files.remove(&real);
            }
        }
    }
    plan.files = files.into_values().collect();
    Ok(plan)
}

fn candidate_rows(
    conn: &rusqlite::Connection,
    category: Category,
    window: &CleanupWindow,
) -> rusqlite::Result<Vec<CandidateRow>> {
    let batch = BATCH as i64;
    let (sql, params) = match category {
        Category::Events => (
            "SELECT id,snapshot,video FROM events WHERE ts < ?1
             AND (status IN ('acked','false_positive','ignored') OR (?3 AND ts < ?4))
             AND (NOT ?3 OR level < 2 OR ts < ?4)
             AND NOT EXISTS(SELECT 1 FROM violation_episodes ep WHERE ep.id=events.episode_id AND ep.closed_ts IS NULL)
             AND NOT EXISTS(SELECT 1 FROM alert_deliveries d WHERE d.event_id=events.id AND
                 (COALESCE(d.status,'pending') IN ('pending','retry','sending')
                  OR (NOT ?3 AND d.status IN ('failed','unconfirmed'))))
             AND NOT EXISTS(SELECT 1 FROM alert_outbox o WHERE o.event_id=events.id AND o.status IN ('pending','awaiting_review'))
             ORDER BY id LIMIT ?2",
            vec![
                &window.cutoff as &dyn rusqlite::ToSql,
                &batch,
                &window.automatic,
                &window.expiry,
            ],
        ),
        Category::NormalChecks => (
            "SELECT id,snapshot,path FROM folder_images WHERE processed_ts < ?1
             AND COALESCE(violation,0)=0 AND error IS NULL AND
             (snapshot IS NOT NULL OR event_id IS NOT NULL) ORDER BY id LIMIT ?2",
            vec![&window.cutoff as &dyn rusqlite::ToSql, &batch],
        ),
        Category::Dataset => (
            "SELECT id,image_path,NULL FROM dataset_samples WHERE updated_at < ?1 ORDER BY id LIMIT ?2",
            vec![&window.cutoff as &dyn rusqlite::ToSql, &batch],
        ),
        _ => return Ok(Vec::new()),
    };
    conn.prepare(sql)?
        .query_map(params.as_slice(), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect()
}

fn retained_references(
    conn: &rusqlite::Connection,
    plan: &Plan,
) -> rusqlite::Result<BTreeSet<String>> {
    let ids = |ids: &[i64]| json!(ids).to_string();
    let sql = "SELECT snapshot FROM events WHERE id NOT IN (SELECT value FROM json_each(?1))
               UNION SELECT video FROM events WHERE id NOT IN (SELECT value FROM json_each(?1))
               UNION SELECT snapshot FROM folder_images WHERE id NOT IN (SELECT value FROM json_each(?2))
               UNION SELECT path FROM folder_images
               UNION SELECT image_path FROM dataset_samples WHERE id NOT IN (SELECT value FROM json_each(?3))
               UNION SELECT path FROM suppression_images";
    let mut stmt = conn.prepare(sql)?;
    let mut paths = BTreeSet::new();
    for path in stmt.query_map(
        rusqlite::params![ids(&plan.events), ids(&plan.checks), ids(&plan.samples)],
        |row| row.get::<_, Option<String>>(0),
    )? {
        if let Some(path) = path? {
            paths.insert(path);
        }
    }
    Ok(paths)
}

fn revalidate(tx: &Transaction<'_>, choice: Selection, plan: &Plan) -> rusqlite::Result<bool> {
    if candidate_rows(tx, choice.category, &plan.window)? != plan.rows {
        return Ok(false);
    }
    // A newly referenced path might be an alias. Abort instead of doing filesystem
    // canonicalization or guessing which file it names under the write transaction.
    Ok(plan.records() == 0
        || plan.files.is_empty()
        || retained_references(tx, plan)?.is_subset(&plan.retained))
}

fn row_cleanup(tx: &Transaction<'_>, plan: &Plan) -> rusqlite::Result<()> {
    for id in &plan.events {
        tx.execute(
            "UPDATE folder_images SET event_id=NULL WHERE event_id=?",
            [id],
        )?;
        tx.execute("DELETE FROM events WHERE id=?", [id])?;
    }
    for id in &plan.checks {
        tx.execute(
            "UPDATE folder_images SET snapshot=NULL,event_id=NULL WHERE id=?",
            [id],
        )?;
    }
    for id in &plan.samples {
        tx.execute("DELETE FROM dataset_samples WHERE id=?", [id])?;
    }
    Ok(())
}

#[derive(Default, Serialize)]
struct Cleanup {
    records: usize,
    files: usize,
    skipped_files: usize,
    freed_bytes: u64,
}

fn execute(
    st: &Shared,
    root: &Path,
    choice: Selection,
    preview: Option<&str>,
) -> Result<Option<Cleanup>, String> {
    let store = Store::open(&st.db_path).map_err(|e| e.to_string())?;
    let plan = plan(&store, root, choice, preview.is_none()).map_err(|e| e.to_string())?;
    if preview.is_some_and(|token| token != plan.preview(choice)) {
        return Ok(None);
    }
    if plan.records() != 0 {
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        if !revalidate(&tx, choice, &plan).map_err(|e| e.to_string())? {
            return Ok(None);
        }
        row_cleanup(&tx, &plan).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
    }
    let mut result = Cleanup {
        records: plan.records(),
        ..Default::default()
    };
    for file in plan.files {
        if remove_unchanged_file(&file) {
            result.files += 1;
            result.freed_bytes += file.bytes;
        } else {
            result.skipped_files += 1;
        }
    }
    Ok(Some(result))
}

async fn block(
    st: Shared,
    action: impl FnOnce(Shared, PathBuf) -> Response + Send + 'static,
) -> Response {
    tokio::task::spawn_blocking(move || {
        let Ok(root) = Path::new(&st.data_dir).canonicalize() else {
            return server_err();
        };
        action(st, root)
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) async fn usage(State(st): State<Shared>) -> Response {
    block(st, |st, root| {
        let directories = ["logs", "thumbs", "snapshots", "videos", "dataset_pool", "annotation_pool", "backups"];
        let group = |id: &str, files: Vec<FileItem>| {
            json!({"id": id, "files": files.len(), "bytes": files.iter().map(|file| file.bytes).sum::<u64>()})
        };
        let mut groups: Vec<_> = directories.iter().map(|&dir| {
            group(dir, directory_files(&root, dir, |_| true))
        }).collect();
        groups.push(group("vulkan_cache", vulkan_cache_files(&root)));
        groups.push(group("ort_cache", ort_cache_files(&root)));
        let db_bytes: Vec<_> = [st.db_path.clone(), format!("{}-wal", st.db_path)]
            .iter().filter_map(|path| fs::metadata(path).ok().map(|meta| meta.len())).collect();
        groups.push(json!({"id": "database", "files": db_bytes.len(), "bytes": db_bytes.iter().sum::<u64>()}));
        let free_gb = ls_jobs::paths::disk_free_gb(&root);
        let used_bytes = dir_size_bytes(&root);
        let budget = st.jobs.write_budget().stats();
        with_store(&st, |store| {
            let max_total_mb = quota_bytes(store) / (1024 * 1024);
            Ok(Json(json!({
                "free_bytes": free_gb.is_finite().then_some((free_gb * 1e9) as u64),
                "total_bytes": ls_jobs::paths::disk_total_gb(&root).map(|gb| (gb * 1e9) as u64),
                "used_bytes": used_bytes,
                "max_total_mb": max_total_mb,
                "evidence_writes_denied": budget.denied,
                "last_evidence_denial": budget.last_denial,
                "groups": groups, "policy": policy(store), "database_reusable_bytes": database_reusable_bytes(store)?,
            })))
        })
    }).await
}

fn database_reusable_bytes(store: &Store) -> rusqlite::Result<u64> {
    let get = |pragma| {
        store
            .conn()
            .pragma_query_value(None, pragma, |row| row.get::<_, i64>(0))
    };
    Ok(get("freelist_count")?
        .max(0)
        .saturating_mul(get("page_size")?.max(0)) as u64)
}

fn compact_space_available(
    store: &Store,
    db: &Path,
    size: u64,
    free_bytes: impl Fn(&Path) -> io::Result<u64>,
) -> io::Result<bool> {
    let db_dir = db
        .parent()
        .ok_or(io::ErrorKind::InvalidInput)?
        .canonicalize()?;
    let temp = store.sqlite_temporary_dir()?.canonicalize()?;
    // Two files can grow on the same volume even when the directories differ.
    // Check the combined bound at both locations, without assuming they are on
    // separate volumes or relaxing the normal media-write quota.
    let needed = size
        .saturating_mul(2)
        .saturating_add(ls_jobs::disk_budget::DATABASE_HEADROOM);
    Ok(free_bytes(&db_dir)? >= needed && (temp == db_dir || free_bytes(&temp)? >= needed))
}

pub(crate) async fn compact(State(st): State<Shared>) -> Response {
    block(st, |st, _root| {
        let Ok(_guard) = st.storage.mutation.try_lock() else {
            return detail_err(StatusCode::CONFLICT, "另一次清理正在运行");
        };
        if !st.workers.is_idle() {
            return detail_err(StatusCode::CONFLICT, "请停止检测任务后再整理数据库");
        }
        let Some(_reclaim) = st.jobs.write_budget().try_begin_reclaim() else {
            return detail_err(
                StatusCode::CONFLICT,
                "证据或导出仍在占用磁盘，请等待写入或下载结束后重试",
            );
        };
        with_store(&st, |store| {
            if database_reusable_bytes(store)? == 0 {
                return Ok(Json(json!({"reclaimed_bytes": 0})).into_response());
            }
            let Some(path) = store.conn().path().filter(|path| !path.is_empty()) else {
                return Ok(detail_err(StatusCode::CONFLICT, "没有可整理的数据库文件"));
            };
            let db = Path::new(path);
            let size = || -> io::Result<u64> {
                let main = fs::metadata(db)?.len();
                let wal = fs::metadata(format!("{path}-wal"))
                    .map(|m| m.len())
                    .or_else(|error| {
                        if error.kind() == io::ErrorKind::NotFound {
                            Ok(0)
                        } else {
                            Err(error)
                        }
                    })?;
                Ok(main.saturating_add(wal))
            };
            let Ok(before) = size() else {
                return Ok(detail_err(
                    StatusCode::CONFLICT,
                    "无法读取数据库文件大小，未开始整理",
                ));
            };
            match compact_space_available(store, db, before, ls_jobs::paths::disk_free_bytes) {
                Ok(true) => {}
                Ok(false) => return Ok(detail_err(
                    StatusCode::CONFLICT,
                    "数据库盘或 SQLite 临时文件盘空间不足，整理需预留约两倍数据库大小及基础余量",
                )),
                Err(_) => {
                    return Ok(detail_err(
                        StatusCode::CONFLICT,
                        "无法确认数据库盘或 SQLite 临时文件盘的空间，未开始整理",
                    ))
                }
            }
            store.conn().execute_batch("VACUUM;")?;
            store.checkpoint_wal()?;
            Ok(
                Json(json!({"reclaimed_bytes": before.saturating_sub(size().unwrap_or(before))}))
                    .into_response(),
            )
        })
    })
    .await
}

pub(crate) async fn preview(State(st): State<Shared>, Json(choice): Json<Selection>) -> Response {
    if !choice.valid() {
        return detail_err(StatusCode::BAD_REQUEST, "保留天数须为 1 至 3650");
    }
    block(st, move |st, root| with_read_store(&st, |store| {
        let plan = plan(store, &root, choice, false)?;
        Ok(Json(json!({
            "preview": plan.preview(choice), "records": plan.records(), "files": plan.files.len(),
            "bytes": plan.files.iter().map(|file| file.bytes).sum::<u64>(),
        })))
    })).await
}

pub(crate) async fn cleanup(State(st): State<Shared>, Json(request): Json<Confirm>) -> Response {
    if !request.selection.valid() || request.preview.len() != 64 {
        return detail_err(StatusCode::BAD_REQUEST, "请先预览清理范围");
    }
    block(st, move |st, root| {
        let Ok(_guard) = st.storage.mutation.try_lock() else {
            return detail_err(StatusCode::CONFLICT, "另一次清理正在运行");
        };
        match execute(&st, &root, request.selection, Some(&request.preview)) {
            Ok(Some(result)) => {
                st.jobs.write_budget().invalidate_measurement();
                Json(result).into_response()
            }
            Ok(None) => detail_err(StatusCode::CONFLICT, "清理范围已变化，请重新预览"),
            Err(error) => {
                crate::logger::error(&format!("[storage] {error}"));
                server_err()
            }
        }
    })
    .await
}

fn policy(store: &Store) -> Vec<Selection> {
    store
        .setting_get(POLICY)
        .ok()
        .flatten()
        .and_then(|json| serde_json::from_str(&json).ok())
        .unwrap_or_default()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoragePolicyPatch {
    #[serde(default, deserialize_with = "present_setting")]
    policy: Option<Vec<Selection>>,
    #[serde(default, deserialize_with = "present_setting")]
    max_total_mb: Option<u64>,
}

// Omitted keys mean “unchanged”; an explicit null is not a setting.
fn present_setting<'de, D, T>(input: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(input).map(Some)
}

pub(crate) async fn set_policy(
    State(st): State<Shared>,
    Json(body): Json<serde_json::Value>,
) -> Response {
    let patch = match serde_json::from_value::<StoragePolicyPatch>(body) {
        Ok(patch) => patch,
        Err(error) => {
            return detail_err(
                StatusCode::BAD_REQUEST,
                &format!("存储配置格式无效：{error}"),
            );
        }
    };
    if patch.policy.is_none() && patch.max_total_mb.is_none() {
        return detail_err(StatusCode::BAD_REQUEST, "请提供清理规则或存储配额");
    }
    if patch
        .max_total_mb
        .is_some_and(|mb| !(256..=512 * 1024).contains(&mb))
    {
        return detail_err(
            StatusCode::BAD_REQUEST,
            "总存储上限须在 256 MiB 至 524288 MiB 之间",
        );
    }
    if let Some(ref rules) = patch.policy {
        let categories = rules
            .iter()
            .map(|rule| rule.category)
            .collect::<BTreeSet<_>>();
        if rules.len() > Category::ALL.len()
            || categories.len() != rules.len()
            || !rules.iter().all(|rule| rule.valid())
        {
            return detail_err(StatusCode::BAD_REQUEST, "每个类别只允许一项有效的保留策略");
        }
    }
    let rules_value = patch.policy.map(|rules| json!(rules).to_string());
    let quota_value = patch.max_total_mb.map(|mb| mb.to_string());
    let updates: Vec<_> = [
        (POLICY, rules_value.as_deref()),
        (QUOTA_MB_KEY, quota_value.as_deref()),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key, value)))
    .collect();
    let Ok(_guard) = st.storage.mutation.try_lock() else {
        return detail_err(StatusCode::CONFLICT, "清理正在运行，结束后可修改自动规则");
    };
    with_store(&st, |store| {
        store.settings_set(&updates)?;
        Ok(Json(json!({
            "policy": policy(store),
            "max_total_mb": quota_bytes(store) / (1024 * 1024),
        })))
    })
}

fn remove_unchanged_file(file: &FileItem) -> bool {
    fs::symlink_metadata(&file.path).is_ok_and(|meta| {
        meta.is_file()
            && meta.len() == file.bytes
            && meta.modified().ok() == Some(file.modified)
            && file.path.canonicalize().ok() == Some(file.path.clone())
    }) && fs::remove_file(&file.path).is_ok()
}

/// 仅由后台维护调用：清理旧临时文件、未登记的中断录像和无引用截图。
fn prune_tmp_and_orphans(store: &Store, root: &Path) -> usize {
    let mut removed = 0usize;
    let now = SystemTime::now();
    let mut interrupted_videos = BTreeMap::new();
    let mut interrupted = store.conn().prepare(
        "SELECT EXISTS(SELECT 1 FROM recording_segments r JOIN events e ON e.id=r.event_id
         WHERE r.event_id=? AND r.state='unavailable' AND r.reason='interrupted' AND e.video IS NULL)",
    ).ok();
    for sub in ["snapshots", "videos", "backups", "logs", ORT_CACHE_DIR] {
        let dir = root.join(sub);
        if !ls_jobs::paths::safe_within(&dir, root) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let is_tmp = p.extension().is_some_and(|e| e == "tmp");
            let is_recording_part = sub == "videos"
                && p.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(is_own_recording_part);
            let event = (sub == "videos" && interrupted_videos.len() < BATCH)
                .then(|| p.file_name()?.to_str().and_then(recording_event_id))
                .flatten();
            if !is_tmp && !is_recording_part && event.is_none() {
                continue;
            }
            let stale = fs::symlink_metadata(&p)
                .ok()
                .filter(|metadata| metadata.is_file())
                .and_then(|metadata| metadata.modified().ok())
                .and_then(|modified| now.duration_since(modified).ok())
                .is_some_and(|age| age > Duration::from_secs(3600));
            if !stale {
                continue;
            }
            if is_tmp || is_recording_part {
                if fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            } else if let (Some(event), Some(stmt)) = (event, interrupted.as_mut()) {
                if stmt
                    .query_row([event], |row| row.get::<_, bool>(0))
                    .unwrap_or(false)
                {
                    if let Some(item) = file_item(root, &p, &["videos"]) {
                        if now
                            .duration_since(item.modified)
                            .is_ok_and(|age| age > Duration::from_secs(3600))
                        {
                            interrupted_videos.insert(item.path.clone(), item);
                        }
                    }
                }
            }
        }
    }
    // A crash can happen after rename, before the event links the finished file.
    // Reuse the same reference rules as manual deletion, including path aliases.
    if !interrupted_videos.is_empty() {
        if let Ok(paths) = retained_references(store.conn(), &Plan::default()) {
            for path in paths {
                if let Ok(real) = root.join(path).canonicalize() {
                    interrupted_videos.remove(&real);
                }
            }
            removed += interrupted_videos
                .values()
                .filter(|item| remove_unchanged_file(item))
                .count();
        }
    }
    // 清理 snapshots 目录内超过 1 小时且数据库未引用的孤儿图（避免刚落盘的并发误删）
    let snap_dir = root.join("snapshots");
    if !ls_jobs::paths::safe_within(&snap_dir, root) {
        return removed;
    }
    if let Ok(entries) = fs::read_dir(&snap_dir) {
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for sql in [
            "SELECT snapshot FROM events WHERE snapshot IS NOT NULL",
            "SELECT path FROM suppression_images WHERE path IS NOT NULL",
            "SELECT snapshot FROM folder_images WHERE snapshot IS NOT NULL",
            "SELECT path FROM folder_images",
            "SELECT image_path FROM dataset_samples",
        ] {
            let Ok(mut st) = store.conn().prepare(sql) else {
                return removed;
            };
            let Ok(rows) = st.query_map([], |r| r.get::<_, Option<String>>(0)) else {
                return removed;
            };
            for row in rows {
                let Ok(path) = row else { return removed };
                if let Some(name) = path
                    .as_deref()
                    .and_then(|s| Path::new(s).file_name())
                    .and_then(|n| n.to_str())
                {
                    referenced.insert(name.to_string());
                }
            }
        }
        let now = SystemTime::now();
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let age_ok = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|m| now.duration_since(m).ok())
                .is_some_and(|d| d > Duration::from_secs(3600));
            if !age_ok {
                continue;
            }
            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                if !referenced.contains(name) && fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    removed
}

fn recording_event_id(name: &str) -> Option<i64> {
    let digits = name.strip_prefix("ev_")?.strip_suffix(".mp4")?;
    if digits.is_empty()
        || digits.starts_with('0')
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    digits.parse().ok()
}

fn is_own_recording_part(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".part") else {
        return false;
    };
    if let Some(suffix) = stem.strip_prefix("ev-encoding-") {
        return !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_alphanumeric());
    }
    let Some((event, writer)) = stem
        .strip_prefix("ev_")
        .and_then(|stem| stem.split_once(".mp4."))
    else {
        return false;
    };
    let Some((pid, sequence)) = writer.split_once('-') else {
        return false;
    };
    [event, pid, sequence]
        .into_iter()
        .all(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
}

/// 周期水位检查：只加速清除非关键文件，不绕过事件的到期规则。
fn enforce_quota(state: &Shared, store: &Store, root: &Path) {
    let limit = quota_bytes(store);
    let mut used = dir_size_bytes(root);
    if used <= limit {
        return;
    }
    let steps = [
        Selection {
            category: Category::Logs,
            days: 3,
        },
        Selection {
            category: Category::Cache,
            days: 1,
        },
        Selection {
            category: Category::OrtCache,
            days: 1,
        },
        Selection {
            category: Category::NormalChecks,
            days: 3,
        },
        Selection {
            category: Category::NormalChecks,
            days: 1,
        },
        Selection {
            category: Category::Backups,
            days: 7,
        },
    ];
    for step in steps {
        if used <= limit {
            break;
        }
        if let Ok(Some(result)) = execute(state, root, step, None) {
            used = used.saturating_sub(result.freed_bytes);
        }
    }
    if used > limit {
        crate::logger::info(&format!(
            "[storage] 清理后估算占用 {used} B，仍高于水位 {limit} B；未提前删除重要事件"
        ));
    }
}

fn automatic_policy(mut rules: Vec<Selection>) -> Vec<Selection> {
    if rules.is_empty() {
        rules.extend([
            Selection {
                category: Category::Logs,
                days: 7,
            },
            Selection {
                category: Category::NormalChecks,
                days: 3,
            },
        ]);
    }
    if let Some(events) = rules
        .iter_mut()
        .find(|rule| rule.category == Category::Events)
    {
        events.days = events.days.min(EVENT_RETENTION_DAYS);
    } else {
        rules.push(Selection {
            category: Category::Events,
            days: EVENT_RETENTION_DAYS,
        });
    }
    rules
}

pub(crate) fn start(st: Shared) {
    tokio::spawn(async move {
        // 启动 30 秒后先跑一次孤儿/临时文件与配额巡检，之后每 30 分钟巡检一次
        let mut first = true;
        loop {
            tokio::time::sleep(Duration::from_secs(if first { 30 } else { 1800 })).await;
            first = false;
            let state = st.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let Ok(_guard) = state.storage.mutation.try_lock() else {
                    return;
                };
                let Ok(root) = Path::new(&state.data_dir).canonicalize() else {
                    return;
                };
                let Ok(store) = Store::open(&state.db_path) else {
                    return;
                };
                let orphans = prune_tmp_and_orphans(&store, &root);
                if orphans > 0 {
                    crate::logger::info(&format!("[storage] 清理残留/孤儿文件 {orphans} 个"));
                }
                for choice in automatic_policy(policy(&store))
                    .into_iter()
                    .filter(|choice| choice.valid())
                {
                    match execute(&state, &root, choice, None) {
                        Ok(Some(result))
                            if result.records + result.files + result.skipped_files > 0 =>
                        {
                            crate::logger::info(&format!(
                                "[storage] {:?}: {}",
                                choice.category,
                                json!(result)
                            ))
                        }
                        Err(error) => crate::logger::error(&format!("[storage] {error}")),
                        _ => {}
                    }
                }
                // 同步清理超期人脸匹配（合并原独立 15m 后台任务）
                let _ = store.prune_face_matches();
                enforce_quota(&state, &store, &root);
                let _ = store.checkpoint_wal();
                state.jobs.write_budget().invalidate_measurement();
            })
            .await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::helpers::{req_hdr, test_state_cfg_dir};
    use http_body_util::BodyExt;
    use ls_jobs::disk_budget::{DiskBudget, DATABASE_HEADROOM};
    use serde_json::Value;

    #[tokio::test]
    async fn compact_defers_while_an_export_holds_disk_space() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("compact.db");
        let files = dir.path().join("data");
        fs::create_dir(&files).unwrap();
        crate::tests::helpers::seed_schema(&db);
        let db = db.to_str().unwrap();
        let store = Store::open(db).unwrap();
        store
            .conn()
            .execute_batch(
                "CREATE TABLE compact_fixture(id INTEGER PRIMARY KEY, value BLOB);
             INSERT INTO compact_fixture VALUES(1, zeroblob(480000)), (2, X'AC');
             DELETE FROM compact_fixture WHERE id = 1;",
            )
            .unwrap();
        store.checkpoint_wal().unwrap();
        let size = || {
            fs::metadata(db).unwrap().len()
                + fs::metadata(format!("{db}-wal")).map_or(0, |meta| meta.len())
        };
        let reusable = database_reusable_bytes(&store).unwrap();
        assert!(reusable > 0);

        let st = test_state_cfg_dir(db, "", false, files.to_str().unwrap());
        let held_export = StagedArchive::new(&st, 65536).unwrap();
        // Isolate the handler's byte accounting from unrelated router-side writes.
        let before = size();
        let attempt = || compact(State(st.clone()));
        let blocked = attempt().await;
        println!("compact with ZIP lease: {}", blocked.status());
        assert_eq!(blocked.status(), StatusCode::CONFLICT);
        assert_eq!(database_reusable_bytes(&store).unwrap(), reusable);
        assert_eq!(size(), before);
        drop(held_export);

        let compacted = attempt().await;
        assert_eq!(compacted.status(), StatusCode::OK);
        let value = body(compacted).await;
        let after = size();
        assert_eq!(value["reclaimed_bytes"], before - after);
        println!("compacted SQLite (database + WAL): {before} -> {after} bytes");
        assert!(after < before);
        assert_eq!(database_reusable_bytes(&store).unwrap(), 0);
        assert_eq!(
            store
                .conn()
                .query_row("SELECT value FROM compact_fixture WHERE id=2", [], |row| {
                    row.get::<_, Vec<u8>>(0)
                })
                .unwrap(),
            vec![0xAC]
        );
        assert!(StagedArchive::new(&st, 65536).is_ok());

        let guard = st.jobs.write_budget().try_begin_reclaim().unwrap();
        assert_eq!(
            StagedArchive::new(&st, 65536).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        drop(guard);
        assert!(StagedArchive::new(&st, 65536).is_ok());

        let db_dir = dir.path().canonicalize().unwrap();
        let temp_dir = store
            .sqlite_temporary_dir()
            .unwrap()
            .canonicalize()
            .unwrap();
        assert_ne!(db_dir, temp_dir);
        let used = std::cell::RefCell::new(Vec::new());
        assert!(
            !compact_space_available(&store, Path::new(db), before, |path| {
                used.borrow_mut().push(path.to_owned());
                Ok(if path == temp_dir {
                    DATABASE_HEADROOM
                } else {
                    u64::MAX
                })
            })
            .unwrap()
        );
        assert_eq!(used.into_inner(), [db_dir, temp_dir]);
    }

    #[tokio::test]
    async fn storage_policy_patch_rejects_partial_saves_and_invalid_quota() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("policy.db");
        crate::tests::helpers::seed_schema(&db);
        let db = db.to_str().unwrap();
        let store = Store::open(db).unwrap();
        const OLD: &str = r#"[{"category":"logs","days":14}]"#;
        store
            .settings_set(&[(POLICY, OLD), (QUOTA_MB_KEY, "2048")])
            .unwrap();
        store.conn().execute_batch(
            "CREATE TRIGGER reject_quota BEFORE UPDATE OF value ON app_settings
             WHEN NEW.key='storage.max_total_mb' BEGIN SELECT RAISE(ABORT,'fixture quota write failed'); END;",
        ).unwrap();

        let app = crate::router::build_router(test_state_cfg_dir(
            db,
            "",
            false,
            dir.path().to_str().unwrap(),
        ));
        let send = |payload| req_hdr(&app, "PUT", "/api/storage/policy", Some(payload), &[]);
        let new_rules = json!([{"category":"logs","days":7}]);
        let res = send(json!({"policy":new_rules, "max_total_mb":512})).await;
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let saved = store.setting_get(POLICY).unwrap().unwrap();
        println!("cleanup rules after blocked quota change: {saved}");
        assert_eq!(saved, OLD);
        assert_eq!(
            store.setting_get(QUOTA_MB_KEY).unwrap().as_deref(),
            Some("2048")
        );
        store
            .conn()
            .execute_batch("DROP TRIGGER reject_quota")
            .unwrap();

        for invalid in [
            json!({"policy":new_rules, "max_total_mb":"512"}),
            json!({"policy":new_rules, "max_total_mb":null}),
            json!({"policy":new_rules, "max_total_mb":511.5}),
            json!({"policy":new_rules, "max_total_mb":255}),
            json!({"policy":null, "max_total_mb":512}),
            json!({"policy":new_rules, "max_total":512}),
            json!({"policy":[{"category":"logs","days":7},{"category":"logs","days":3}]}),
            json!({}),
            new_rules.clone(),
        ] {
            let res = send(invalid.clone()).await;
            assert_eq!(res.status(), StatusCode::BAD_REQUEST, "{invalid}");
            assert_eq!(store.setting_get(POLICY).unwrap().as_deref(), Some(OLD));
            assert_eq!(
                store.setting_get(QUOTA_MB_KEY).unwrap().as_deref(),
                Some("2048")
            );
        }
        let body = crate::tests::helpers::body_json(
            send(json!({"policy":new_rules, "max_total_mb":512})).await,
        )
        .await;
        assert_eq!(body["policy"], new_rules);
        assert_eq!(body["max_total_mb"], 512);
        assert_eq!(
            store.setting_get(QUOTA_MB_KEY).unwrap().as_deref(),
            Some("512")
        );

        let res = send(json!({"max_total_mb":1024})).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            crate::tests::helpers::body_json(res).await["policy"],
            new_rules
        );
        let res = send(json!({"policy":[]})).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            crate::tests::helpers::body_json(res).await["max_total_mb"],
            1024
        );
    }

    #[test]
    fn archive_budget_lives_until_download_is_dropped_and_seek_cannot_overrun() {
        use std::io::{Seek, SeekFrom, Write};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("archive.db");
        let db = db.to_str().unwrap();
        let store = Store::open(db).unwrap();
        store.ensure_schema().unwrap();
        let st = test_state_cfg_dir(db, "", false, dir.path().to_str().unwrap());
        let mut archive = StagedArchive::new(&st, 8192).unwrap();
        archive.write_all(&[5; 8192]).unwrap();
        assert_eq!(
            archive.write_all(b"x").unwrap_err().kind(),
            io::ErrorKind::FileTooLarge
        );
        archive.seek(SeekFrom::Start(0)).unwrap();
        archive.write_all(b"PK").unwrap();
        let other = StagedArchive::new(&st, 8192).unwrap();
        assert!(
            matches!(StagedArchive::new(&st, 8192), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
        );
        drop(other);
        let response = archive.into_download("test.zip").unwrap();
        assert_eq!(response.headers()["content-length"], "8192");
        assert_eq!(st.jobs.write_budget().stats().reserved, 8192);
        assert_eq!(st.storage.archive_slots.available_permits(), 1);
        drop(response);
        assert_eq!(st.jobs.write_budget().stats().reserved, 0);
        assert_eq!(st.storage.archive_slots.available_permits(), 2);
    }

    #[test]
    fn removes_only_old_app_recording_parts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let store = Store::open(":memory:").unwrap();
        let videos = root.join("videos");
        fs::create_dir(&videos).unwrap();
        for (name, old) in [
            ("ev-encoding-abc123.part", true),
            ("ev_32.mp4.100-2.part", true),
            ("ev-encoding-active.part", false),
            ("user.part", true),
            ("ev_32.mp4", true),
        ] {
            let file = fs::File::create(videos.join(name)).unwrap();
            if old {
                file.set_modified(SystemTime::now() - Duration::from_secs(7200))
                    .unwrap();
            }
        }
        assert_eq!(prune_tmp_and_orphans(&store, root), 2);
        for name in ["ev-encoding-active.part", "user.part", "ev_32.mp4"] {
            assert!(videos.join(name).is_file());
        }
    }

    #[test]
    fn aged_interrupted_recording_is_removed_without_touching_live_or_linked_clips() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let videos = root.join("videos");
        fs::create_dir(&videos).unwrap();
        let store = Store::open(":memory:").unwrap();
        store.ensure_schema().unwrap();
        let add = || {
            store
                .add_check_event(
                    1,
                    "motion_recording",
                    "fixture",
                    &ls_core::time::local_now_iso(),
                    None,
                )
                .unwrap()
        };
        let interrupted = add();
        let new = add();
        let linked = add();
        let alias = add();
        let live = add();
        let no_owner = live + 100;
        for event in [interrupted, new, linked, live] {
            assert!(store.start_event_recording(event).unwrap());
        }
        assert_eq!(store.recover_interrupted_recordings().unwrap(), 4);
        store
            .conn()
            .execute(
                "UPDATE recording_segments SET state='capturing',reason=NULL WHERE event_id=?",
                [live],
            )
            .unwrap();
        let mut paths = BTreeMap::new();
        for (event, old) in [
            (interrupted, true),
            (new, false),
            (linked, true),
            (live, true),
            (no_owner, true),
        ] {
            let p = videos.join(format!("ev_{event}.mp4"));
            fs::write(&p, format!("fixture for {event}")).unwrap();
            if old {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&p)
                    .unwrap()
                    .set_modified(SystemTime::now() - Duration::from_secs(7200))
                    .unwrap();
            }
            paths.insert(event, p);
        }
        let alias_path = root
            .join("videos")
            .join(".")
            .join(format!("ev_{linked}.mp4"));
        store
            .conn()
            .execute(
                "UPDATE events SET video=?1 WHERE id=?2",
                rusqlite::params![alias_path.to_string_lossy(), alias],
            )
            .unwrap();

        let observed = prune_tmp_and_orphans(&store, &root);
        let retained: Vec<_> = paths
            .iter()
            .filter(|(_, path)| path.exists())
            .map(|(&id, _)| id)
            .collect();
        let recovery = store.event_recording(interrupted).unwrap().unwrap();
        assert_eq!(
            (recovery.state.as_str(), recovery.reason.as_deref()),
            ("unavailable", Some("interrupted"))
        );
        assert!(store
            .event_by_id(interrupted)
            .unwrap()
            .unwrap()
            .video
            .is_none());
        assert_eq!(
            store.event_recording(live).unwrap().unwrap().state,
            "capturing"
        );
        assert_eq!(
            fs::read(&paths[&linked]).unwrap(),
            format!("fixture for {linked}").as_bytes()
        );
        for id in [new, linked, live, no_owner] {
            assert!(paths[&id].exists(), "cleanup removed protected {id}");
        }
        println!("protected=new,linked,capturing,unknown; removed={observed}, paths retained={retained:?}");
        assert_eq!(observed, 1);
        assert!(!paths[&interrupted].exists());
    }

    #[test]
    fn evidence_budget_counts_competing_writes_and_releases_cancelled_reservations() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("protected.jpg"), [42; 8]).unwrap();
        let runtime = DiskBudget::default();
        let limit = DATABASE_HEADROOM + 20;
        let enough = |_: &Path| Ok(DATABASE_HEADROOM + 1000);
        let first = runtime.reserve(dir.path(), limit, 7..=7, enough).unwrap();
        // A second writer must see the first reservation before the disk write.
        std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    assert_eq!(
                        runtime.reserve(dir.path(), limit, 6..=6, enough).err(),
                        Some("storage_quota")
                    );
                })
                .join()
                .unwrap();
        });
        drop(first);
        let retry = runtime.reserve(dir.path(), limit, 6..=20, enough).unwrap();
        assert_eq!(retry.maximum(), 12);
        fs::write(dir.path().join("committed.jpg"), [9; 6]).unwrap();
        retry.commit(6);
        assert_eq!(
            runtime.reserve(dir.path(), limit, 7..=7, enough).err(),
            Some("storage_quota")
        );
        let full_disk = |_: &Path| Ok(DATABASE_HEADROOM + 5);
        assert_eq!(
            runtime.reserve(dir.path(), limit, 6..=6, full_disk).err(),
            Some("storage_space")
        );
        assert_eq!(
            runtime
                .reserve(dir.path(), limit, 1..=9, full_disk)
                .unwrap()
                .maximum(),
            5
        );
        assert_eq!(fs::read(dir.path().join("protected.jpg")).unwrap(), [42; 8]);
        let state = runtime.stats();
        assert_eq!((state.reserved, state.used, state.denied), (0, 14, 3));
    }

    async fn body(response: Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn storage_preview_protects_live_events_shared_evidence_and_originals() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db = root.join("storage.db");
        let db = db.to_str().unwrap();
        let store = Store::open(db).unwrap();
        store.ensure_schema().unwrap();
        store.migrate().unwrap();
        for folder in ["snapshots", "dataset_pool", "thumbs", "logs", "backups"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        for path in [
            "snapshots/shared.jpg",
            "snapshots/deletable.jpg",
            "snapshots/original.jpg",
            "snapshots/check-copy.jpg",
            "thumbs/img_1.jpg",
            "dataset_pool/label.jpg",
        ] {
            fs::write(root.join(path), [5u8; 100]).unwrap();
        }
        let two_days = ls_core::time::local_days_ago_iso(2);
        let event = |path, status| {
            let id = store
                .add_event(&ls_store::NewEvent {
                    camera_id: 1,
                    type_: "no_mask",
                    level: 2,
                    track_id: 1,
                    detail: "",
                    snapshot: Some(path),
                    ts: &two_days,
                })
                .unwrap();
            store
                .conn()
                .execute(
                    "UPDATE events SET status=? WHERE id=?",
                    rusqlite::params![status, id],
                )
                .unwrap();
            id
        };
        let acknowledged = event("snapshots/deletable.jpg", "acked");
        let old_shared = event("snapshots/shared.jpg", "ignored");
        let unhandled = event("snapshots/shared.jpg", "new");
        let folder_sample = store
            .add_folder_image(
                1,
                "snapshots/original.jpg",
                None,
                123,
                100,
                &two_days,
                &two_days,
                None,
                None,
                0,
                0,
                0,
                0,
                "[]",
                "[]",
                false,
                false,
                Some("snapshots/check-copy.jpg"),
                None,
            )
            .unwrap();
        let sample = store
            .add_dataset_sample(
                "event",
                "4",
                Some(1),
                "dataset_pool/label.jpg",
                10,
                10,
                "[]",
            )
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE dataset_samples SET updated_at=? WHERE id=?",
                rusqlite::params![two_days, sample],
            )
            .unwrap();
        let app = crate::build_router(test_state_cfg_dir(
            db,
            "storage-admin",
            true,
            root.to_str().unwrap(),
        ));
        let runtime = root.join(VULKAN_CACHE_DIR);
        fs::create_dir_all(&runtime).unwrap();
        let stem = format!("ncnn-{}", "a".repeat(64));
        let expired = runtime.join(format!("{stem}-pipelines-0.dpapi"));
        let current = runtime.join(format!("{stem}-pipelines-1.dpapi"));
        let dll = runtime.join(format!("{stem}.dll"));
        let unrelated = runtime.join("ncnn-unrelated-pipelines-0.dpapi");
        for path in [&expired, &current, &dll, &unrelated] {
            fs::write(path, [5u8; 100]).unwrap();
        }
        for path in [&expired, &dll, &unrelated] {
            fs::File::options()
                .write(true)
                .open(path)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(2 * 86_400))
                .unwrap();
        }
        let headers = [("x-admin-token", "storage-admin")];
        let status = req_hdr(&app, "GET", "/api/storage", None, &headers).await;
        assert_eq!(status.status(), StatusCode::OK);
        let status = body(status).await;
        let groups = status["groups"].as_array().unwrap();
        assert!(groups.iter().any(|g| g["id"] == "database"));
        assert!(groups
            .iter()
            .any(|g| { g["id"] == "vulkan_cache" && g["files"] == 2 && g["bytes"] == 200 }));

        let preview = async |category: &str| {
            body(
                req_hdr(
                    &app,
                    "POST",
                    "/api/storage/preview",
                    Some(json!({"category": category, "days": 1})),
                    &headers,
                )
                .await,
            )
            .await
        };
        let clean = async |category: &str, token: Value| {
            req_hdr(
                &app,
                "POST",
                "/api/storage/cleanup",
                Some(json!({"selection": {"category": category, "days": 1}, "preview": token})),
                &headers,
            )
            .await
        };
        let planned = preview("vulkan_cache").await;
        assert_eq!(planned["files"], 1);
        assert_eq!(planned["bytes"], 100);
        let cleaned = clean("vulkan_cache", planned["preview"].clone()).await;
        assert_eq!(cleaned.status(), StatusCode::OK);
        assert_eq!(body(cleaned).await["freed_bytes"], 100);
        assert!(!expired.exists());
        assert!(current.is_file() && dll.is_file() && unrelated.is_file());

        let planned = preview("events").await;
        assert_eq!(planned["records"], 2);
        assert_eq!(planned["bytes"], 100);
        fs::write(root.join("snapshots/deletable.jpg"), [6u8; 120]).unwrap();
        let stale = clean("events", planned["preview"].clone()).await;
        assert_eq!(stale.status(), StatusCode::CONFLICT);
        assert!(store.event_by_id(acknowledged).unwrap().is_some());
        let planned = preview("events").await;
        let cleaned = clean("events", planned["preview"].clone()).await;
        assert_eq!(cleaned.status(), StatusCode::OK);
        assert_eq!(body(cleaned).await["freed_bytes"], 120);
        assert!(store.event_by_id(acknowledged).unwrap().is_none());
        assert!(store.event_by_id(old_shared).unwrap().is_none());
        assert!(store.event_by_id(unhandled).unwrap().is_some());
        assert!(root.join("snapshots/shared.jpg").is_file());

        let planned = preview("normal_checks").await;
        assert_eq!(planned["records"], 1);
        assert_eq!(
            clean("normal_checks", planned["preview"].clone())
                .await
                .status(),
            StatusCode::OK
        );
        assert!(root.join("snapshots/original.jpg").is_file());
        assert!(!root.join("snapshots/check-copy.jpg").exists());
        let still_present: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM folder_images WHERE id=? AND snapshot IS NULL",
                [folder_sample],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(still_present, 1);
        let planned = preview("dataset").await;
        assert_eq!(planned["records"], 1);
        assert_eq!(
            clean("dataset", planned["preview"].clone()).await.status(),
            StatusCode::OK
        );
        assert!(!root.join("dataset_pool/label.jpg").exists());
        assert!(store.dataset_sample_by_id(sample).unwrap().is_none());

        store
            .conn()
            .execute_batch(
                "CREATE TABLE compact_test(value BLOB);
             INSERT INTO compact_test VALUES(zeroblob(400000));
             DELETE FROM compact_test;",
            )
            .unwrap();
        assert!(database_reusable_bytes(&store).unwrap() > 0);
        let compacted = req_hdr(&app, "POST", "/api/storage/compact", None, &headers).await;
        assert_eq!(compacted.status(), StatusCode::OK);
        assert!(body(compacted).await["reclaimed_bytes"].as_u64().unwrap() > 0);
        assert_eq!(database_reusable_bytes(&store).unwrap(), 0);
        assert!(store.event_by_id(unhandled).unwrap().is_some());
    }

    #[test]
    fn storage_revalidates_automatic_cutoff_and_concurrent_protections() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let db = root.join("storage.db");
        let store = Store::open(db.to_str().unwrap()).unwrap();
        store.ensure_schema().unwrap();
        store.migrate().unwrap();
        fs::create_dir(root.join("snapshots")).unwrap();
        fs::write(root.join("snapshots/shared.jpg"), [1, 2, 3]).unwrap();
        let add = |ts: &str, path| {
            store
                .add_event(&ls_store::NewEvent {
                    camera_id: 1,
                    ts,
                    type_: "no_mask",
                    level: 2,
                    track_id: 1,
                    detail: "fixture",
                    snapshot: path,
                })
                .unwrap()
        };
        let old = add(
            &ls_core::time::local_days_ago_iso(31),
            Some("snapshots/shared.jpg"),
        );
        let recent = add(&ls_core::time::local_days_ago_iso(29), None);
        store.set_event_status(recent, "acked", None, None).unwrap();
        let choice = Selection {
            category: Category::Events,
            days: 1,
        };
        let planned = plan(&store, &root, choice, true).unwrap();
        assert_eq!(planned.events, vec![old]);
        assert_eq!(planned.files.len(), 1);

        let sharing = add(
            &ls_core::time::local_now_iso(),
            Some("snapshots/shared.jpg"),
        );
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate).unwrap();
        assert!(!revalidate(&tx, choice, &planned).unwrap());
        tx.rollback().unwrap();
        let planned = plan(&store, &root, choice, true).unwrap();
        assert!(planned.files.is_empty());
        let delivery = store.add_delivery(old, "fixture").unwrap();
        let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate).unwrap();
        assert!(!revalidate(&tx, choice, &planned).unwrap());
        tx.rollback().unwrap();
        store
            .conn()
            .execute("DELETE FROM alert_deliveries WHERE id=?", [delivery])
            .unwrap();

        let st = test_state_cfg_dir(db.to_str().unwrap(), "", false, root.to_str().unwrap());
        let result = execute(&st, &root, choice, None).unwrap().unwrap();
        assert_eq!(result.records, 1);
        assert_eq!(result.files, 0);
        assert!(store.event_by_id(old).unwrap().is_none());
        assert!(store.event_by_id(recent).unwrap().is_some());
        assert!(store.event_by_id(sharing).unwrap().is_some());
        assert!(root.join("snapshots/shared.jpg").is_file());
    }

    #[test]
    fn storage_file_cleanup_preserves_current_log_and_latest_backup() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = Store::open(":memory:").unwrap();
        let today = format!("logs/server-{}.log", ls_core::time::local_today_compact());
        for folder in ["logs", "backups", "thumbs"] {
            fs::create_dir(root.join(folder)).unwrap();
        }
        for (path, age) in [
            ("logs/server-20010101.log", 4),
            (today.as_str(), 4),
            ("backups/auto-older.zip", 4),
            ("backups/auto-newer.zip", 3),
            ("backups/manual.zip", 6),
            ("thumbs/ev_7.jpg", 4),
        ] {
            let file = fs::File::create(root.join(path)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(age * 86_400))
                .unwrap();
        }
        for (category, candidate) in [
            (Category::Logs, "logs/server-20010101.log"),
            (Category::Cache, "thumbs/ev_7.jpg"),
            (Category::Backups, "backups/auto-older.zip"),
        ] {
            let planned = plan(&store, &root, Selection { category, days: 1 }, false).unwrap();
            assert_eq!(planned.files.len(), 1);
            assert_eq!(planned.files[0].path, root.join(candidate));
        }
    }

    #[test]
    fn ort_cache_upgrade_purges_old_files_and_plan_targets_managed_ort_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = Store::open(":memory:").unwrap();
        store.ensure_schema().unwrap();
        let cache_dir = root.join(ORT_CACHE_DIR);
        fs::create_dir_all(&cache_dir).unwrap();
        let valid_name = format!("ort-{}.onnx", "b".repeat(64));
        let managed = cache_dir.join(&valid_name);
        let unrelated = cache_dir.join("keep-user.txt");
        fs::write(&managed, vec![7u8; 256]).unwrap();
        fs::write(&unrelated, b"keep").unwrap();

        // 初次写入当前版本标记并清掉旧版缓存
        store.setting_set(ORT_CACHE_VERSION_KEY, "0.9.5").unwrap();
        let removed = prepare_ort_cache_for_version(&store, &root, "0.9.6");
        assert_eq!(removed, 1);
        assert!(!managed.exists());
        assert!(unrelated.exists(), "unrelated files must never be removed");
        assert_eq!(
            store.setting_get(ORT_CACHE_VERSION_KEY).unwrap().as_deref(),
            Some("0.9.6")
        );

        // 同版本再次启动不清空已有缓存，且超期可被 Category::OrtCache 软水位回收
        fs::write(&managed, vec![9u8; 512]).unwrap();
        assert_eq!(prepare_ort_cache_for_version(&store, &root, "0.9.6"), 0);
        assert!(managed.exists());
        fs::File::options()
            .write(true)
            .open(&managed)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(2 * 86_400))
            .unwrap();
        let planned = plan(
            &store,
            &root,
            Selection {
                category: Category::OrtCache,
                days: 1,
            },
            true,
        )
        .unwrap();
        assert_eq!(planned.files.len(), 1);
        assert_eq!(planned.files[0].path, managed);
    }
}
