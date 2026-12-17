//! ls-store（T-332/ADR-0008）：与 Python `store.py` 共用同一 SQLite 文件与 schema。
//!
//! Python 运行时退役（2026-11-14）后迁移链归 Rust：`ensure_schema` 自举全新库，
//! `migrate` 幂等推进存量库（v13→v14 起）。v14 = UX2 cascade（events 加
//! vlm_verdict/vlm_ts/vlm_suppressed 三列）。

use ls_core::{AnchorMode, ZoneSpatial};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::Serialize;

pub mod assistant;
mod episodes;
mod faces;
mod lab;
mod mcp;
mod operations;
mod outbox;
pub mod pool;
mod recording;
mod spatial;
pub mod vec;
pub use episodes::{EpisodeContext, EpisodeEvidence, NewEpisode};
pub use faces::{FacePerson, FaceTemplate};
pub use mcp::{McpToken, NewMcpToken};
pub use operations::{ComplianceCounts, DeliveryWithHistory, EventNote};
pub use outbox::{AlertDeliveryOutcome, AlertDispatchKind};
pub use pool::StorePool;
pub use recording::EventRecording;
pub use spatial::{CameraMask, FalsePositiveSpot, MaskKind, SuppressionRecord};

/// Latest schema: v34 uses the canonical VLM verdict without legacy columns.
pub const SCHEMA_VERSION_LATEST: i64 = 34;
pub const DATASET_READ_TEXT_LIMIT: usize = 16 * 1024 * 1024;
const CORE_AUXILIARY_SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS folder_images(
    id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER NOT NULL, path TEXT NOT NULL,
    name TEXT, mtime_ns INTEGER NOT NULL DEFAULT 0, size INTEGER NOT NULL DEFAULT 0,
    ts TEXT NOT NULL, processed_ts TEXT NOT NULL, width INTEGER, height INTEGER,
    persons INTEGER DEFAULT 0, in_zone INTEGER DEFAULT 0, ppe_no INTEGER DEFAULT 0,
    ppe_wearing INTEGER DEFAULT 0, zones TEXT, violations TEXT, key INTEGER DEFAULT 0,
    violation INTEGER DEFAULT 0, event_id INTEGER, snapshot TEXT, error TEXT);
    CREATE UNIQUE INDEX IF NOT EXISTS idx_folder_images_uniq
    ON folder_images(camera_id, path, mtime_ns, size);
    CREATE INDEX IF NOT EXISTS idx_folder_images_ts ON folder_images(ts DESC);
CREATE TABLE IF NOT EXISTS calendar_exceptions(
    date TEXT PRIMARY KEY, mode TEXT NOT NULL, note TEXT);
    CREATE TABLE IF NOT EXISTS rule_templates(
    id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT UNIQUE NOT NULL,
    config_json TEXT NOT NULL, created_ts TEXT, updated_ts TEXT);
CREATE TABLE IF NOT EXISTS alert_silences(
    id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, target TEXT,
    reason TEXT, created_ts TEXT NOT NULL, until_ts TEXT NOT NULL, created_by TEXT);
    CREATE TABLE IF NOT EXISTS audit_log(
    id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, request_id TEXT,
    actor TEXT, action TEXT NOT NULL, target TEXT, status_code INTEGER, detail TEXT);
    CREATE INDEX IF NOT EXISTS idx_audit_log_ts ON audit_log(ts DESC);
    CREATE TABLE IF NOT EXISTS app_settings(
    key TEXT PRIMARY KEY, value TEXT NOT NULL, updated_ts TEXT NOT NULL);
";
const PROVENANCE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS provenance_snapshots(hash TEXT PRIMARY KEY, settings TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS event_provenance(event_id INTEGER PRIMARY KEY REFERENCES events(id) ON DELETE CASCADE,
        hash TEXT NOT NULL REFERENCES provenance_snapshots(hash));
    CREATE INDEX IF NOT EXISTS idx_event_provenance_hash ON event_provenance(hash);
    CREATE TRIGGER IF NOT EXISTS remove_unreferenced_provenance AFTER DELETE ON event_provenance
    BEGIN DELETE FROM provenance_snapshots WHERE hash=OLD.hash
          AND NOT EXISTS(SELECT 1 FROM event_provenance WHERE hash=OLD.hash); END;";
const SCENE_PACK_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS scene_pack_applications(
    id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER NOT NULL REFERENCES cameras(id) ON DELETE CASCADE,
    zone_id INTEGER, pack_id TEXT NOT NULL, pack_version INTEGER NOT NULL, preview_hash TEXT NOT NULL, applied_ts TEXT NOT NULL);";

#[derive(Debug)]
pub struct StoredZone {
    pub id: i64,
    pub camera_id: i64,
    pub name: String,
    pub polygon: String,
    pub spatial: ZoneSpatial,
}

#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub id: i64,
    pub ts: String,
    pub camera_id: i64,
    pub type_: String,
    pub level: i64,
    pub track_id: i64,
    pub detail: String,
    pub snapshot: Option<String>,
    pub video: Option<String>,
    pub status: String,
    pub handled_by: Option<String>,
    pub handled_ts: Option<String>,
    pub detections_json: Option<String>,
    pub snapshot_sha256: Option<String>,
    pub episode_id: Option<i64>,
    pub first_ts: Option<String>,
    pub last_ts: Option<String>,
    pub duration_s: f64,
    pub hit_count: i64,
    pub peak_conf: Option<f64>,
    pub resolved_ts: Option<String>,
    pub alert_tier: String,
    pub error_code: Option<String>,
    pub severity: Option<String>,
    pub confidence_stage: Option<String>,
    pub suggestion_tts: Option<String>,
    pub vlm_model: Option<String>,
    pub vlm_prompt_hash: Option<String>,
    /// UX2 cascade：VLM 复核判定（完整 JSON 文本；None=未复核）
    pub vlm_verdict: Option<String>,
    /// UX2 cascade：复核时间
    pub vlm_ts: Option<String>,
    /// UX2 cascade：VLM 否定且策略=suppress → 1（不投递告警渠道）
    pub vlm_suppressed: i64,
}

/// T-325：rules 行（id, behavior, zone_id, time_start, time_end, cooldown_s）
pub type RuleRow = (i64, String, i64, String, String, i64);

/// T-332：add_event 入参（避免 8 参函数；与 Python add_event 同语义）
pub struct NewEvent<'a> {
    pub camera_id: i64,
    pub type_: &'a str,
    pub level: i64,
    pub track_id: i64,
    pub detail: &'a str,
    pub snapshot: Option<&'a str>,
    pub ts: &'a str,
}

#[derive(Default)]
pub struct EventEvidence<'a> {
    pub bbox: Option<[f32; 4]>,
    pub detections_json: Option<&'a str>,
    pub snapshot_sha256: Option<&'a str>,
    pub episode_id: Option<i64>,
}

const EVENT_COLUMNS: &str = "id,ts,camera_id,type,level,track_id,detail,snapshot,video,\
    COALESCE(status,'new'),vlm_verdict,vlm_ts,COALESCE(vlm_suppressed,0),handled_by,handled_ts,\
    detections_json,snapshot_sha256,\
    episode_id,first_ts,last_ts,duration_s,hit_count,peak_conf,resolved_ts,alert_tier,\
    error_code,severity,confidence_stage,suggestion_tts,vlm_model,vlm_prompt_hash";

pub const ALERT_EVENTS_SQL: &str =
    "type NOT IN ('photo_check','video_check','motion_recording','alert_resolved')";
const CHECK_EVENTS_SQL: &str = "type IN ('photo_check','video_check','motion_recording')";
pub const EVENT_ZONE_SQL: &str = "CASE WHEN json_valid(detections_json) THEN json_extract(detections_json,'$.zone_policy.id') END";

pub const AI_VERDICT_SQL: &str = "COALESCE(
    CASE WHEN json_valid(vlm_verdict) THEN CASE json_extract(vlm_verdict,'$.verdict')
        WHEN 'likely_true' THEN 'likely_true' WHEN 'likely_false' THEN 'likely_false'
        WHEN 'uncertain' THEN 'uncertain' END END,
    'none')";

#[derive(Debug, Clone, Serialize)]
pub struct Camera {
    pub id: i64,
    pub name: String,
    pub source: String,
    pub type_: String,
    pub status: String,
    pub group_name: String,
    pub analyzer: String,
    pub analysis_source: String,
    pub analysis_shared: bool,
}

impl Camera {
    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            name: row.get(1)?,
            source: row.get(2)?,
            type_: row.get(3)?,
            status: row.get(4)?,
            group_name: row.get(5)?,
            analyzer: row.get(6)?,
            analysis_source: row.get(7)?,
            analysis_shared: row.get(8)?,
        })
    }
}

pub struct Store {
    conn: Connection,
}

pub struct ReportSummary {
    pub total: i64,
    pub violation: i64,
    pub unhandled: i64,
    pub top: Vec<(i64, i64)>,
}

impl Store {
    /// 打开已有库（Python 建库路径）；空文件则由 Python 负责首次建库。
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        vec::register()?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        // LS-041（存储安全）：必须真正开启 WAL 模式才能与 synchronous=NORMAL 配对
        // （DELETE 模式下 synchronous=NORMAL 断电不安全且并发读写互锁 SQLITE_BUSY）。
        // 内存库 (:memory:) 不支持 WAL，忽略返回值不报错。
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        Ok(Store { conn })
    }

    /// 只读连接访问（T-330 维护作业：retention/escalation 需要游标分页与多表清理，
    /// 逐方法封装会让 ls-store 膨胀；SQL 仍由本 crate 之外的作业层集中维护）。
    pub fn conn(&self) -> &Connection {
        &self.conn
    }

    /// RA5（ADR-0011 独立部署缺口）：Rust 形态自举建表——v13 全量 schema
    /// 的幂等 CREATE（IF NOT EXISTS；与 Python 已建库共存安全，已有表不动）。
    /// 迁移链仍归 Python（ADR-0008）——本方法只覆盖"零 Python 部署"的初次
    /// 自举，ALTER 类列迁移不做（老库由 Python 升级）。
    /// 返回 true = 本次执行了建表（全新库）。
    pub fn ensure_schema(&self) -> rusqlite::Result<bool> {
        let fresh = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='events'",
                [],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n == 0)
            .unwrap_or(true);
        if !fresh {
            return Ok(false);
        }
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version(version INTEGER PRIMARY KEY, applied_at TEXT);
             CREATE TABLE IF NOT EXISTS cameras(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, source TEXT, type TEXT, \
               status TEXT DEFAULT 'stopped', group_name TEXT DEFAULT '', \
               analyzer TEXT DEFAULT 'default', analysis_source TEXT NOT NULL DEFAULT '', \
               analysis_shared INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE IF NOT EXISTS zones(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER, name TEXT, polygon TEXT, \
               anchor_mode TEXT NOT NULL DEFAULT 'bottom_center', margin_px INTEGER NOT NULL DEFAULT 0, \
               leave_grace_frames INTEGER NOT NULL DEFAULT 12);
             CREATE TABLE IF NOT EXISTS rules(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER, zone_id INTEGER, \
               behavior TEXT, level INTEGER, cooldown_s INTEGER, \
               time_start TEXT, time_end TEXT, threshold INTEGER, enabled INTEGER, \
               days_of_week TEXT DEFAULT '1,2,3,4,5,6,7', holiday_only INTEGER DEFAULT 0, \
               grace_s INTEGER NOT NULL DEFAULT 0, warn_ratio REAL NOT NULL DEFAULT 0.70);
             CREATE TABLE IF NOT EXISTS events(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, camera_id INTEGER, type TEXT, \
               level INTEGER, track_id INTEGER, detail TEXT, snapshot TEXT, video TEXT, \
               status TEXT DEFAULT 'new', handled_by TEXT, handled_ts TEXT, \
               detections_json TEXT, snapshot_sha256 TEXT, \
               episode_id INTEGER, first_ts TEXT, last_ts TEXT, duration_s REAL NOT NULL DEFAULT 0, \
               hit_count INTEGER NOT NULL DEFAULT 1, peak_conf REAL, resolved_ts TEXT, \
               alert_tier TEXT NOT NULL DEFAULT 'alert', \
               error_code TEXT, severity TEXT, confidence_stage TEXT, suggestion_tts TEXT, \
               vlm_model TEXT, vlm_prompt_hash TEXT, \
               vlm_verdict TEXT, vlm_ts TEXT, vlm_suppressed INTEGER DEFAULT 0);
             CREATE INDEX IF NOT EXISTS idx_events_ts ON events(ts);
             CREATE INDEX IF NOT EXISTS idx_events_camera ON events(camera_id);
             CREATE INDEX IF NOT EXISTS idx_events_camera_id ON events(camera_id, id DESC);
             CREATE INDEX IF NOT EXISTS idx_events_status_id ON events(status, id DESC);
             CREATE TABLE IF NOT EXISTS alert_deliveries(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, event_id INTEGER, channel TEXT, \
               status TEXT DEFAULT 'pending', attempts INTEGER DEFAULT 0, \
               last_error TEXT, updated_ts TEXT);
             CREATE TABLE IF NOT EXISTS dataset_samples(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, source_type TEXT NOT NULL, \
               source_id TEXT NOT NULL, camera_id INTEGER, image_path TEXT NOT NULL, \
               width INTEGER NOT NULL, height INTEGER NOT NULL, \
               status TEXT NOT NULL DEFAULT 'pending', boxes_json TEXT NOT NULL DEFAULT '[]', \
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL, \
               lighting TEXT NOT NULL DEFAULT 'unknown', is_hard_negative INTEGER NOT NULL DEFAULT 0, \
               source_fp_spot_id INTEGER);
             CREATE INDEX IF NOT EXISTS idx_dataset_samples_status ON dataset_samples(status);
             CREATE INDEX IF NOT EXISTS idx_dataset_samples_source ON dataset_samples(source_type, source_id);",
        )?;
        self.conn.execute_batch(CORE_AUXILIARY_SCHEMA)?;
        self.conn.execute_batch(faces::SCHEMA)?;
        self.conn.execute_batch(operations::SCHEMA)?;
        self.conn.execute_batch(spatial::SCHEMA)?;
        self.conn.execute_batch(episodes::SCHEMA)?;
        self.conn.execute_batch(lab::SCHEMA)?;
        self.conn.execute_batch(assistant::SCHEMA)?;
        self.conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_ai_reports_arch_created ON ai_reports(archived_at, created_at DESC);",
        )?;
        self.conn.execute_batch(PROVENANCE_SCHEMA)?;
        self.conn.execute_batch(SCENE_PACK_SCHEMA)?;
        self.conn.execute_batch(vec::SCHEMA)?;
        outbox::migrate(&self.conn)?;
        self.conn.execute_batch(recording::SCHEMA)?;
        self.conn.execute_batch(mcp::SCHEMA)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(?1, 'rust-bootstrap')",
            [SCHEMA_VERSION_LATEST],
        )?;
        Ok(true)
    }

    /// 双向兼容自检：schema_version 表存在且 ≥ 当前代码期望。
    pub fn schema_version(&self) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )
    }

    /// UX2（2026-11-20）：存量库列迁移——Python 退役后迁移链归 Rust（ADR-0008
    /// 口径随 Python 退役失效）。v13→v14：events 加 cascade 判定三列。幂等：
    /// 按 PRAGMA table_info 探列，已存在则跳过（多实例/重复启动安全）。
    /// 返回应用后的 schema 版本。
    pub fn migrate(&self) -> rusqlite::Result<i64> {
        let current = self.schema_version().unwrap_or(0);
        if current >= SCHEMA_VERSION_LATEST {
            return Ok(current);
        }
        self.conn.pragma_update(None, "foreign_keys", "OFF")?;
        let result = self.migrate_schema();
        let enable_foreign_keys = self.conn.pragma_update(None, "foreign_keys", "ON");
        let version = result?;
        enable_foreign_keys?;
        Ok(version)
    }

    fn migrate_schema(&self) -> rusqlite::Result<i64> {
        let has_vlm_verdict: bool = self
            .conn
            .prepare("PRAGMA table_info(events)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|c| c == "vlm_verdict");
        if !has_vlm_verdict {
            self.conn.execute_batch(
                "ALTER TABLE events ADD COLUMN vlm_verdict TEXT;\
                 ALTER TABLE events ADD COLUMN vlm_ts TEXT;\
                 ALTER TABLE events ADD COLUMN vlm_suppressed INTEGER DEFAULT 0;",
            )?;
        }
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version(version, applied_at) VALUES(14, 'rust-ux2-cascade')",
            [],
        )?;
        // v15（LS-041）：修复历史 add_rule 硬编码写入 days_of_week='0' 导致规则永不触发的存量坏数据
        let _ = self.conn.execute(
            "UPDATE rules SET days_of_week='1,2,3,4,5,6,7' WHERE days_of_week='0' OR days_of_week IS NULL",
            [],
        );
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version(version, applied_at) VALUES(15, 'rust-ls041-days-of-week')",
            [],
        )?;
        // v16（LS-054）：数据飞轮样本池 + 只读值守分享链接（幂等建表）
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS dataset_samples(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, source_type TEXT NOT NULL, \
               source_id TEXT NOT NULL, camera_id INTEGER, image_path TEXT NOT NULL, \
               width INTEGER NOT NULL, height INTEGER NOT NULL, \
               status TEXT NOT NULL DEFAULT 'pending', boxes_json TEXT NOT NULL DEFAULT '[]', \
               created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
             CREATE INDEX IF NOT EXISTS idx_dataset_samples_status ON dataset_samples(status);
             CREATE TABLE IF NOT EXISTS share_links(\
               id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL, \
               token_hash TEXT NOT NULL UNIQUE, ttl_hours INTEGER NOT NULL, \
               created_ts TEXT NOT NULL, expires_ts TEXT NOT NULL, \
               revoked INTEGER DEFAULT 0);",
        )?;
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version(version, applied_at) VALUES(16, 'rust-ls054-dataset-share')",
            [],
        )?;
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS device_access(\
               device_id INTEGER PRIMARY KEY REFERENCES devices(id) ON DELETE CASCADE, \
               policy_json TEXT NOT NULL); \
             INSERT OR IGNORE INTO schema_version(version, applied_at) VALUES(17, 'rust-ls063-device-access');",
        )?;
        let transaction = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let has_analysis_source = transaction
            .prepare("PRAGMA table_info(cameras)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .filter_map(Result::ok)
            .any(|column| column == "analysis_source");
        if !has_analysis_source {
            transaction.execute_batch(
                "ALTER TABLE cameras ADD COLUMN analysis_source TEXT NOT NULL DEFAULT ''; \
                 ALTER TABLE cameras ADD COLUMN analysis_shared INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        transaction.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(18, 'rust-ls065-analysis-source')",
            [],
        )?;
        transaction.commit()?;
        self.conn.execute_batch(faces::SCHEMA)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(19, 'rust-ls066-face-models')",
            [],
        )?;
        self.conn.execute_batch(operations::SCHEMA)?;
        self.conn.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(20, 'rust-ls067-operations')",
            [],
        )?;
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let event_columns = tx
            .prepare("PRAGMA table_info(events)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        for column in ["detections_json", "snapshot_sha256"] {
            if !event_columns.contains(column) {
                tx.execute(&format!("ALTER TABLE events ADD COLUMN {column} TEXT"), [])?;
            }
        }
        tx.execute_batch(CORE_AUXILIARY_SCHEMA)?;
        if tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(21, 'rust-ls071-file-checks')",
            [],
        )? > 0
        {
            tx.execute(
                    "INSERT INTO events(ts,camera_id,type,level,track_id,detail,status)
                     SELECT f.processed_ts,f.camera_id,'photo_check',0,0,
                     CASE WHEN COALESCE(f.error,'')<>'' THEN
                       printf('补录图片「%s」检查失败。%s', COALESCE(f.name,'图片'), f.error)
                     ELSE
                       printf('补录图片「%s」检查完成。检出 %d 人，已穿实验服 %d、未穿 %d。%s',
                         COALESCE(f.name,'图片'), f.persons, f.ppe_wearing, f.ppe_no,
                         CASE WHEN f.violation<>0 THEN '有违规分类，详见图片识别结果。' ELSE '未检出明确违规。' END)
                     END, 'recorded'
                     FROM folder_images f JOIN cameras c ON c.id=f.camera_id
                     WHERE f.width IS NOT NULL AND COALESCE(f.processed_ts,'')<>''",
                    [],
                )?;
        }
        if tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(22, 'rust-ls072-check-media')",
            [],
        )? > 0
        {
            tx.execute(
                "INSERT OR IGNORE INTO photo_check_images(event_id,image_id)
                 SELECT e.id,MIN(f.id) FROM events e JOIN folder_images f
                      ON f.camera_id=e.camera_id AND f.processed_ts=e.ts
                 WHERE e.type='photo_check' AND
                      (instr(e.detail,printf('图片「%s」检查',COALESCE(f.name,'图片')))=1 OR
                       instr(e.detail,printf('补录图片「%s」检查',COALESCE(f.name,'图片')))=1)
                 GROUP BY e.id HAVING COUNT(*)=1",
                [],
            )?;
        }
        let zone_columns = tx
            .prepare("PRAGMA table_info(zones)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        for (name, definition) in [
            ("anchor_mode", "TEXT NOT NULL DEFAULT 'bottom_center'"),
            ("margin_px", "INTEGER NOT NULL DEFAULT 0"),
            ("leave_grace_frames", "INTEGER NOT NULL DEFAULT 12"),
        ] {
            if !zone_columns.contains(name) {
                tx.execute(
                    &format!("ALTER TABLE zones ADD COLUMN {name} {definition}"),
                    [],
                )?;
                if name == "leave_grace_frames" {
                    tx.execute("UPDATE zones SET leave_grace_frames=0", [])?;
                }
            }
        }
        tx.execute_batch(spatial::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(23, 'rust-ls082-spatial-policy')",
            [],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(24, 'rust-ls083-snapshot-evidence')",
            [],
        )?;
        for (column, definition) in [
            ("episode_id", "INTEGER"),
            ("first_ts", "TEXT"),
            ("last_ts", "TEXT"),
            ("duration_s", "REAL NOT NULL DEFAULT 0"),
            ("hit_count", "INTEGER NOT NULL DEFAULT 1"),
            ("peak_conf", "REAL"),
            ("resolved_ts", "TEXT"),
            ("alert_tier", "TEXT NOT NULL DEFAULT 'alert'"),
            ("error_code", "TEXT"),
            ("severity", "TEXT"),
            ("confidence_stage", "TEXT"),
            ("suggestion_tts", "TEXT"),
            ("vlm_model", "TEXT"),
            ("vlm_prompt_hash", "TEXT"),
        ] {
            if !event_columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE events ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        let rule_columns = tx
            .prepare("PRAGMA table_info(rules)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        for (column, definition) in [
            ("grace_s", "INTEGER NOT NULL DEFAULT 0"),
            ("warn_ratio", "REAL NOT NULL DEFAULT 0.70"),
        ] {
            if !rule_columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE rules ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        tx.execute_batch(episodes::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(25, 'rust-ls084-episodes')",
            [],
        )?;
        tx.execute_batch(lab::SCHEMA)?;
        tx.execute_batch(assistant::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(26, 'rust-ls087-ls088-lab-rules-and-ai')",
            [],
        )?;
        tx.execute_batch(PROVENANCE_SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(27, 'rust-ls091-provenance')",
            [],
        )?;
        tx.execute_batch(SCENE_PACK_SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(28, 'rust-ls094-scene-packs')",
            [],
        )?;
        let dataset_columns = tx
            .prepare("PRAGMA table_info(dataset_samples)")?
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<rusqlite::Result<std::collections::HashSet<_>>>()?;
        for (column, definition) in [
            ("lighting", "TEXT NOT NULL DEFAULT 'unknown'"),
            ("is_hard_negative", "INTEGER NOT NULL DEFAULT 0"),
            ("source_fp_spot_id", "INTEGER"),
        ] {
            if !dataset_columns.contains(column) {
                tx.execute(
                    &format!("ALTER TABLE dataset_samples ADD COLUMN {column} {definition}"),
                    [],
                )?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(29, 'rust-ls095-dataset-metadata')",
            [],
        )?;
        tx.execute_batch(vec::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(30, 'rust-ls096-semantic-index')",
            [],
        )?;
        outbox::migrate(&tx)?;
        tx.execute_batch(recording::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(31, 'rust-ls097-alert-outbox')",
            [],
        )?;
        tx.execute_batch(mcp::SCHEMA)?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(32, 'rust-ls098-mcp-tokens')",
            [],
        )?;
        // v33: consolidate lab rules, remove obsolete tables and rebuild hot indexes.
        lab::migrate_v33(&tx)?;
        tx.execute_batch(
            "DROP TABLE IF EXISTS share_links;
             DROP TABLE IF EXISTS device_access;
             DROP TABLE IF EXISTS devices;
             DROP TABLE IF EXISTS face_consents;
             DELETE FROM event_provenance WHERE event_id NOT IN (SELECT id FROM events);
             DELETE FROM ai_chat_messages WHERE session_id NOT IN (SELECT id FROM ai_chat_sessions);
             DELETE FROM face_event_matches WHERE event_id NOT IN (SELECT id FROM events);
             DELETE FROM folder_images WHERE camera_id NOT IN (SELECT id FROM cameras);
             DELETE FROM compliance_daily WHERE camera_id NOT IN (SELECT id FROM cameras);
             CREATE INDEX IF NOT EXISTS idx_events_camera_id ON events(camera_id, id DESC);
             CREATE INDEX IF NOT EXISTS idx_events_status_id ON events(status, id DESC);
             CREATE INDEX IF NOT EXISTS idx_dataset_samples_status ON dataset_samples(status);
             CREATE INDEX IF NOT EXISTS idx_dataset_samples_source ON dataset_samples(source_type, source_id);
             CREATE INDEX IF NOT EXISTS idx_ai_reports_arch_created ON ai_reports(archived_at, created_at DESC);",
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(33, 'rust-ls105-first-principles')",
            [],
        )?;
        // v34: use only the canonical verdict. Backfill and retire the old columns
        // in the same transaction, so an interrupted migration cannot lose conclusions.
        if event_columns.contains("ai_review") {
            let old_ts = if event_columns.contains("ai_review_ts") {
                "ai_review_ts"
            } else {
                "NULL"
            };
            let old_model = if event_columns.contains("ai_review_model") {
                "ai_review_model"
            } else {
                "NULL"
            };
            tx.execute(
                &format!(
                    "UPDATE events SET vlm_verdict=ai_review,
                       vlm_ts=COALESCE(vlm_ts,{old_ts}), vlm_model=COALESCE(vlm_model,{old_model})
                     WHERE vlm_verdict IS NULL AND ai_review IS NOT NULL"
                ),
                [],
            )?;
        }
        for column in ["ai_review", "ai_review_ts", "ai_review_model"] {
            if event_columns.contains(column) {
                tx.execute(&format!("ALTER TABLE events DROP COLUMN {column}"), [])?;
            }
        }
        tx.execute(
            "INSERT OR IGNORE INTO schema_version VALUES(34, 'rust-vlm-verdict-only')",
            [],
        )?;
        tx.commit()?;
        self.schema_version()
    }

    /// UX3/UX4 优雅关停：WAL checkpoint 回主库（托盘退出/shutdown 语义——
    /// 停 workers 后调用，保证 -wal 文件合并后再退进程）。
    pub fn checkpoint_wal(&self) -> rusqlite::Result<()> {
        self.conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, i64>(0)
            })?;
        Ok(())
    }

    /// Ask the SQLite VFS (not OS environment guesses) where its native VACUUM
    /// will write the transient database. The filename is generated, not opened.
    #[allow(unsafe_code)]
    pub fn sqlite_temporary_dir(&self) -> std::io::Result<std::path::PathBuf> {
        use rusqlite::ffi;
        use std::ffi::CStr;
        use std::{
            io,
            path::{Path, PathBuf},
        };

        let mut name: *mut std::ffi::c_char = std::ptr::null_mut();
        // SAFETY: the connection remains borrowed and its writer is exclusive;
        // this opcode writes a SQLite-allocated NUL-terminated string to char**.
        let status = unsafe {
            ffi::sqlite3_file_control(
                self.conn.handle(),
                c"main".as_ptr(),
                ffi::SQLITE_FCNTL_TEMPFILENAME,
                (&mut name as *mut *mut std::ffi::c_char).cast(),
            )
        };
        if name.is_null() {
            return Err(io::Error::other("SQLite temporary path unavailable"));
        }
        // SAFETY: copy the string before releasing SQLite's allocation.
        let path = unsafe {
            let path = CStr::from_ptr(name).to_str().ok().map(PathBuf::from);
            ffi::sqlite3_free(name.cast());
            path
        };
        if status != ffi::SQLITE_OK {
            return Err(io::Error::other("SQLite temporary path unavailable"));
        }
        path.and_then(|path| path.parent().map(Path::to_path_buf))
            .ok_or_else(|| io::Error::other("invalid SQLite temporary path"))
    }

    pub fn integrity_check(&self) -> rusqlite::Result<String> {
        self.conn
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
    }

    // ---- events ----
    pub fn add_event(&self, ev: &NewEvent) -> rusqlite::Result<i64> {
        self.add_event_with_evidence(ev, EventEvidence::default())
    }

    pub fn add_event_with_evidence(
        &self,
        ev: &NewEvent,
        evidence: EventEvidence,
    ) -> rusqlite::Result<i64> {
        self.add_event_with_provenance(ev, evidence, None)
    }

    pub fn add_event_with_provenance(
        &self,
        ev: &NewEvent,
        evidence: EventEvidence,
        provenance: Option<(&str, &str)>,
    ) -> rusqlite::Result<i64> {
        self.add_event_with_outbox(ev, evidence, provenance, None)
    }

    pub fn add_event_with_outbox(
        &self,
        ev: &NewEvent,
        evidence: EventEvidence,
        provenance: Option<(&str, &str)>,
        dispatch: Option<AlertDispatchKind>,
    ) -> rusqlite::Result<i64> {
        let tx = (evidence.bbox.is_some() || provenance.is_some() || dispatch.is_some())
            .then(|| self.conn.unchecked_transaction())
            .transpose()?;
        let conn = tx.as_deref().unwrap_or(&self.conn);
        let description = ls_core::lab::alarm_description(ev.type_);
        let severity = description.as_ref().map(|_| match ev.level {
            3.. => "critical",
            2 => "warning",
            _ => "notice",
        });
        conn.execute(
            "INSERT INTO events(ts,camera_id,type,level,track_id,detail,snapshot,detections_json,
             snapshot_sha256,episode_id,first_ts,last_ts,duration_s,hit_count,peak_conf,alert_tier,status,
             error_code,severity,confidence_stage,suggestion_tts)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,
             (SELECT first_ts FROM violation_episodes WHERE id=?10),
             (SELECT last_ts FROM violation_episodes WHERE id=?10),
             COALESCE((SELECT duration_s FROM violation_episodes WHERE id=?10),0),
             COALESCE((SELECT hit_count FROM violation_episodes WHERE id=?10),1),
             (SELECT peak_conf FROM violation_episodes WHERE id=?10),
             COALESCE((SELECT alert_tier FROM violation_episodes WHERE id=?10),'alert'),
             CASE WHEN ?3='alert_resolved' THEN 'recorded' ELSE 'new' END,?11,?12,?13,?14)",
            params![ev.ts, ev.camera_id, ev.type_, ev.level, ev.track_id, ev.detail, ev.snapshot,
                    evidence.detections_json, evidence.snapshot_sha256,evidence.episode_id,
                    description.as_ref().map(|value| value.code), severity,
                    description.as_ref().map(|value| value.stage), description.map(|value| value.suggestion)],
        )?;
        let id = conn.last_insert_rowid();
        if let Some(bbox) = evidence.bbox {
            conn.execute(
                "INSERT INTO event_locations(event_id,bbox) VALUES(?,?)",
                params![id, serde_json::json!(bbox).to_string()],
            )?;
        }
        if let Some((hash, settings)) = provenance {
            conn.execute(
                "INSERT OR IGNORE INTO provenance_snapshots(hash,settings) VALUES(?,?)",
                params![hash, settings],
            )?;
            conn.execute(
                "INSERT INTO event_provenance(event_id,hash) VALUES(?,?)",
                params![id, hash],
            )?;
        }
        if let Some(kind) = dispatch {
            outbox::enqueue(conn, id, kind)?;
        }
        if let Some(tx) = tx {
            tx.commit()?;
        }
        Ok(id)
    }

    pub fn event_provenance(&self, id: i64) -> rusqlite::Result<Option<(String, String)>> {
        self.conn.query_row(
            "SELECT p.hash,p.settings FROM event_provenance e JOIN provenance_snapshots p USING(hash) WHERE e.event_id=?",
            [id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional()
    }

    pub fn add_check_event(
        &self,
        camera_id: i64,
        kind: &str,
        detail: &str,
        ts: &str,
        snapshot: Option<&str>,
    ) -> rusqlite::Result<i64> {
        self.add_check_event_with_digest(camera_id, kind, detail, ts, snapshot, None)
    }

    pub fn add_check_event_with_digest(
        &self,
        camera_id: i64,
        kind: &str,
        detail: &str,
        ts: &str,
        snapshot: Option<&str>,
        digest: Option<&str>,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO events(ts,camera_id,type,level,track_id,detail,status,snapshot,snapshot_sha256)
             VALUES(?,?,?,0,0,?,'recorded',?,?)",
            params![ts, camera_id, kind, detail, snapshot, digest],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn check_image_path(&self, event_id: i64) -> rusqlite::Result<Option<String>> {
        use rusqlite::OptionalExtension;
        self.conn
            .query_row(
                "SELECT f.path FROM photo_check_images p JOIN folder_images f ON f.id=p.image_id
             JOIN events e ON e.id=p.event_id AND e.camera_id=f.camera_id
             WHERE e.id=? AND e.type='photo_check'",
                [event_id],
                |row| row.get(0),
            )
            .optional()
    }

    /// 今日事件按级别计数（RA2 对齐 Python today_event_counts：本地日 ts 前缀
    /// 匹配——SQLite `localtime` 取 OS 时区，与 Python datetime.now() 同口径）。
    pub fn today_event_counts(&self) -> rusqlite::Result<Vec<(i64, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT level, COUNT(*) n FROM events \
             WHERE ts LIKE date('now','localtime') || '%' GROUP BY level",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// 今日已处置告警数。
    pub fn count_events_today_handled(&self) -> rusqlite::Result<i64> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM events \
             WHERE ts LIKE date('now','localtime') || '%' AND status NOT IN ('new','recorded')",
            [],
            |r| r.get(0),
        )
    }

    /// 投递行计数（RA2 对齐 Python delivery_counts）：(pending, failed, ok)。
    pub fn delivery_counts(&self) -> rusqlite::Result<(i64, i64, i64)> {
        let mut stmt = self
            .conn
            .prepare("SELECT status, COUNT(*) FROM alert_deliveries GROUP BY status")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        let mut d = std::collections::BTreeMap::new();
        for r in rows {
            let (k, v) = r?;
            d.insert(k, v);
        }
        Ok((
            d.get("pending").copied().unwrap_or(0),
            d.get("failed").copied().unwrap_or(0),
            d.get("ok").copied().unwrap_or(0),
        ))
    }

    /// 事件视频回填（RA1.1，对齐 Python store.set_event_video：存 data_dir
    /// 相对路径，serve_event_media 用 data_dir.join 解析）。
    pub fn set_event_video(&self, eid: i64, path: &str) -> rusqlite::Result<()> {
        self.conn
            .execute("UPDATE events SET video=? WHERE id=?", params![path, eid])?;
        Ok(())
    }

    /// UX2 cascade：VLM 复核判定回填（verdict 为完整判定 JSON；verdict=NULL
    /// 语义=未复核）。vlm_ts ISO 时间由调用方生成。
    pub fn set_event_vlm(&self, eid: i64, verdict_json: &str, ts: &str) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET vlm_verdict=?, vlm_ts=? WHERE id=?",
            params![verdict_json, ts, eid],
        )?;
        Ok(())
    }

    /// Finish a review once and return the event's level and detail at that instant.
    pub fn finish_event_vlm(
        &self,
        eid: i64,
        verdict: &str,
        ts: &str,
        suppressed: bool,
        dispatch_after_review: bool,
    ) -> rusqlite::Result<Option<(i64, String)>> {
        let tx = self.conn.unchecked_transaction()?;
        let updated = tx
            .query_row(
                "UPDATE events SET vlm_verdict=?1,vlm_ts=?2,vlm_suppressed=?3,
                   vlm_model=CASE WHEN json_valid(?1) THEN COALESCE(json_extract(?1,'$.model'),vlm_model) ELSE vlm_model END,
                   vlm_prompt_hash=CASE WHEN json_valid(?1) THEN COALESCE(json_extract(?1,'$.prompt_hash'),vlm_prompt_hash) ELSE vlm_prompt_hash END
                 WHERE id=? AND vlm_verdict IS NULL RETURNING level,detail",
                params![verdict, ts, suppressed, eid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        if updated.is_some() && dispatch_after_review {
            outbox::resolve_review(&tx, eid, suppressed)?;
        }
        tx.commit()?;
        Ok(updated)
    }

    /// UX2 cascade：VLM 明确否定且 on_negative=suppress → 标记抑制（不投递）。
    pub fn set_event_vlm_suppressed(&self, eid: i64) -> rusqlite::Result<()> {
        self.conn
            .execute("UPDATE events SET vlm_suppressed=1 WHERE id=?", [eid])?;
        Ok(())
    }

    pub fn events(
        &self,
        limit: i64,
        offset: i64,
        camera_id: Option<i64>,
        status: Option<&str>,
    ) -> rusqlite::Result<Vec<Event>> {
        self.events_scoped(limit, offset, camera_id, status, None)
    }

    pub fn events_scoped(
        &self,
        limit: i64,
        offset: i64,
        camera_id: Option<i64>,
        status: Option<&str>,
        allowed_cameras: Option<&[i64]>,
    ) -> rusqlite::Result<Vec<Event>> {
        self.events_query(&EventsFilter {
            limit,
            offset,
            camera_id,
            status,
            allowed_cameras,
            ..Default::default()
        })
    }

    pub fn event_by_id(&self, id: i64) -> rusqlite::Result<Option<Event>> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {EVENT_COLUMNS} FROM events WHERE id=?"))?;
        let mut rows = stmt.query_map(params![id], map_event)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    pub fn count_events(&self) -> rusqlite::Result<i64> {
        self.conn
            .query_row("SELECT COUNT(*) FROM events", [], |r| r.get(0))
    }

    pub fn set_event_status(
        &self,
        id: i64,
        status: &str,
        handled_by: Option<&str>,
        handled_ts: Option<&str>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE events SET status=?, handled_by=?, handled_ts=? WHERE id=?",
            params![status, handled_by, handled_ts, id],
        )
    }

    pub fn delete_events_older_than(&self, cutoff: &str) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM events WHERE ts < ?", params![cutoff])
    }

    // ---- cameras ----
    fn camera_query(&self, suffix: &str) -> rusqlite::Result<rusqlite::Statement<'_>> {
        let fields =
            "id,name,source,type,status,COALESCE(group_name,''),COALESCE(analyzer,'python')";
        self.conn
            .prepare(&format!(
                "SELECT {fields},analysis_source,analysis_shared FROM cameras {suffix}"
            ))
            .or_else(|error| {
                if error.to_string().starts_with("no such column: analysis_") {
                    self.conn
                        .prepare(&format!("SELECT {fields},'',0 FROM cameras {suffix}"))
                } else {
                    Err(error)
                }
            })
    }

    pub fn cameras(&self) -> rusqlite::Result<Vec<Camera>> {
        let mut stmt = self.camera_query("ORDER BY id")?;
        let rows = stmt.query_map([], Camera::from_row)?;
        rows.collect()
    }

    pub fn camera(&self, id: i64) -> rusqlite::Result<Option<Camera>> {
        let mut stmt = self.camera_query("WHERE id=?")?;
        use rusqlite::OptionalExtension;
        stmt.query_row([id], Camera::from_row).optional()
    }

    pub fn set_camera_analysis_source(
        &self,
        id: i64,
        source: &str,
        shared: bool,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE cameras SET analysis_source=?,analysis_shared=? WHERE id=? AND type='rtsp'",
            params![source, shared, id],
        )
    }

    pub fn set_event_vision_source(
        &self,
        eid: i64,
        model: &str,
        prompt_hash: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE events SET vlm_model=?,vlm_prompt_hash=? WHERE id=?",
            params![model, prompt_hash, eid],
        )?;
        Ok(())
    }

    pub fn set_camera_status(&self, id: i64, status: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE cameras SET status=? WHERE id=?",
            params![status, id],
        )
    }

    /// L3 控制面：新增摄像头（列/默认值与历史 schema 兼容；新相机默认本地检测）
    pub fn conn_add_camera(&self, name: &str, source: &str, type_: &str) -> rusqlite::Result<i64> {
        self.add_camera_with_sources(name, source, type_, "", "")
    }

    pub fn add_camera_with_sources(
        &self,
        name: &str,
        source: &str,
        type_: &str,
        group: &str,
        analysis_source: &str,
    ) -> rusqlite::Result<i64> {
        if analysis_source.is_empty() {
            self.conn.execute(
                "INSERT INTO cameras(name,source,type,group_name,analyzer) VALUES(?,?,?,?,'default')",
                params![name, source, type_, group],
            )?;
        } else {
            self.conn.execute(
                "INSERT INTO cameras(name,source,type,group_name,analysis_source,analyzer)
                 VALUES(?,?,?,?,?,'default')",
                params![name, source, type_, group, analysis_source],
            )?;
        }
        Ok(self.conn.last_insert_rowid())
    }

    // ---- 配置（供 L3 控制面读） ----
    pub fn zones(&self, camera_id: i64) -> rusqlite::Result<Vec<(i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,name,polygon FROM zones WHERE camera_id=? ORDER BY id")?;
        let rows = stmt.query_map(params![camera_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        rows.collect()
    }

    pub fn rules(&self, camera_id: i64) -> rusqlite::Result<Vec<RuleRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,behavior,COALESCE(zone_id,0),time_start,time_end,COALESCE(cooldown_s,0) FROM rules WHERE camera_id=? AND enabled=1")?;
        let rows = stmt.query_map(params![camera_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })?;
        rows.collect()
    }

    // ---- 投递记录（L2 ls-dispatch 复用） ----
    pub fn add_delivery(&self, event_id: i64, channel: &str) -> rusqlite::Result<i64> {
        let now = chrono_now();
        self.conn.execute(
            "INSERT INTO alert_deliveries(event_id,channel,status,attempts,updated_ts) VALUES(?,?,'pending',0,?)",
            params![event_id, channel, now])?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_delivery(
        &self,
        id: i64,
        status: &str,
        attempts: i64,
        error: Option<&str>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE alert_deliveries SET status=?, attempts=?, last_error=?, updated_ts=? WHERE id=?",
            params![status, attempts, error, chrono_now(), id],
        )
    }
}

// ==== 控制面（L3）公共类型与 SQL 聚合结构 ====

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsSummarySql {
    pub total: i64,
    pub unhandled: i64,
    pub acked: i64,
    pub resolved: i64,
    pub false_positive: i64,
    pub by_type: std::collections::BTreeMap<String, i64>,
    pub by_level: std::collections::BTreeMap<String, i64>,
    pub by_camera: std::collections::BTreeMap<String, i64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct StatsQualitySql {
    pub total: i64,
    pub handled: i64,
    pub unhandled: i64,
    pub confirmed: i64,
    pub false_positive: i64,
    pub ai_true: i64,
    pub ai_false: i64,
    pub ai_uncertain: i64,
    pub avg_handle_s: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AlertsStatusCounts {
    pub total: i64,
    pub ok: i64,
    pub pending: i64,
    pub retrying: i64,
    pub failed: i64,
    pub dead_letter: i64,
    pub by_channel: std::collections::BTreeMap<String, (i64, i64)>,
}

fn append_camera_scope(
    sql: &mut String,
    args: &mut Vec<Box<dyn rusqlite::ToSql>>,
    scope: Option<&[i64]>,
) {
    if let Some(ids) = scope {
        if ids.is_empty() {
            sql.push_str(" AND 0");
            return;
        }
        sql.push_str(" AND camera_id IN (");
        sql.push_str(&vec!["?"; ids.len()].join(","));
        sql.push(')');
        args.extend(
            ids.iter()
                .map(|id| Box::new(*id) as Box<dyn rusqlite::ToSql>),
        );
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct AuditRow {
    pub id: i64,
    pub ts: String,
    pub request_id: Option<String>,
    pub actor: Option<String>,
    pub action: String,
    pub target: Option<String>,
    pub status_code: Option<i64>,
    pub detail: Option<String>,
}

/// 待重试投递：(delivery_id, event_id, channel, attempts)
pub type RetryableDelivery = (i64, i64, String, i64, bool);
/// 单条投递：(event_id, status, attempts, last_error)
pub type DeliveryRow = (i64, String, i64, Option<String>);

#[derive(Debug, Clone, Serialize)]
pub struct Delivery {
    pub id: i64,
    pub event_id: i64,
    pub channel: String,
    pub status: String,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub updated_ts: Option<String>,
    pub receipt_code: Option<i64>,
    pub latency_ms: Option<i64>,
    pub delivered_ts: Option<String>,
}

/// LS-054：数据飞轮样本（人工标注工作台）。
#[derive(Debug, Clone, Serialize)]
pub struct DatasetSample {
    pub id: i64,
    pub source_type: String,
    pub source_id: String,
    pub camera_id: Option<i64>,
    pub image_path: String,
    pub width: i64,
    pub height: i64,
    pub status: String,
    pub boxes_json: String,
    pub created_at: String,
    pub updated_at: String,
    pub lighting: String,
    pub is_hard_negative: bool,
    pub source_fp_spot_id: Option<i64>,
}

impl DatasetSample {
    const COLUMNS: &'static str = "id,source_type,source_id,camera_id,image_path,width,height,\
        COALESCE(status,'pending'),boxes_json,created_at,updated_at,lighting,is_hard_negative,source_fp_spot_id";

    fn from_row(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            source_type: row.get(1)?,
            source_id: row.get(2)?,
            camera_id: row.get(3)?,
            image_path: row.get(4)?,
            width: row.get(5)?,
            height: row.get(6)?,
            status: row.get(7)?,
            boxes_json: row.get(8)?,
            created_at: row.get(9)?,
            updated_at: row.get(10)?,
            lighting: row.get(11)?,
            is_hard_negative: row.get(12)?,
            source_fp_spot_id: row.get(13)?,
        })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Silence {
    pub id: i64,
    pub scope: String,
    pub target: Option<String>,
    pub reason: Option<String>,
    pub created_ts: String,
    pub until_ts: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct CalendarRow {
    pub date: String,
    pub mode: String,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Template {
    pub id: i64,
    pub name: String,
    pub config_json: String,
    pub created_ts: Option<String>,
    pub updated_ts: Option<String>,
}

/// 事件列表过滤（R2-309：与 Python `GET /api/events` 同参数口径）
#[derive(Default)]
pub struct EventsFilter<'a> {
    pub camera_id: Option<i64>,
    pub zone_id: Option<i64>,
    pub status: Option<&'a str>,
    pub level: Option<i64>,
    pub type_: Option<&'a str>,
    pub category: Option<&'a str>,
    pub start_ts: Option<&'a str>,
    pub end_ts: Option<&'a str>,
    pub search: Option<&'a str>,
    pub ai_verdict: Option<&'a str>,
    pub allowed_cameras: Option<&'a [i64]>,
    pub limit: i64,
    pub offset: i64,
}

impl EventsFilter<'_> {
    fn conditions(&self) -> (String, Vec<Box<dyn rusqlite::ToSql>>) {
        let mut sql = String::from(" WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        match self.category {
            Some("check") => {
                sql.push_str(" AND ");
                sql.push_str(CHECK_EVENTS_SQL);
            }
            Some("recovery") => sql.push_str(" AND type='alert_resolved'"),
            Some("alert") => {
                sql.push_str(" AND ");
                sql.push_str(ALERT_EVENTS_SQL);
            }
            _ => {}
        }
        if let Some(v) = self.camera_id {
            sql.push_str(" AND camera_id=?");
            args.push(Box::new(v));
        }
        if let Some(v) = self.zone_id {
            sql.push_str(&format!(" AND COALESCE(({EVENT_ZONE_SQL}),0)=?"));
            args.push(Box::new(v));
        }
        if let Some(v) = self.level {
            sql.push_str(" AND level=?");
            args.push(Box::new(v));
        }
        for (condition, value) in [
            (" AND COALESCE(status,'new')=?", self.status),
            (" AND type=?", self.type_),
            (" AND ts>=?", self.start_ts),
        ] {
            if let Some(value) = value {
                sql.push_str(condition);
                args.push(Box::new(value.to_owned()));
            }
        }
        if let Some(v) = self.end_ts {
            if v.len() == 10 {
                sql.push_str(" AND ts < date(?, '+1 day')");
                args.push(Box::new(v.to_owned()));
            } else {
                sql.push_str(" AND ts<=?");
                args.push(Box::new(v.to_owned()));
            }
        }
        if let Some(search) = self.search {
            sql.push_str(
                " AND (instr(lower(detail), lower(?))>0 OR instr(lower(type), lower(?))>0)",
            );
            args.extend([
                Box::new(search.to_owned()) as Box<dyn rusqlite::ToSql>,
                Box::new(search.to_owned()),
            ]);
        }
        if let Some(verdict) = self.ai_verdict {
            sql.push_str(" AND ");
            sql.push_str(AI_VERDICT_SQL);
            sql.push_str("=?");
            args.push(Box::new(verdict.to_owned()));
        }
        append_camera_scope(&mut sql, &mut args, self.allowed_cameras);
        (sql, args)
    }
}

/// 统计聚合行（Python `_EMPTY` 同形：total/l1/l2/l3 + 按类型计数）
/// Inclusive civil-day window shared by daily aggregates and CSV exports.
#[derive(Clone, Copy)]
pub struct DailyWindow {
    first: ls_core::time::DateTime,
    last: ls_core::time::DateTime,
}

impl DailyWindow {
    pub const MAX_DAYS: i64 = 90;
    const DAY_MS: i64 = 86_400_000;

    pub fn recent(days: i64) -> Self {
        let today = ls_core::time::local_now_civil().date().at(0, 0, 0, 0);
        let first =
            ls_core::time::add_millis(today, -(days.clamp(1, Self::MAX_DAYS) - 1) * Self::DAY_MS);
        Self { first, last: today }
    }

    pub fn between(first: &str, last: &str) -> Option<Self> {
        let parse = |text: &str| {
            if text.len() != 10 {
                return None;
            }
            ls_core::time::parse_local_datetime(&format!("{text}T00:00:00"))
                .filter(|date| ls_core::time::format_date(*date) == text)
        };
        let first = parse(first)?;
        let last = parse(last)?;
        let elapsed_seconds = first.duration_until(last).as_secs();
        let after_last = ls_core::time::add_millis(last, Self::DAY_MS);
        (first <= last
            && elapsed_seconds < Self::MAX_DAYS * (Self::DAY_MS / 1_000)
            && after_last > last)
            .then_some(Self { first, last })
    }

    pub fn dates(self) -> (String, String) {
        (
            ls_core::time::format_date(self.first),
            ls_core::time::format_date(self.last),
        )
    }
}

pub type AggRow = std::collections::BTreeMap<String, i64>;

fn agg_rows(rows: Vec<(String, i64, String, i64)>) -> std::collections::BTreeMap<String, AggRow> {
    let mut out: std::collections::BTreeMap<String, AggRow> = Default::default();
    for (key, level, type_, n) in rows {
        let row = out.entry(key).or_insert_with(|| {
            let mut m = AggRow::new();
            m.insert("total".into(), 0);
            m.insert("l1".into(), 0);
            m.insert("l2".into(), 0);
            m.insert("l3".into(), 0);
            m
        });
        *row.entry("total".into()).or_insert(0) += n;
        *row.entry(format!("l{}", level)).or_insert(0) += n;
        *row.entry(type_).or_insert(0) += n;
    }
    out
}

impl Store {
    // ---- cameras（写扩展） ----
    pub fn delete_camera(&self, id: i64) -> rusqlite::Result<usize> {
        // 级联清理摄像头附属规则/区域/遮罩/误报点/图片记录/合规日统计与遗留设置键
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        tx.execute("DELETE FROM rules WHERE camera_id=?", params![id])?;
        tx.execute("DELETE FROM zones WHERE camera_id=?", params![id])?;
        tx.execute("DELETE FROM camera_masks WHERE camera_id=?", [id])?;
        tx.execute("DELETE FROM fp_spots WHERE camera_id=?", [id])?;
        tx.execute("DELETE FROM folder_images WHERE camera_id=?", [id])?;
        tx.execute("DELETE FROM compliance_daily WHERE camera_id=?", [id])?;
        tx.execute(
            "DELETE FROM app_settings WHERE key=?",
            [format!("capture.backend.{id}")],
        )?;
        let deleted = tx.execute("DELETE FROM cameras WHERE id=?", params![id])?;
        tx.commit()?;
        Ok(deleted)
    }

    pub fn set_camera_group(&self, id: i64, group: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE cameras SET group_name=? WHERE id=?",
            params![group, id],
        )
    }

    pub fn set_camera_analyzer(&self, id: i64, analyzer: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE cameras SET analyzer=? WHERE id=?",
            params![analyzer, id],
        )
    }

    pub fn camera_groups(&self) -> rusqlite::Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT COALESCE(group_name,'') FROM cameras WHERE COALESCE(group_name,'')<>'' ORDER BY 1")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect()
    }

    // ---- zones ----
    pub fn zones_all(&self) -> rusqlite::Result<Vec<(i64, i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,camera_id,name,polygon FROM zones ORDER BY camera_id,id")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect()
    }

    pub fn add_zone(
        &self,
        camera_id: i64,
        name: &str,
        polygon_json: &str,
    ) -> rusqlite::Result<i64> {
        self.add_zone_spatial(camera_id, name, polygon_json, ZoneSpatial::NEW_ZONE)
    }

    pub fn zones_spatial(&self, camera_id: Option<i64>) -> rusqlite::Result<Vec<StoredZone>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,camera_id,name,polygon,anchor_mode,margin_px,leave_grace_frames
             FROM zones WHERE (?1 IS NULL OR camera_id=?1) ORDER BY camera_id,id",
        )?;
        let rows = stmt.query_map([camera_id], |row| {
            let anchor: String = row.get(4)?;
            Ok(StoredZone {
                id: row.get(0)?,
                camera_id: row.get(1)?,
                name: row.get(2)?,
                polygon: row.get(3)?,
                spatial: ZoneSpatial {
                    anchor_mode: AnchorMode::from_name(&anchor).unwrap_or_default(),
                    margin_px: row.get(5)?,
                    leave_grace_frames: row.get(6)?,
                },
            })
        })?;
        rows.collect()
    }

    pub fn add_zone_spatial(
        &self,
        camera_id: i64,
        name: &str,
        polygon_json: &str,
        spatial: ZoneSpatial,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO zones(camera_id,name,polygon,anchor_mode,margin_px,leave_grace_frames)
             VALUES(?,?,?,?,?,?)",
            params![
                camera_id,
                name,
                polygon_json,
                spatial.anchor_mode.as_str(),
                spatial.margin_px,
                spatial.leave_grace_frames
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn delete_zone(&self, id: i64) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM zones WHERE id=?", params![id])
    }

    pub fn update_zone_spatial(
        &self,
        id: i64,
        polygon: Option<&str>,
        anchor: Option<AnchorMode>,
        margin_px: Option<u32>,
        leave_grace_frames: Option<u32>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE zones SET polygon=COALESCE(?,polygon),anchor_mode=COALESCE(?,anchor_mode),
             margin_px=COALESCE(?,margin_px),leave_grace_frames=COALESCE(?,leave_grace_frames) WHERE id=?",
            params![polygon, anchor.map(AnchorMode::as_str), margin_px, leave_grace_frames, id],
        )
    }

    // ---- rules ----
    pub fn rules_all(&self) -> rusqlite::Result<Vec<RuleFullRow>> {
        // RA1.1（ADR-0011）：补选 days_of_week——Python store.rules 读该列
        // （weekday/时段过滤依赖它），原缺口会让时段规则周末误触发（静默差异）。
        // RA4.2（退役批）：补选 holiday_only——pipeline.holiday_allowed 消费。
        let mut stmt = self.conn.prepare(
            "SELECT id,camera_id,zone_id,behavior,level,COALESCE(cooldown_s,0),time_start,time_end,
             COALESCE(threshold,0),enabled,days_of_week,holiday_only,grace_s,warn_ratio
             FROM rules ORDER BY camera_id,id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
                r.get(7)?,
                r.get(8)?,
                r.get(9)?,
                r.get(10)?,
                r.get::<_, i64>(11)? != 0,
                r.get(12)?,
                r.get(13)?,
            ))
        })?;
        rows.collect()
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_rule(
        &self,
        camera_id: i64,
        zone_id: Option<i64>,
        behavior: &str,
        level: i64,
        cooldown_s: i64,
        time_start: Option<&str>,
        time_end: Option<&str>,
        threshold: i64,
        enabled: bool,
    ) -> rusqlite::Result<i64> {
        self.add_rule_with_schedule(
            camera_id,
            zone_id,
            behavior,
            level,
            cooldown_s,
            time_start,
            time_end,
            threshold,
            enabled,
            Some("1,2,3,4,5,6,7"),
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_rule_with_schedule(
        &self,
        camera_id: i64,
        zone_id: Option<i64>,
        behavior: &str,
        level: i64,
        cooldown_s: i64,
        time_start: Option<&str>,
        time_end: Option<&str>,
        threshold: i64,
        enabled: bool,
        days_of_week: Option<&str>,
        holiday_only: bool,
    ) -> rusqlite::Result<i64> {
        let dow = days_of_week
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "0")
            .unwrap_or("1,2,3,4,5,6,7");
        self.conn.execute(
            "INSERT INTO rules(camera_id,zone_id,behavior,level,cooldown_s,time_start,time_end,threshold,enabled,days_of_week,holiday_only) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            params![
                camera_id,
                zone_id,
                behavior,
                level,
                cooldown_s,
                time_start,
                time_end,
                threshold,
                enabled as i64,
                dow,
                holiday_only as i64
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn delete_rule(&self, id: i64) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM rules WHERE id=?", params![id])
    }

    // ---- events（过滤 / 批量处置） ----
    pub fn events_query(&self, f: &EventsFilter<'_>) -> rusqlite::Result<Vec<Event>> {
        let (conditions, mut args) = f.conditions();
        args.push(Box::new(f.limit));
        args.push(Box::new(f.offset));
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events{conditions} ORDER BY id DESC LIMIT ? OFFSET ?"
        ))?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), map_event)?;
        rows.collect()
    }

    pub fn events_query_count(&self, filter: &EventsFilter<'_>) -> rusqlite::Result<i64> {
        let (conditions, args) = filter.conditions();
        self.conn.query_row(
            &format!("SELECT COUNT(*) FROM events{conditions}"),
            rusqlite::params_from_iter(args),
            |row| row.get(0),
        )
    }

    pub fn latest_event_id(&self, cameras: Option<&[i64]>) -> rusqlite::Result<i64> {
        let mut sql = "SELECT COALESCE(MAX(id),0) FROM events WHERE 1=1".to_string();
        let mut args = Vec::new();
        append_camera_scope(&mut sql, &mut args, cameras);
        self.conn
            .query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))
    }

    pub fn event_replay_state(
        &self,
        since: Option<i64>,
        cameras: Option<&[i64]>,
    ) -> rusqlite::Result<(i64, bool)> {
        let transaction = self.conn.unchecked_transaction()?;
        let latest = self.latest_event_id(cameras)?;
        let history_reset = if let Some(id) = since.filter(|id| *id > 0) {
            let mut sql = "SELECT EXISTS(SELECT 1 FROM events WHERE id=?".to_string();
            let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(id)];
            append_camera_scope(&mut sql, &mut args, cameras);
            sql.push(')');
            let visible: bool =
                transaction.query_row(&sql, rusqlite::params_from_iter(args), |row| row.get(0))?;
            !visible
        } else {
            false
        };
        transaction.commit()?;
        Ok((latest, history_reset))
    }

    pub fn events_after_id(
        &self,
        id: i64,
        cameras: Option<&[i64]>,
        limit: i64,
    ) -> rusqlite::Result<Vec<Event>> {
        let mut sql = format!("SELECT {EVENT_COLUMNS} FROM events WHERE id>?");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(id)];
        append_camera_scope(&mut sql, &mut args, cameras);
        sql.push_str(" ORDER BY id ASC LIMIT ?");
        args.push(Box::new(limit));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(args), map_event)?;
        rows.collect()
    }

    pub fn bulk_status(
        &self,
        ids: &[i64],
        status: &str,
        handled_by: &str,
    ) -> rusqlite::Result<usize> {
        let mut n = 0;
        for id in ids {
            n += self.conn.execute(
                "UPDATE events SET status=?, handled_by=?, handled_ts=? WHERE id=?",
                params![status, handled_by, chrono_now(), id],
            )?;
        }
        Ok(n)
    }

    pub fn count_events_by(
        &self,
        camera_id: Option<i64>,
        level: Option<i64>,
        status: Option<&str>,
        start_ts: Option<&str>,
        end_ts: Option<&str>,
    ) -> rusqlite::Result<i64> {
        let mut sql = String::from("SELECT COUNT(*) FROM events WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(v) = camera_id {
            sql.push_str(" AND camera_id=?");
            args.push(Box::new(v));
        }
        if let Some(v) = level {
            sql.push_str(" AND level=?");
            args.push(Box::new(v));
        }
        if let Some(v) = status {
            let st = if v == "unhandled" { "new" } else { v };
            sql.push_str(" AND COALESCE(status,'new')=?");
            args.push(Box::new(st.to_string()));
        }
        if let Some(v) = start_ts {
            sql.push_str(" AND ts>=?");
            args.push(Box::new(v.to_string()));
        }
        if let Some(v) = end_ts {
            sql.push_str(" AND ts<=?");
            args.push(Box::new(v.to_string()));
        }
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        self.conn.query_row(&sql, vals.as_slice(), |r| r.get(0))
    }

    // ---- SQL 聚合统计与批量事务（零全表拉内存） ----
    pub fn stats_summary_sql(
        &self,
        since_ts: Option<&str>,
        camera_id: Option<i64>,
    ) -> rusqlite::Result<StatsSummarySql> {
        let mut out = StatsSummarySql::default();
        let (total, unhandled, acked, resolved, false_positive): (i64, i64, i64, i64, i64) =
            self.conn.query_row(
                &format!(
                    "SELECT COUNT(*),
                            COALESCE(SUM(CASE WHEN COALESCE(status,'new')='new' THEN 1 ELSE 0 END),0),
                            COALESCE(SUM(CASE WHEN status='acked' THEN 1 ELSE 0 END),0),
                            COALESCE(SUM(CASE WHEN status='resolved' THEN 1 ELSE 0 END),0),
                            COALESCE(SUM(CASE WHEN status='false_positive' THEN 1 ELSE 0 END),0)
                     FROM events WHERE {ALERT_EVENTS_SQL}
                       AND (?1 IS NULL OR ts>=?1) AND (?2 IS NULL OR camera_id=?2)"
                ),
                params![since_ts, camera_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        out.total = total;
        out.unhandled = unhandled;
        out.acked = acked;
        out.resolved = resolved;
        out.false_positive = false_positive;
        let mut st = self.conn.prepare(&format!(
            "SELECT type, COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL}
               AND (?1 IS NULL OR ts>=?1) AND (?2 IS NULL OR camera_id=?2) GROUP BY type"
        ))?;
        for row in st.query_map(params![since_ts, camera_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (k, v) = row?;
            out.by_type.insert(k, v);
        }
        let mut st = self.conn.prepare(&format!(
            "SELECT CAST(level AS TEXT), COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL}
               AND (?1 IS NULL OR ts>=?1) AND (?2 IS NULL OR camera_id=?2) GROUP BY level"
        ))?;
        for row in st.query_map(params![since_ts, camera_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (k, v) = row?;
            out.by_level.insert(k, v);
        }
        let mut st = self.conn.prepare(&format!(
            "SELECT CAST(camera_id AS TEXT), COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL}
               AND (?1 IS NULL OR ts>=?1) AND (?2 IS NULL OR camera_id=?2) GROUP BY camera_id"
        ))?;
        for row in st.query_map(params![since_ts, camera_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })? {
            let (k, v) = row?;
            out.by_camera.insert(k, v);
        }
        Ok(out)
    }

    pub fn stats_quality_sql(
        &self,
        since_ts: &str,
        camera_id: Option<i64>,
    ) -> rusqlite::Result<StatsQualitySql> {
        self.conn.query_row(
            &format!(
                "SELECT COUNT(*),
                        COALESCE(SUM(CASE WHEN COALESCE(status,'new')<>'new' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN COALESCE(status,'new')='new' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status IN ('acked','resolved') THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN status='false_positive' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN ({AI_VERDICT_SQL})='likely_true' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN ({AI_VERDICT_SQL})='likely_false' THEN 1 ELSE 0 END),0),
                        COALESCE(SUM(CASE WHEN ({AI_VERDICT_SQL})='uncertain' THEN 1 ELSE 0 END),0),
                        AVG(CASE WHEN handled_ts IS NOT NULL AND ts IS NOT NULL
                            THEN MAX(0.0, (julianday(handled_ts)-julianday(ts))*86400.0) END)
                 FROM events WHERE {ALERT_EVENTS_SQL}
                   AND ts>=?1 AND (?2 IS NULL OR camera_id=?2)"
            ),
            params![since_ts, camera_id],
            |r| {
                Ok(StatsQualitySql {
                    total: r.get(0)?,
                    handled: r.get(1)?,
                    unhandled: r.get(2)?,
                    confirmed: r.get(3)?,
                    false_positive: r.get(4)?,
                    ai_true: r.get(5)?,
                    ai_false: r.get(6)?,
                    ai_uncertain: r.get(7)?,
                    avg_handle_s: r.get(8)?,
                })
            },
        )
    }

    pub fn alerts_status_counts_sql(&self) -> rusqlite::Result<AlertsStatusCounts> {
        let mut out = AlertsStatusCounts::default();
        let mut st = self.conn.prepare(
            "SELECT COALESCE(channel,''), COALESCE(status,'pending'), COUNT(*)
             FROM alert_deliveries GROUP BY channel, status",
        )?;
        for row in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (ch, status, n) = row?;
            out.total += n;
            let entry = out.by_channel.entry(ch).or_insert((0, 0));
            match status.as_str() {
                "ok" | "sent" => {
                    out.ok += n;
                    entry.0 += n;
                }
                "pending" => out.pending += n,
                "retry" | "retrying" => out.retrying += n,
                "dead_letter" => {
                    out.dead_letter += n;
                    entry.1 += n;
                }
                _ => {
                    out.failed += n;
                    entry.1 += n;
                }
            }
        }
        Ok(out)
    }

    pub fn set_events_status_bulk(
        &self,
        ids: &[i64],
        status: &str,
        actor: &str,
        ts: &str,
    ) -> rusqlite::Result<(usize, usize)> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut updated = 0usize;
        let mut missing = 0usize;
        {
            let mut stmt = tx.prepare_cached(
                "UPDATE events SET status=?1, handled_by=?2, handled_ts=?3 WHERE id=?4",
            )?;
            for &id in ids {
                if stmt.execute(params![status, actor, ts, id])? > 0 {
                    updated += 1;
                } else {
                    missing += 1;
                }
            }
        }
        tx.commit()?;
        Ok((updated, missing))
    }

    // ---- 审计（任务87） ----
    #[allow(clippy::too_many_arguments)]
    pub fn audit_add(
        &self,
        ts: &str,
        request_id: &str,
        actor: &str,
        action: &str,
        target: Option<&str>,
        status_code: i64,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO audit_log(ts,request_id,actor,action,target,status_code) VALUES(?,?,?,?,?,?)",
            params![ts, request_id, actor, action, target, status_code],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn audit_list(
        &self,
        limit: i64,
        offset: i64,
        action: Option<&str>,
        actor: Option<&str>,
    ) -> rusqlite::Result<(Vec<AuditRow>, i64)> {
        let mut where_sql = String::new();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(a) = action {
            where_sql.push_str(" AND action LIKE ?");
            args.push(Box::new(format!("{a}%")));
        }
        if let Some(a) = actor {
            where_sql.push_str(" AND actor=?");
            args.push(Box::new(a.to_string()));
        }
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let total: i64 = self.conn.query_row(
            &format!("SELECT COUNT(*) FROM audit_log WHERE 1=1{where_sql}"),
            vals.as_slice(),
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT id,ts,request_id,actor,action,target,status_code,detail FROM audit_log WHERE 1=1{where_sql} ORDER BY id DESC LIMIT ? OFFSET ?"))?;
        // rusqlite 参数不能复用同一绑定缓冲，重新构造一次
        let mut args2: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(a) = action {
            args2.push(Box::new(format!("{a}%")));
        }
        if let Some(a) = actor {
            args2.push(Box::new(a.to_string()));
        }
        args2.push(Box::new(limit));
        args2.push(Box::new(offset));
        let vals2: Vec<&dyn rusqlite::ToSql> = args2.iter().map(|a| a.as_ref()).collect();
        let rows = stmt.query_map(vals2.as_slice(), |r| {
            Ok(AuditRow {
                id: r.get(0)?,
                ts: r.get(1)?,
                request_id: r.get(2)?,
                actor: r.get(3)?,
                action: r.get(4)?,
                target: r.get(5)?,
                status_code: r.get(6)?,
                detail: r.get(7)?,
            })
        })?;
        Ok((rows.collect::<Result<Vec<_>, _>>()?, total))
    }

    // ---- 投递记录 ----
    pub fn deliveries(&self, status: Option<&str>, limit: i64) -> rusqlite::Result<Vec<Delivery>> {
        self.list_deliveries(status, None, limit)
    }

    fn list_deliveries(
        &self,
        status: Option<&str>,
        event_id: Option<i64>,
        limit: i64,
    ) -> rusqlite::Result<Vec<Delivery>> {
        let mut sql = String::from(
            "SELECT id,event_id,channel,COALESCE(status,'pending'),attempts,last_error,updated_ts,
                receipt_code,latency_ms,delivered_ts FROM alert_deliveries WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(id) = event_id {
            sql.push_str(" AND event_id=?");
            args.push(Box::new(id));
        }
        if let Some(s) = status {
            sql.push_str(" AND COALESCE(status,'pending')=?");
            args.push(Box::new(s.to_string()));
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(Box::new(limit));
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(vals.as_slice(), |r| {
            Ok(Delivery {
                id: r.get(0)?,
                event_id: r.get(1)?,
                channel: r.get(2)?,
                status: r.get(3)?,
                attempts: r.get(4)?,
                last_error: r.get(5)?,
                updated_ts: r.get(6)?,
                receipt_code: r.get(7)?,
                latency_ms: r.get(8)?,
                delivered_ts: r.get(9)?,
            })
        })?;
        rows.collect()
    }

    /// 回收上次进程退出时留下的首发记录，沿用原始时间与重试退避。
    pub fn recover_interrupted_deliveries(&self) -> rusqlite::Result<usize> {
        let tx = self.conn.unchecked_transaction()?;
        let legacy = tx.execute(
            "UPDATE alert_deliveries SET status='retry', attempts=COALESCE(attempts,0),
             updated_ts=COALESCE(NULLIF(updated_ts,''),?),
             last_error=COALESCE(NULLIF(last_error,''),'上次进程退出时尚未记录发送结果')
             WHERE idempotency_key IS NULL AND COALESCE(status,'pending')='pending'",
            [chrono_now()],
        )?;
        let uncertain = tx.execute(
            "UPDATE alert_deliveries SET status='unconfirmed', attempts=attempts+1,
                last_error='进程在渠道请求完成前退出，接收状态待核实', updated_ts=?
             WHERE idempotency_key IS NOT NULL AND status='sending'",
            [chrono_now()],
        )?;
        let reviewing = outbox::recover_reviews(&tx)?;
        tx.commit()?;
        Ok(legacy + uncertain + reviewing)
    }

    pub fn retry_delivery(&self, id: i64) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "UPDATE alert_deliveries SET status='retry', attempts=0, last_error=NULL, updated_ts=?1,
             next_attempt_ts=?1 WHERE id=?2 AND status IN ('failed','retry','dead_letter','unconfirmed')",
            params!["1970-01-01T00:00:00", id],
        )?;
        Ok(n > 0)
    }

    /// LS-053：取待重试投递（status IN retry/failed、attempts < max、且
    /// updated_ts 早于 cutoff）。返回 (delivery_id, event_id, channel, attempts)。
    pub fn retryable_deliveries(
        &self,
        cutoffs: &[String; 5],
        delivery_id: Option<i64>,
        limit: i64,
    ) -> rusqlite::Result<Vec<RetryableDelivery>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,event_id,channel,attempts,idempotency_key IS NOT NULL FROM alert_deliveries \
             WHERE (?6 IS NULL OR id=?6) AND (
                (idempotency_key IS NULL AND status IN ('retry','failed')
                 AND updated_ts <= CASE attempts WHEN 0 THEN ?1 WHEN 1 THEN ?2
                        WHEN 2 THEN ?3 WHEN 3 THEN ?4 ELSE ?5 END)
                OR (idempotency_key IS NOT NULL AND status IN ('pending','retry') AND next_attempt_ts <= ?8)
             )
               ORDER BY updated_ts ASC, id ASC LIMIT ?7",
        )?;
        let rows = stmt.query_map(
            params![
                cutoffs[0],
                cutoffs[1],
                cutoffs[2],
                cutoffs[3],
                cutoffs[4],
                delivery_id,
                limit,
                chrono_now(),
            ],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        rows.collect()
    }

    /// LS-053：单条投递详情（重试消费者回写用）。
    pub fn delivery_by_id(&self, id: i64) -> rusqlite::Result<Option<DeliveryRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT event_id, COALESCE(status,'pending'), attempts, last_error \
             FROM alert_deliveries WHERE id=?",
        )?;
        let mut rows = stmt.query_map(params![id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// LS-053：日报汇总——指定时间窗内告警事件总数/违规数/未处置数/Top3 摄像头
    /// （与 `stats_summary_sql` 同口径，排除 `photo_check`/`video_check`/`motion_recording`/`alert_resolved`）。
    pub fn report_summary(&self, start_ts: &str, end_ts: &str) -> rusqlite::Result<ReportSummary> {
        let total: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL} AND ts >= ? AND ts <= ?"
            ),
            params![start_ts, end_ts],
            |r| r.get(0),
        )?;
        let violation: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL} AND ts >= ? AND ts <= ? AND level >= 2"
            ),
            params![start_ts, end_ts],
            |r| r.get(0),
        )?;
        let unhandled: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM events WHERE {ALERT_EVENTS_SQL} AND ts >= ? AND ts <= ? AND COALESCE(status,'new')='new'"
            ),
            params![start_ts, end_ts],
            |r| r.get(0),
        )?;
        let mut stmt = self.conn.prepare(&format!(
            "SELECT camera_id, COUNT(*) AS n FROM events WHERE {ALERT_EVENTS_SQL} \
             AND ts >= ? AND ts <= ? AND level >= 2 GROUP BY camera_id ORDER BY n DESC LIMIT 3"
        ))?;
        let rows = stmt.query_map(params![start_ts, end_ts], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let top: Vec<(i64, i64)> = rows.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(ReportSummary {
            total,
            violation,
            unhandled,
            top,
        })
    }

    // ---- LS-054：数据飞轮样本池 ----

    #[allow(clippy::too_many_arguments)]
    pub fn add_dataset_sample(
        &self,
        source_type: &str,
        source_id: &str,
        camera_id: Option<i64>,
        image_path: &str,
        width: i64,
        height: i64,
        boxes_json: &str,
    ) -> rusqlite::Result<i64> {
        let now = chrono_now();
        self.conn.execute(
            "INSERT INTO dataset_samples(source_type,source_id,camera_id,image_path,width,height,status,boxes_json,created_at,updated_at) \
             VALUES(?,?,?,?,?,?,'pending',?,?,?)",
            params![source_type, source_id, camera_id, image_path, width, height, boxes_json, now, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn dataset_samples(
        &self,
        status: Option<&str>,
        limit: i64,
    ) -> rusqlite::Result<Vec<DatasetSample>> {
        self.dataset_samples_filtered(status, limit, |_, _| true)
    }

    /// Apply lightweight metadata filters before copying or charging row payloads.
    pub fn dataset_samples_filtered(
        &self,
        status: Option<&str>,
        limit: i64,
        mut include: impl FnMut(i64, &str) -> bool,
    ) -> rusqlite::Result<Vec<DatasetSample>> {
        let mut sql = format!(
            "SELECT {} FROM dataset_samples WHERE 1=1",
            DatasetSample::COLUMNS
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(s) = status {
            sql.push_str(" AND COALESCE(status,'pending')=?");
            args.push(Box::new(s.to_string()));
        }
        sql.push_str(" ORDER BY id DESC LIMIT ?");
        args.push(Box::new(limit));
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let columns = stmt.column_count();
        let mut rows = stmt.query(vals.as_slice())?;
        let mut samples = Vec::new();
        let mut remaining = DATASET_READ_TEXT_LIMIT;
        while let Some(row) = rows.next()? {
            if !include(row.get(0)?, &row.get::<_, String>(11)?) {
                continue;
            }
            for index in 0..columns {
                if let rusqlite::types::ValueRef::Text(bytes)
                | rusqlite::types::ValueRef::Blob(bytes) = row.get_ref(index)?
                {
                    remaining = remaining.checked_sub(bytes.len()).ok_or_else(|| {
                        rusqlite::Error::SqliteFailure(
                            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_TOOBIG),
                            Some("dataset metadata read limit".into()),
                        )
                    })?;
                }
            }
            samples.push(DatasetSample::from_row(row)?);
        }
        Ok(samples)
    }

    pub fn dataset_sample_by_id(&self, id: i64) -> rusqlite::Result<Option<DatasetSample>> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {} FROM dataset_samples WHERE id=?",
                    DatasetSample::COLUMNS
                ),
                [id],
                DatasetSample::from_row,
            )
            .optional()
    }

    pub fn update_dataset_sample(
        &self,
        id: i64,
        boxes_json: &str,
        status: &str,
    ) -> rusqlite::Result<usize> {
        self.update_dataset_annotations(id, boxes_json, status, None, None)
    }

    pub fn update_dataset_annotations(
        &self,
        id: i64,
        boxes_json: &str,
        status: &str,
        lighting: Option<&str>,
        hard_negative: Option<bool>,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE dataset_samples SET boxes_json=?, status=?, updated_at=?, \
             lighting=COALESCE(?,lighting), is_hard_negative=COALESCE(?,is_hard_negative) WHERE id=?",
            params![boxes_json, status, chrono_now(), lighting, hard_negative, id],
        )
    }

    pub fn delete_dataset_sample(&self, id: i64) -> rusqlite::Result<usize> {
        self.conn
            .execute("DELETE FROM dataset_samples WHERE id=?", params![id])
    }

    /// 各类别样本数（纯 SQL json_each 聚合，绝不把 10 万行拉进 Rust 内存）。
    pub fn dataset_class_counts(&self) -> rusqlite::Result<Vec<(String, i64)>> {
        let mut stmt = self.conn.prepare(
            "SELECT COALESCE(json_extract(j.value, '$.class'), 'unknown') AS cls, COUNT(*) AS cnt
             FROM dataset_samples s, json_each(s.boxes_json) j
             WHERE json_valid(s.boxes_json)
             GROUP BY cls ORDER BY cnt DESC, cls ASC",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    // ---- 告警静默（任务81） ----
    pub fn silences(&self) -> rusqlite::Result<Vec<Silence>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,scope,target,reason,created_ts,until_ts FROM alert_silences ORDER BY id DESC")?;
        let rows = stmt.query_map([], |r| {
            Ok(Silence {
                id: r.get(0)?,
                scope: r.get(1)?,
                target: r.get(2)?,
                reason: r.get(3)?,
                created_ts: r.get(4)?,
                until_ts: r.get(5)?,
            })
        })?;
        rows.collect()
    }

    pub fn add_silence(
        &self,
        scope: &str,
        target: Option<&str>,
        reason: Option<&str>,
        until_ts: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO alert_silences(scope,target,reason,created_ts,until_ts,created_by) VALUES(?,?,?,?,?,'ls-server')",
            params![scope, target, reason, chrono_now(), until_ts],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn delete_silence(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM alert_silences WHERE id=?", params![id])?
            > 0)
    }

    // ---- 日历例外（任务112） ----
    pub fn calendar_exceptions(&self) -> rusqlite::Result<Vec<CalendarRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT date,mode,COALESCE(note,'') FROM calendar_exceptions ORDER BY date")?;
        let rows = stmt.query_map([], |r| {
            Ok(CalendarRow {
                date: r.get(0)?,
                mode: r.get(1)?,
                note: r.get(2)?,
            })
        })?;
        rows.collect()
    }

    pub fn set_calendar_exception(
        &self,
        date: &str,
        mode: &str,
        note: &str,
    ) -> rusqlite::Result<bool> {
        let n = self.conn.execute(
            "INSERT INTO calendar_exceptions(date,mode,note) VALUES(?,?,?) \
             ON CONFLICT(date) DO UPDATE SET mode=excluded.mode, note=excluded.note",
            params![date, mode, note],
        )?;
        Ok(n > 0)
    }

    pub fn delete_calendar_exception(&self, date: &str) -> rusqlite::Result<bool> {
        Ok(self.conn.execute(
            "DELETE FROM calendar_exceptions WHERE date=?",
            params![date],
        )? > 0)
    }

    // ---- 规则模板（任务116） ----
    pub fn rule_templates(&self) -> rusqlite::Result<Vec<Template>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,name,config_json,created_ts,updated_ts FROM rule_templates ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Template {
                id: r.get(0)?,
                name: r.get(1)?,
                config_json: r.get(2)?,
                created_ts: r.get(3)?,
                updated_ts: r.get(4)?,
            })
        })?;
        rows.collect()
    }

    pub fn add_rule_template(&self, name: &str, config_json: &str) -> rusqlite::Result<i64> {
        let now = chrono_now();
        self.conn.execute(
            "INSERT INTO rule_templates(name,config_json,created_ts,updated_ts) VALUES(?,?,?,?)",
            params![name, config_json, now, now],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn update_rule_template(
        &self,
        id: i64,
        name: &str,
        config_json: &str,
    ) -> rusqlite::Result<usize> {
        self.conn.execute(
            "UPDATE rule_templates SET name=?, config_json=?, updated_ts=? WHERE id=?",
            params![name, config_json, chrono_now(), id],
        )
    }

    pub fn delete_rule_template(&self, id: i64) -> rusqlite::Result<bool> {
        Ok(self
            .conn
            .execute("DELETE FROM rule_templates WHERE id=?", params![id])?
            > 0)
    }

    // ---- 统计聚合（与 stats.py 同口径） ----
    fn _agg_sql(
        &self,
        select_key: &str,
        extra_where: &str,
        args: &[Box<dyn rusqlite::ToSql>],
    ) -> rusqlite::Result<std::collections::BTreeMap<String, AggRow>> {
        let sql = format!(
            "SELECT {select_key} k, level, type, COUNT(*) n FROM events WHERE 1=1{extra_where} GROUP BY k, level, type");
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(vals.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(agg_rows(rows))
    }

    /// GET /api/stats/daily：最近 N 天逐日（缺数据天补零）。
    pub fn stats_daily(
        &self,
        days: i64,
        camera_id: Option<i64>,
        status: Option<&str>,
    ) -> rusqlite::Result<Vec<(String, AggRow)>> {
        self.stats_daily_window(DailyWindow::recent(days), camera_id, status, None)
    }

    pub fn stats_daily_window(
        &self,
        window: DailyWindow,
        camera_id: Option<i64>,
        status: Option<&str>,
        allowed_cameras: Option<&[i64]>,
    ) -> rusqlite::Result<Vec<(String, AggRow)>> {
        let (start, end) = window.dates();
        let mut where_sql = " AND ts>=? AND ts<date(?,'+1 day')".to_string();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(start), Box::new(end)];
        if let Some(c) = camera_id {
            where_sql.push_str(" AND camera_id=?");
            args.push(Box::new(c));
        }
        if let Some(s) = status {
            let st = if s == "unhandled" { "new" } else { s };
            where_sql.push_str(" AND COALESCE(status,'new')=?");
            args.push(Box::new(st.to_string()));
        }
        append_camera_scope(&mut where_sql, &mut args, allowed_cameras);
        let mut agg = self._agg_sql("substr(ts,1,10)", &where_sql, &args)?;
        let mut out = Vec::new();
        let mut day = window.first;
        loop {
            let date = ls_core::time::format_date(day);
            let row = agg.remove(&date).unwrap_or_else(|| {
                ["total", "l1", "l2", "l3"]
                    .into_iter()
                    .map(|key| (key.into(), 0))
                    .collect()
            });
            out.push((date, row));
            if day == window.last {
                break;
            }
            day = ls_core::time::add_millis(day, DailyWindow::DAY_MS);
        }
        Ok(out)
    }

    /// GET /api/stats/weekly：按 ISO 周一聚合，最近 N 周
    pub fn stats_weekly(
        &self,
        weeks: i64,
        camera_id: Option<i64>,
        status: Option<&str>,
    ) -> rusqlite::Result<Vec<(String, AggRow)>> {
        let weeks = weeks.clamp(1, 26);
        let start = iso_weeks_ago_monday(weeks - 1);
        let mut where_sql = " AND ts>=?".to_string();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(start)];
        if let Some(c) = camera_id {
            where_sql.push_str(" AND camera_id=?");
            args.push(Box::new(c));
        }
        if let Some(s) = status {
            let st = if s == "unhandled" { "new" } else { s };
            where_sql.push_str(" AND COALESCE(status,'new')=?");
            args.push(Box::new(st.to_string()));
        }
        let agg = self._agg_sql(
            "date(substr(ts,1,10),'-6 days','weekday 1')",
            &where_sql,
            &args,
        )?;
        let mut out = Vec::new();
        for i in 0..weeks {
            let wk = iso_weeks_ago_monday(weeks - 1 - i);
            let empty = || {
                let mut m = AggRow::new();
                for k in ["total", "l1", "l2", "l3"] {
                    m.insert(k.into(), 0);
                }
                m
            };
            let row = agg.get(&wk).cloned().unwrap_or_else(empty);
            out.push((wk, row));
        }
        Ok(out)
    }

    /// GET /api/stats/hourly：某日 0-23 时逐小时
    pub fn stats_hourly(
        &self,
        date: &str,
        camera_id: Option<i64>,
    ) -> rusqlite::Result<Vec<(String, AggRow)>> {
        let mut where_sql = " AND substr(ts,1,10)=?".to_string();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(date.to_string())];
        if let Some(c) = camera_id {
            where_sql.push_str(" AND camera_id=?");
            args.push(Box::new(c));
        }
        let agg = self._agg_sql("substr(ts,12,2)", &where_sql, &args)?;
        let mut out = Vec::new();
        for h in 0..24i64 {
            let key = format!("{h:02}");
            let empty = || {
                let mut m = AggRow::new();
                for k in ["total", "l1", "l2", "l3"] {
                    m.insert(k.into(), 0);
                }
                m
            };
            let row = agg.get(&key).cloned().unwrap_or_else(empty);
            out.push((key, row));
        }
        Ok(out)
    }

    /// GET /api/events/timeline：日期+小时热力桶（缺数据补零）
    pub fn events_timeline(
        &self,
        days: i64,
        camera_id: Option<i64>,
        level: Option<i64>,
    ) -> rusqlite::Result<Vec<TimelineDay>> {
        let days = days.clamp(1, 30);
        let start = format!("{} 00:00:00", iso_days_ago(days - 1));
        let mut where_sql = " AND ts>=?".to_string();
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(start)];
        if let Some(c) = camera_id {
            where_sql.push_str(" AND camera_id=?");
            args.push(Box::new(c));
        }
        if let Some(l) = level {
            where_sql.push_str(" AND level=?");
            args.push(Box::new(l));
        }
        let sql = format!(
            "SELECT substr(ts,1,10) d, CAST(substr(ts,12,2) AS INTEGER) h, COUNT(*) n, \
             SUM(CASE WHEN level>=3 THEN 1 ELSE 0 END) l3 FROM events WHERE 1=1{where_sql} GROUP BY d, h");
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(vals.as_slice(), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut agg: std::collections::BTreeMap<(String, i64), (i64, i64)> = Default::default();
        for (d, h, n, l3) in rows {
            agg.insert((d, h), (n, l3));
        }
        let mut out = Vec::new();
        for i in 0..days {
            let d = iso_days_ago(days - 1 - i);
            let mut hours = Vec::new();
            for h in 0..24i64 {
                let (n, l3) = agg.get(&(d.clone(), h)).copied().unwrap_or((0, 0));
                hours.push((h, n, l3));
            }
            out.push((d, hours));
        }
        Ok(out)
    }

    // ---- 图片文件夹识别记录（任务121，R2-309 批次 2；行结构见模块级 FolderImageRow） ----

    pub fn folder_images(
        &self,
        f: &FolderImageFilter<'_>,
    ) -> rusqlite::Result<Vec<FolderImageRow>> {
        let (camera_id, key, violation) = (f.camera_id, f.key, f.violation);
        let (start_ts, end_ts) = (f.start_ts, f.end_ts);
        let error_only = f.error_only;
        let (limit, offset) = (f.limit, f.offset);
        let mut sql = String::from(
            "SELECT id,camera_id,path,name,ts,processed_ts,width,height,persons,in_zone, \
             ppe_no,ppe_wearing,COALESCE(key,0),COALESCE(violation,0),event_id,snapshot,error,zones,violations \
             FROM folder_images WHERE 1=1",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(v) = camera_id {
            sql.push_str(" AND camera_id=?");
            args.push(Box::new(v));
        }
        if let Some(v) = key {
            sql.push_str(" AND COALESCE(key,0)=?");
            args.push(Box::new(v as i64));
        }
        if let Some(v) = violation {
            sql.push_str(" AND COALESCE(violation,0)=?");
            args.push(Box::new(v as i64));
        }
        if let Some(v) = start_ts {
            sql.push_str(" AND ts>=?");
            args.push(Box::new(v.to_string()));
        }
        if let Some(v) = end_ts {
            sql.push_str(" AND ts<=?");
            args.push(Box::new(v.to_string()));
        }
        if error_only {
            sql.push_str(" AND error IS NOT NULL");
        }
        sql.push_str(" ORDER BY id DESC LIMIT ? OFFSET ?");
        args.push(Box::new(limit));
        args.push(Box::new(offset));
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(vals.as_slice(), map_folder_image)?;
        rows.collect()
    }

    pub fn count_folder_images(
        &self,
        camera_id: Option<i64>,
        key: Option<bool>,
        violation: Option<bool>,
        start_ts: Option<&str>,
        end_ts: Option<&str>,
        error_only: bool,
    ) -> rusqlite::Result<i64> {
        let mut sql = String::from("SELECT COUNT(*) FROM folder_images WHERE 1=1");
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
        if let Some(v) = camera_id {
            sql.push_str(" AND camera_id=?");
            args.push(Box::new(v));
        }
        if let Some(v) = key {
            sql.push_str(" AND COALESCE(key,0)=?");
            args.push(Box::new(v as i64));
        }
        if let Some(v) = violation {
            sql.push_str(" AND COALESCE(violation,0)=?");
            args.push(Box::new(v as i64));
        }
        if let Some(v) = start_ts {
            sql.push_str(" AND ts>=?");
            args.push(Box::new(v.to_string()));
        }
        if let Some(v) = end_ts {
            sql.push_str(" AND ts<=?");
            args.push(Box::new(v.to_string()));
        }
        if error_only {
            sql.push_str(" AND error IS NOT NULL");
        }
        let vals: Vec<&dyn rusqlite::ToSql> = args.iter().map(|a| a.as_ref()).collect();
        self.conn.query_row(&sql, vals.as_slice(), |r| r.get(0))
    }

    /// 按摄像头聚合近 N 天（与 Python folder_image_summary 同 SQL 口径）。
    /// 返回 (camera_id, total, key_n, violation_n, persons_sum, in_zone_sum,
    /// error_n, last_image_ts, last_processed_ts)
    pub fn folder_image_summary(
        &self,
        days: i64,
        camera_id: Option<i64>,
    ) -> rusqlite::Result<Vec<FolderImageSummary>> {
        let cutoff = iso_days_ago(days) + "T00:00:00";
        let mut stmt = self.conn.prepare(
            "SELECT camera_id, COUNT(*), COALESCE(SUM(key),0), COALESCE(SUM(violation),0), \
             COALESCE(SUM(persons),0), COALESCE(SUM(in_zone),0), \
             COALESCE(SUM(CASE WHEN error IS NOT NULL THEN 1 ELSE 0 END),0), \
             MAX(ts), MAX(processed_ts) FROM folder_images \
             WHERE ts >= ? AND (? IS NULL OR camera_id=?) GROUP BY camera_id",
        )?;
        let rows = stmt.query_map(params![cutoff, camera_id, camera_id], |r| {
            Ok(FolderImageSummary {
                camera_id: r.get(0)?,
                total: r.get(1)?,
                key_n: r.get(2)?,
                violation_n: r.get(3)?,
                persons_sum: r.get(4)?,
                in_zone_sum: r.get(5)?,
                error_n: r.get(6)?,
                last_image_ts: r.get(7)?,
                last_processed_ts: r.get(8)?,
            })
        })?;
        rows.collect()
    }

    /// app_settings 读（R2-309：ppe 状态等只读消费；不做解密）
    pub fn setting_get(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT value FROM app_settings WHERE key=?",
                params![key],
                |r| r.get(0),
            )
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })
    }

    /// app_settings 写（upsert；R2-309 批次 3：ppe_download 写 ppe_model 路径）
    pub fn setting_set(&self, key: &str, value: &str) -> rusqlite::Result<usize> {
        self.conn.execute(
            "INSERT INTO app_settings(key,value,updated_ts) VALUES(?,?,?) \
             ON CONFLICT(key) DO UPDATE SET value=excluded.value, updated_ts=excluded.updated_ts",
            params![key, value, chrono_now()],
        )
    }

    pub fn settings_set(&self, values: &[(&str, &str)]) -> rusqlite::Result<()> {
        let transaction = self.conn.unchecked_transaction()?;
        for (key, value) in values {
            self.setting_set(key, value)?;
        }
        transaction.commit()
    }

    /// app_settings 前缀查询（R2-305：ls-server 读 alert.* 渠道覆盖）
    pub fn settings_by_prefix(&self, prefix: &str) -> rusqlite::Result<Vec<(String, String)>> {
        let pattern = format!("{prefix}%");
        let mut stmt = self
            .conn
            .prepare("SELECT key,value FROM app_settings WHERE key LIKE ? ORDER BY key")?;
        let rows = stmt.query_map(params![pattern], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.collect()
    }

    pub fn settings_delete(&self, keys: &[String]) -> rusqlite::Result<usize> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let mut n = 0;
        {
            let mut stmt = tx.prepare_cached("DELETE FROM app_settings WHERE key=?")?;
            for k in keys {
                n += stmt.execute(params![k])?;
            }
        }
        tx.commit()?;
        Ok(n)
    }

    /// R2-309 批次 3：config/import replace 模式（Python store.clear_config 同语义：
    /// 清空摄像头/区域/规则；事件保留但 camera_id 失去对应摄像头）
    pub fn clear_config(&self) -> rusqlite::Result<()> {
        self.conn.execute("DELETE FROM rules", [])?;
        self.conn.execute("DELETE FROM zones", [])?;
        self.conn.execute("DELETE FROM camera_masks", [])?;
        self.conn.execute("DELETE FROM fp_spots", [])?;
        self.conn.execute(
            "DELETE FROM app_settings WHERE key GLOB 'capture.backend.*'",
            [],
        )?;
        self.conn.execute("DELETE FROM cameras", [])?;
        Ok(())
    }

    /// 带分组的新增摄像头（Python add_camera(name, source, type, group_name) 同列）
    pub fn add_camera_full(
        &self,
        name: &str,
        source: &str,
        type_: &str,
        group_name: &str,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT INTO cameras(name,source,type,group_name,analyzer) VALUES(?,?,?,?,'default')",
            params![name, source, type_, group_name],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// folder_images 单行（Python store.folder_image 同口径）
    pub fn folder_image(&self, iid: i64) -> rusqlite::Result<Option<FolderImageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,camera_id,path,name,ts,processed_ts,width,height,persons,in_zone, \
             ppe_no,ppe_wearing,COALESCE(key,0),COALESCE(violation,0),event_id,snapshot,error,zones,violations \
             FROM folder_images WHERE id=?",
        )?;
        let mut rows = stmt.query_map(params![iid], map_folder_image)?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// RA2-S3：folder 识别结果回填（扫描登记行 → 真值）。唯一键（camera_id,path）
    /// 幂等登记的行会被 UPDATE 覆盖成实测值——重复扫描同一文件不重复建事件
    /// （调用方按 `processed_ts`/event_id 判重）。
    #[allow(clippy::too_many_arguments)]
    pub fn update_folder_image_analysis(
        &self,
        iid: i64,
        width: i64,
        height: i64,
        persons: i64,
        in_zone: i64,
        ppe_no: i64,
        ppe_wearing: i64,
        zones: &str,
        violations: &str,
        key: bool,
        violation: bool,
        snapshot: Option<&str>,
        error: Option<&str>,
        processed_ts: &str,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        let fresh = tx.execute(
            "UPDATE folder_images SET width=?,height=?,persons=?,in_zone=?,ppe_no=?, \
             ppe_wearing=?,zones=?,violations=?,key=?,violation=?,snapshot=?,error=?, \
             processed_ts=? WHERE id=? AND width IS NULL AND COALESCE(error,'')=''",
            params![
                width,
                height,
                persons,
                in_zone,
                ppe_no,
                ppe_wearing,
                zones,
                violations,
                key as i64,
                violation as i64,
                snapshot,
                error,
                processed_ts,
                iid
            ],
        )?;
        if fresh > 0 {
            let (camera, name): (i64, String) = tx.query_row(
                "SELECT camera_id,COALESCE(name,'图片') FROM folder_images WHERE id=?",
                [iid],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            let detail = if let Some(error) = error {
                format!("图片「{name}」检查失败。{error}")
            } else {
                let unknown = (persons - ppe_no - ppe_wearing).max(0);
                format!("图片「{name}」检查完成。检出 {persons} 人，实验服证据：已穿 {ppe_wearing}、未穿 {ppe_no}、未知 {unknown}。{}",
                    if violation { "有违规分类，详见图片识别结果。" } else { "未检出明确违规。" })
            };
            let event_id =
                self.add_check_event(camera, "photo_check", &detail, processed_ts, None)?;
            tx.execute(
                "INSERT INTO photo_check_images(event_id,image_id) VALUES(?,?)",
                params![event_id, iid],
            )?;
        }
        tx.commit()
    }

    /// LS-001：记录照片推理失败但保持 `width = NULL`，使恢复重扫时能重试未成功图片而不标记已完成。
    pub fn set_folder_image_error(
        &self,
        iid: i64,
        error: &str,
        processed_ts: &str,
    ) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE folder_images SET error=?, processed_ts=? WHERE id=? AND width IS NULL",
            params![error, processed_ts, iid],
        )?;
        Ok(())
    }

    /// RA2-S3：folder 图片关联首个事件（Python set_folder_image_event 同口径）。
    pub fn set_folder_image_event(&self, iid: i64, eid: i64) -> rusqlite::Result<()> {
        self.conn.execute(
            "UPDATE folder_images SET event_id=? WHERE id=? AND event_id IS NULL",
            params![eid, iid],
        )?;
        Ok(())
    }

    /// RA1.3：folder worker 扫描登记（对齐 Python store.add_folder_image：
    /// INSERT OR IGNORE，唯一键（camera_id,path）冲突返回既有 id——幂等）。
    /// zones/violations 为 JSON 文本；识别字段由调用方给（Rust 独立模式暂无
    /// 推理 → persons 等为 0 的如实占位，RA2 接识别管线后回填真实值）。
    #[allow(clippy::too_many_arguments)]
    pub fn add_folder_image(
        &self,
        camera_id: i64,
        path: &str,
        name: Option<&str>,
        mtime_ns: i64,
        size: i64,
        ts: &str,
        processed_ts: &str,
        width: Option<i64>,
        height: Option<i64>,
        persons: i64,
        in_zone: i64,
        ppe_no: i64,
        ppe_wearing: i64,
        zones: &str,
        violations: &str,
        key: bool,
        violation: bool,
        snapshot: Option<&str>,
        error: Option<&str>,
    ) -> rusqlite::Result<i64> {
        self.conn.execute(
            "INSERT OR IGNORE INTO folder_images(\
             camera_id,path,name,mtime_ns,size,ts,processed_ts,width,height,\
             persons,in_zone,ppe_no,ppe_wearing,zones,violations,key,violation,snapshot,error) \
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
            params![
                camera_id,
                path,
                name,
                mtime_ns,
                size,
                ts,
                processed_ts,
                width,
                height,
                persons,
                in_zone,
                ppe_no,
                ppe_wearing,
                zones,
                violations,
                key as i64,
                violation as i64,
                snapshot,
                error
            ],
        )?;
        if self.conn.changes() > 0 {
            Ok(self.conn.last_insert_rowid())
        } else {
            // 唯一键 = (camera_id, path, mtime_ns, size)——对齐 Python schema 的
            // idx_folder_images_uniq 四元组：文件被覆盖（mtime/size 变）即视为新图
            self.conn.query_row(
                "SELECT id FROM folder_images WHERE camera_id=? AND path=? AND mtime_ns=? AND size=?",
                params![camera_id, path, mtime_ns, size],
                |r| r.get(0),
            )
        }
    }

    /// zones 单查（rule-template apply 校验区域归属用）
    pub fn zone(&self, zid: i64) -> rusqlite::Result<Option<(i64, i64, String, String)>> {
        let mut stmt = self
            .conn
            .prepare("SELECT id,camera_id,name,polygon FROM zones WHERE id=?")?;
        let mut rows = stmt.query_map(params![zid], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }

    /// 规则模板单查（apply 用）
    pub fn get_rule_template(&self, tid: i64) -> rusqlite::Result<Option<Template>> {
        let mut stmt = self.conn.prepare(
            "SELECT id,name,config_json,created_ts,updated_ts FROM rule_templates WHERE id=?",
        )?;
        let mut rows = stmt.query_map(params![tid], |r| {
            Ok(Template {
                id: r.get(0)?,
                name: r.get(1)?,
                config_json: r.get(2)?,
                created_ts: r.get(3)?,
                updated_ts: r.get(4)?,
            })
        })?;
        match rows.next() {
            Some(r) => Ok(Some(r?)),
            None => Ok(None),
        }
    }
}

fn map_folder_image(r: &Row<'_>) -> rusqlite::Result<FolderImageRow> {
    Ok(FolderImageRow {
        id: r.get(0)?,
        camera_id: r.get(1)?,
        path: r.get(2)?,
        name: r.get(3)?,
        ts: r.get(4)?,
        processed_ts: r.get(5)?,
        width: r.get(6)?,
        height: r.get(7)?,
        persons: r.get(8)?,
        in_zone: r.get(9)?,
        ppe_no: r.get(10)?,
        ppe_wearing: r.get(11)?,
        key: r.get::<_, i64>(12)? != 0,
        violation: r.get::<_, i64>(13)? != 0,
        event_id: r.get(14)?,
        snapshot: r.get(15)?,
        error: r.get(16)?,
        zones: r.get(17)?,
        violations: r.get(18)?,
    })
}

/// 全量规则行：(id, camera_id, zone_id, behavior, level, cooldown_s,
/// time_start, time_end, threshold, enabled, days_of_week, holiday_only)
/// （days_of_week=CSV 文本 "1,2,3,4,5,6,7"，与 Python store.rules 同口径；RA1.1 补；
///   holiday_only=节假日限定标记，pipeline.holiday_allowed 消费；RA4.2 补）
pub type RuleFullRow = (
    i64,
    i64,
    Option<i64>,
    String,
    i64,
    i64,
    Option<String>,
    Option<String>,
    i64,
    i64,
    Option<String>,
    bool,
    u32,
    f64,
);

/// 时间线一天：(date, [(hour, total, l3), …24])
pub type TimelineDay = (String, Vec<(i64, i64, i64)>);

/// folder_images 行（与 Python folder_row_out 同字段口径）
#[derive(Debug, Clone, Serialize)]
pub struct FolderImageRow {
    pub id: i64,
    pub camera_id: i64,
    pub path: String,
    pub name: Option<String>,
    pub ts: String,
    pub processed_ts: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub persons: i64,
    pub in_zone: i64,
    pub ppe_no: i64,
    pub ppe_wearing: i64,
    pub key: bool,
    pub violation: bool,
    pub event_id: Option<i64>,
    pub snapshot: Option<String>,
    pub error: Option<String>,
    pub zones: Option<String>,
    pub violations: Option<String>,
}

/// folder_images 列表过滤（R2-309 批次 2：与 Python GET /api/folder-images 同参）
pub struct FolderImageFilter<'a> {
    pub camera_id: Option<i64>,
    pub key: Option<bool>,
    pub violation: Option<bool>,
    pub start_ts: Option<&'a str>,
    pub end_ts: Option<&'a str>,
    pub error_only: bool,
    pub limit: i64,
    pub offset: i64,
}

/// 图片识别汇总行（Python folder_image_summary 同字段：total/key/violation/
/// persons/in_zone/error + 最近时间）
#[derive(Debug, Clone, Serialize)]
pub struct FolderImageSummary {
    pub camera_id: i64,
    pub total: i64,
    pub key_n: i64,
    pub violation_n: i64,
    pub persons_sum: i64,
    pub in_zone_sum: i64,
    pub error_n: i64,
    pub last_image_ts: Option<String>,
    pub last_processed_ts: Option<String>,
}

/// 本地 ISO 日期（days 天前）
fn iso_days_ago(days: i64) -> String {
    ls_core::time::local_days_ago_date(days)
}

/// N 周前的周一（ISO 周，本地时区，与 Python `date - timedelta(days=weekday()) - timedelta(weeks=n)` 同口径）
fn iso_weeks_ago_monday(weeks: i64) -> String {
    let dt = ls_core::time::local_offset_secs(-weeks.saturating_mul(7 * 86_400));
    let wd0 = (ls_core::time::weekday_iso(dt) as i64) - 1; // 0=周一..6=周日
    let mon = ls_core::time::add_millis(dt, -wd0.saturating_mul(86_400_000));
    ls_core::time::format_date(mon)
}

fn map_event(r: &Row<'_>) -> rusqlite::Result<Event> {
    Ok(Event {
        id: r.get(0)?,
        ts: r.get(1)?,
        camera_id: r.get(2)?,
        type_: r.get(3)?,
        level: r.get(4)?,
        track_id: r.get(5)?,
        detail: r.get(6)?,
        snapshot: r.get(7)?,
        video: r.get(8)?,
        status: r.get(9)?,
        vlm_verdict: r.get(10)?,
        vlm_ts: r.get(11)?,
        vlm_suppressed: r.get(12)?,
        handled_by: r.get(13)?,
        handled_ts: r.get(14)?,
        detections_json: r.get(15)?,
        snapshot_sha256: r.get(16)?,
        episode_id: r.get(17)?,
        first_ts: r.get(18)?,
        last_ts: r.get(19)?,
        duration_s: r.get(20)?,
        hit_count: r.get(21)?,
        peak_conf: r.get(22)?,
        resolved_ts: r.get(23)?,
        alert_tier: r.get(24)?,
        error_code: r.get(25)?,
        severity: r.get(26)?,
        confidence_stage: r.get(27)?,
        suggestion_tts: r.get(28)?,
        vlm_model: r.get(29)?,
        vlm_prompt_hash: r.get(30)?,
    })
}

/// 本地 ISO 秒时间戳（统一走 `ls_core::time` 本地时区，消除 UTC 8 小时偏移）
fn chrono_now() -> String {
    ls_core::time::local_now_iso()
}

/// Howard Hinnant 的 civil_from_days（公历，days since 1970-01-01）
#[cfg(test)]
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// T-332：跨语言 DB 兼容自检（`labsentinel-server --selftest-db <path>`）。
/// 对既有库做一轮完整读写（事件/处置/投递/摄像头/区域/规则），全部成功返回 0。
pub mod selftest {
    use super::Store;
    use crate::NewEvent;

    pub fn run(db_path: &str) -> i32 {
        let Ok(s) = Store::open(db_path) else {
            eprintln!("[selftest-db] 打开失败: {db_path}");
            return 1;
        };
        let Ok(ver) = s.schema_version() else {
            eprintln!("[selftest-db] schema_version 读取失败");
            return 1;
        };
        if ver < 12 {
            eprintln!(
                "[selftest-db] schema v{ver} < 12（库过旧：用新版服务启动一次完成自举/升级）"
            );
            return 1;
        }
        let Ok(cams) = s.cameras() else {
            eprintln!("[selftest-db] cameras 读取失败");
            return 1;
        };
        let cid = cams.first().map(|c| c.id).unwrap_or(1);
        let eid = match s.add_event(&NewEvent {
            camera_id: cid,
            type_: "enter",
            level: 2,
            track_id: 7,
            detail: "rust-selftest",
            snapshot: None,
            ts: "2026-01-01T00:00:01",
        }) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[selftest-db] add_event 失败: {e}");
                return 1;
            }
        };
        match s.event_by_id(eid) {
            Ok(Some(ev)) if ev.detail == "rust-selftest" => {}
            _ => {
                eprintln!("[selftest-db] event_by_id 读回不一致");
                return 1;
            }
        }
        if s.set_event_status(eid, "acked", Some("rust"), Some("2026-01-01T00:00:02"))
            .map(|n| n == 0)
            .unwrap_or(true)
        {
            eprintln!("[selftest-db] set_event_status 失败");
            return 1;
        }
        let Ok(Some(ev)) = s.event_by_id(eid) else {
            eprintln!("[selftest-db] 处置后读回失败");
            return 1;
        };
        if ev.status != "acked" {
            eprintln!("[selftest-db] 处置状态未持久化: {}", ev.status);
            return 1;
        }
        let _ = s.zones(cid);
        let _ = s.rules(cid);
        match s.integrity_check() {
            Ok(v) if v == "ok" => {
                println!("[selftest-db] OK schema=v{ver} event={eid}");
                0
            }
            other => {
                eprintln!("[selftest-db] integrity_check 未过: {other:?}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v34_merges_legacy_review_without_reintroducing_its_columns() {
        fn columns(store: &Store) -> Vec<String> {
            store
                .conn()
                .prepare("PRAGMA table_info(events)")
                .unwrap()
                .query_map([], |row| row.get(1))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        }

        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("before.db");
        let path = dir.path().join("candidate.db");
        let store = Store::open(original.to_str().unwrap()).unwrap();
        assert!(store.ensure_schema().unwrap());
        let current = columns(&store);
        assert_eq!(store.schema_version().unwrap(), 34);
        assert!(!current.iter().any(|name| name.starts_with("ai_review")));
        let camera = store.conn_add_camera("fixture", "unused", "file").unwrap();
        store
            .conn()
            .execute_batch(
                "DELETE FROM schema_version WHERE version > 33;
             INSERT OR IGNORE INTO schema_version VALUES (33,'fixture');
             ALTER TABLE events ADD COLUMN ai_review TEXT;
             ALTER TABLE events ADD COLUMN ai_review_ts TEXT;
             ALTER TABLE events ADD COLUMN ai_review_model TEXT;",
            )
            .unwrap();
        let add = |label| {
            store
                .add_event(&NewEvent {
                    ts: "2026-12-06T12:00:00",
                    camera_id: camera,
                    type_: "no_mask",
                    level: 2,
                    track_id: 1,
                    detail: label,
                    snapshot: None,
                })
                .unwrap()
        };
        let old = add("old");
        let both = add("both");
        let none = add("none");
        store.conn().execute(
            "UPDATE events SET ai_review=?1,ai_review_ts='old-time',ai_review_model='old-model' WHERE id IN (?2,?3)",
            params![r#"{"verdict":"violation","reason":"historic evidence"}"#, old, both],
        ).unwrap();
        store.conn().execute(
            "UPDATE events SET vlm_verdict=?1,vlm_ts='new-time',vlm_model='new-model',vlm_prompt_hash='new-prompt',vlm_suppressed=1 WHERE id=?2",
            params![r#"{"verdict":"false_positive","reason":"manual check"}"#, both],
        ).unwrap();
        store.add_delivery(old, "fixture").unwrap();
        store.checkpoint_wal().unwrap();
        drop(store);
        std::fs::copy(&original, &path).unwrap();

        let store = Store::open(path.to_str().unwrap()).unwrap();
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER protect_review BEFORE UPDATE OF vlm_verdict ON events
             WHEN OLD.detail='old' BEGIN SELECT RAISE(ABORT, 'blocked fixture'); END;",
            )
            .unwrap();
        let result = store.migrate();
        println!("migration with rejecting trigger: {result:?}");
        assert!(result.unwrap_err().to_string().contains("blocked fixture"));
        assert_eq!(store.schema_version().unwrap(), 33);
        assert_eq!(
            columns(&store)
                .iter()
                .filter(|s| s.starts_with("ai_review"))
                .count(),
            3
        );
        let fk_after_error: i64 = store
            .conn()
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))
            .unwrap();
        assert_eq!(fk_after_error, 1);
        assert!(store
            .event_by_id(old)
            .unwrap()
            .unwrap()
            .vlm_verdict
            .is_none());

        store
            .conn()
            .execute_batch("DROP TRIGGER protect_review")
            .unwrap();
        for _ in 0..2 {
            assert_eq!(store.migrate().unwrap(), 34);
            assert_eq!(columns(&store), current);
            let old = store.event_by_id(old).unwrap().unwrap();
            assert_eq!(
                old.vlm_verdict.as_deref(),
                Some(r#"{"verdict":"violation","reason":"historic evidence"}"#)
            );
            assert_eq!(old.vlm_ts.as_deref(), Some("old-time"));
            assert_eq!(old.vlm_model.as_deref(), Some("old-model"));
            let both = store.event_by_id(both).unwrap().unwrap();
            assert_eq!(
                both.vlm_verdict.as_deref(),
                Some(r#"{"verdict":"false_positive","reason":"manual check"}"#)
            );
            assert_eq!(both.vlm_ts.as_deref(), Some("new-time"));
            assert_eq!(both.vlm_model.as_deref(), Some("new-model"));
            assert_eq!(both.vlm_prompt_hash.as_deref(), Some("new-prompt"));
            assert_eq!(both.vlm_suppressed, 1);
            assert!(store
                .event_by_id(none)
                .unwrap()
                .unwrap()
                .vlm_verdict
                .is_none());
        }
        let delivery_count: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM alert_deliveries WHERE event_id=?1",
                [old],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(delivery_count, 1);
        assert_eq!(store.integrity_check().unwrap(), "ok");
        assert!(!store
            .conn()
            .prepare("PRAGMA foreign_key_check")
            .unwrap()
            .exists([])
            .unwrap());
        let fresh = Store::open(original.to_str().unwrap()).unwrap();
        assert_eq!(fresh.schema_version().unwrap(), 33);
        assert!(columns(&fresh).iter().any(|s| s == "ai_review"));
        assert!(fresh
            .event_by_id(old)
            .unwrap()
            .unwrap()
            .vlm_verdict
            .is_none());
    }

    #[test]
    fn civil_from_days_known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20454), (2026, 1, 1)); // 复核点
    }

    #[test]
    fn store_roundtrip_on_python_built_db() {
        // 双向兼容：Python 建库（scripts/seed_demo.py 或 Store()）后 Rust 读写。
        // 若 tests 目录旁无现成库则用纯内存自建最小 schema 验证 SQL 契约。
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.db");
        let conn = Connection::open(&p).unwrap();
        conn.execute_batch("CREATE TABLE schema_version(version INTEGER PRIMARY KEY, applied_at TEXT); \
            INSERT INTO schema_version VALUES(12,'2026-01-01T00:00:00'); \
            CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, camera_id INTEGER, type TEXT, \
              level INTEGER, track_id INTEGER, detail TEXT, snapshot TEXT, video TEXT, status TEXT DEFAULT 'new', \
              handled_by TEXT, handled_ts TEXT); \
            CREATE TABLE cameras(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT, source TEXT, type TEXT, \
              status TEXT DEFAULT 'stopped', group_name TEXT DEFAULT '', analyzer TEXT DEFAULT 'python'); \
            CREATE TABLE zones(id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER, name TEXT, polygon TEXT); \
            INSERT INTO zones(camera_id,name,polygon) VALUES(1,'legacy','[[0,0],[10,0],[10,10]]'); \
            CREATE TABLE rules(id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER, zone_id INTEGER, \
              behavior TEXT, level INTEGER, cooldown_s INTEGER, time_start TEXT, time_end TEXT, \
              threshold INTEGER, enabled INTEGER, days_of_week TEXT, holiday_only INTEGER); \
            CREATE TABLE alert_deliveries(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id INTEGER, channel TEXT, \
              status TEXT, attempts INTEGER, last_error TEXT, updated_ts TEXT);").unwrap();
        drop(conn);
        let s = Store::open(p.to_str().unwrap()).unwrap();
        // UX2：v12 存量库先迁移到 v14（events cascade 列；幂等复跑安全），
        // 之后的读写 SELECT 都含新列
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST); // 二次调用不炸
        assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION_LATEST);
        assert_eq!(
            s.zones_spatial(Some(1)).unwrap()[0].spatial,
            ZoneSpatial::default()
        );
        s.add_zone(1, "new", "[[0,0],[10,0],[10,10]]").unwrap();
        assert_eq!(
            s.zones_spatial(Some(1)).unwrap()[1].spatial,
            ZoneSpatial::NEW_ZONE
        );
        let eid = s
            .add_event(&NewEvent {
                camera_id: 1,
                type_: "enter",
                level: 2,
                track_id: 7,
                detail: "Rust 写入",
                snapshot: None,
                ts: "2026-01-01T00:00:01",
            })
            .unwrap();
        let got = s.event_by_id(eid).unwrap().unwrap();
        assert_eq!(got.detail, "Rust 写入");
        assert_eq!(got.status, "new");
        s.set_event_status(eid, "acked", Some("rust"), Some("2026-01-01T00:00:02"))
            .unwrap();
        assert_eq!(s.event_by_id(eid).unwrap().unwrap().status, "acked");
        assert_eq!(s.count_events().unwrap(), 1);
        let d = s.add_delivery(eid, "wecom").unwrap();
        s.update_delivery(d, "ok", 1, None).unwrap();
        assert_eq!(s.integrity_check().unwrap(), "ok");
        s.set_event_vlm(eid, r#"{"persons":1}"#, "2026-01-01T00:00:03")
            .unwrap();
        s.set_event_vlm_suppressed(eid).unwrap();
        let cols: Vec<String> = s
            .conn()
            .prepare("PRAGMA table_info(events)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(cols.contains(&"vlm_verdict".to_string()));
        assert!(cols.contains(&"vlm_ts".to_string()));
        assert!(cols.contains(&"vlm_suppressed".to_string()));
        assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION_LATEST);
    }

    #[test]
    fn migration_records_completed_photo_results_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v20.db");
        let store = Store::open(path.to_str().unwrap()).unwrap();
        store.ensure_schema().unwrap();
        store
            .conn()
            .execute("DELETE FROM schema_version WHERE version >= 21", [])
            .unwrap();
        let cid = store
            .conn_add_camera("Photos", "fixtures", "folder")
            .unwrap();
        store
            .conn()
            .execute(
            "INSERT INTO folder_images(camera_id,path,name,ts,processed_ts,width,persons)
             VALUES(?1,'checked.jpg','checked.jpg','2026-11-23T08:00:00','2026-11-23T08:56:17',1280,1),
                   (?1,'pending.jpg','pending.jpg','2026-11-23T08:00:00','2026-11-23T08:56:18',NULL,0)",
                [cid],
            )
            .unwrap();
        store.migrate().unwrap();
        store.migrate().unwrap();
        let rows = store.events(10, 0, Some(cid), Some("recorded")).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].type_, "photo_check");
        assert_eq!(rows[0].ts, "2026-11-23T08:56:17");
        assert!(rows[0].detail.contains("checked.jpg"));
        assert_eq!(
            store.check_image_path(rows[0].id).unwrap().as_deref(),
            Some("checked.jpg")
        );
    }

    #[test]
    fn fresh_bootstrap_schema_v14_has_cascade_columns() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("fresh.db");
        let s = Store::open(p.to_str().unwrap()).unwrap();
        assert!(s.ensure_schema().unwrap());
        let cols: Vec<String> = s
            .conn()
            .prepare("PRAGMA table_info(events)")
            .unwrap()
            .query_map([], |r| r.get::<_, String>(1))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(cols.iter().any(|c| c == "vlm_verdict"));
        assert_eq!(s.schema_version().unwrap(), SCHEMA_VERSION_LATEST);
        // 验证 WAL 模式已开启
        let jm: String = s
            .conn()
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(jm.to_ascii_lowercase(), "wal");
        // 验证 add_rule 默认写入全周有效 days_of_week
        let _rid = s
            .add_rule(1, None, "enter", 2, 10, None, None, 0, true)
            .unwrap();
        let rules = s.rules_all().unwrap();
        assert_eq!(rules[0].10.as_deref(), Some("1,2,3,4,5,6,7"));
    }

    #[test]
    fn migrate_v15_repairs_broken_days_of_week_zero() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("mig15.db");
        let s = Store::open(p.to_str().unwrap()).unwrap();
        s.ensure_schema().unwrap();
        s.conn()
            .execute("DELETE FROM schema_version WHERE version >= 15", [])
            .unwrap();
        s.conn()
            .execute(
                "INSERT INTO rules(camera_id,zone_id,behavior,level,cooldown_s,threshold,enabled,days_of_week,holiday_only) VALUES(1,NULL,'enter',2,10,0,1,'0',0)",
                [],
            )
            .unwrap();
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
        let rules = s.rules_all().unwrap();
        assert_eq!(rules[0].10.as_deref(), Some("1,2,3,4,5,6,7"));
    }

    #[test]
    fn dataset_sample_crud_and_class_counts() {
        let dir = tempfile::tempdir().unwrap();
        let s = Store::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        s.ensure_schema().unwrap();
        s.migrate().unwrap();
        let boxes = r#"[{"class":"person","x1":1,"y1":2,"x2":30,"y2":40},
                        {"class":"no_gloves","x1":5,"y1":6,"x2":20,"y2":25}]"#;
        let id = s
            .add_dataset_sample(
                "event",
                "7",
                Some(1),
                "dataset_pool/event_7.jpg",
                1280,
                720,
                boxes,
            )
            .unwrap();
        let rows = s.dataset_samples(None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].status, "pending");
        // 类别统计在标注框仍存在时计算
        let counts = s.dataset_class_counts().unwrap();
        assert_eq!(counts.len(), 2);
        assert_eq!(s.update_dataset_sample(id, "[]", "verified").unwrap(), 1);
        assert_eq!(s.delete_dataset_sample(id).unwrap(), 1);
        assert!(s.dataset_samples(None, 10).unwrap().is_empty());
    }

    #[test]
    fn dataset_metadata_preserves_v28_samples_and_remigrates() {
        let s = Store::open(":memory:").unwrap();
        s.ensure_schema().unwrap();
        s.conn()
            .execute_batch(
                "ALTER TABLE dataset_samples DROP COLUMN lighting;
                 ALTER TABLE dataset_samples DROP COLUMN is_hard_negative;
                 ALTER TABLE dataset_samples DROP COLUMN source_fp_spot_id;
                 DELETE FROM schema_version WHERE version>28;
                 INSERT OR IGNORE INTO schema_version VALUES(28, 'test-v28');",
            )
            .unwrap();
        let id = s
            .add_dataset_sample("event", "7", None, "dataset_pool/old.jpg", 4, 4, "[]")
            .unwrap();
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
        let sample = s.dataset_sample_by_id(id).unwrap().unwrap();
        assert_eq!(sample.source_id, "7");
        assert_eq!(sample.lighting, "unknown");
        assert!(!sample.is_hard_negative);
        assert_eq!(sample.source_fp_spot_id, None);
        s.update_dataset_annotations(id, "[]", "verified", Some("low_light"), Some(true))
            .unwrap();
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
        let sample = s.dataset_sample_by_id(id).unwrap().unwrap();
        assert_eq!(sample.lighting, "low_light");
        assert!(sample.is_hard_negative);
    }

    #[test]
    fn semantic_index_is_available_on_every_store_connection() {
        for _ in 0..2 {
            let s = Store::open(":memory:").unwrap();
            let version: String = s
                .conn()
                .query_row("SELECT vec_version()", [], |row| row.get(0))
                .unwrap();
            assert!(version.starts_with('v'));
            s.ensure_schema().unwrap();
            assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
            let table: i64 = s
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE name='vec_event_embeddings'",
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(table, 1);
        }
    }

    #[test]
    fn outbox_schema_is_available_after_old_database_upgrade() {
        let s = Store::open(":memory:").unwrap();
        s.ensure_schema().unwrap();
        s.migrate().unwrap();
        let mut row = s
            .conn()
            .prepare("SELECT event_id, kind, status FROM alert_outbox")
            .unwrap();
        assert!(row.query([]).unwrap().next().unwrap().is_none());
    }

    #[test]
    fn migrate_short_circuits_at_latest_version_without_ddl_churn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v34.db");
        let s = Store::open(path.to_str().unwrap()).unwrap();
        s.ensure_schema().unwrap();
        let before: i64 = s
            .conn()
            .pragma_query_value(None, "schema_version", |r| r.get(0))
            .unwrap();
        assert_eq!(s.migrate().unwrap(), SCHEMA_VERSION_LATEST);
        let after: i64 = s
            .conn()
            .pragma_query_value(None, "schema_version", |r| r.get(0))
            .unwrap();
        assert_eq!(before, after, "v34 migrate must not run CREATE/DROP DDL");
    }

    #[test]
    fn alerts_status_counts_recognizes_retry_and_retrying() {
        let s = Store::open(":memory:").unwrap();
        s.ensure_schema().unwrap();
        let eid = s
            .add_event(&NewEvent {
                camera_id: 1,
                type_: "enter_no_ppe",
                level: 3,
                track_id: 1,
                detail: "d",
                snapshot: None,
                ts: "2026-12-07T10:00:00",
            })
            .unwrap();
        for (ch, st) in [
            ("wecom", "ok"),
            ("wecom", "pending"),
            ("wecom", "retry"),
            ("webhook", "retrying"),
            ("webhook", "failed"),
            ("feishu", "dead_letter"),
        ] {
            let did = s.add_delivery(eid, ch).unwrap();
            s.update_delivery(did, st, 1, None).unwrap();
        }
        let counts = s.alerts_status_counts_sql().unwrap();
        assert_eq!(counts.total, 6);
        assert_eq!(counts.ok, 1);
        assert_eq!(counts.pending, 1);
        assert_eq!(counts.retrying, 2);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.dead_letter, 1);
    }

    #[test]
    fn report_summary_excludes_non_alert_check_and_recovery_events() {
        let s = Store::open(":memory:").unwrap();
        s.ensure_schema().unwrap();
        let cid = s.conn_add_camera("cam1", "x.mp4", "file").unwrap();
        let _ = s
            .add_event(&NewEvent {
                camera_id: cid,
                type_: "enter_no_ppe",
                level: 3,
                track_id: 1,
                detail: "未穿实验服",
                snapshot: None,
                ts: "2026-12-07T10:00:00",
            })
            .unwrap();
        let _ = s
            .add_check_event(cid, "photo_check", "ok", "2026-12-07T10:01:00", None)
            .unwrap();
        let _ = s
            .add_check_event(cid, "video_check", "ok", "2026-12-07T10:02:00", None)
            .unwrap();
        let _ = s
            .add_event(&NewEvent {
                camera_id: cid,
                type_: "alert_resolved",
                level: 2,
                track_id: 1,
                detail: "已恢复",
                snapshot: None,
                ts: "2026-12-07T10:03:00",
            })
            .unwrap();
        let summary = s
            .report_summary("2026-12-07T00:00:00", "2026-12-07T23:59:59")
            .unwrap();
        assert_eq!(summary.total, 1);
        assert_eq!(summary.violation, 1);
        assert_eq!(summary.unhandled, 1);
        assert_eq!(summary.top, vec![(cid, 1)]);
    }

    #[test]
    fn delete_camera_cleans_folder_images_and_compliance_daily() {
        let s = Store::open(":memory:").unwrap();
        s.ensure_schema().unwrap();
        let cid = s.conn_add_camera("cam1", "dir", "folder").unwrap();
        let _ = s
            .add_folder_image(
                cid,
                "a.jpg",
                Some("a.jpg"),
                1,
                10,
                "2026-12-07T10:00:00",
                "2026-12-07T10:00:01",
                Some(640),
                Some(480),
                1,
                0,
                0,
                1,
                "[]",
                "[]",
                false,
                false,
                None,
                None,
            )
            .unwrap();
        s.add_compliance_sample(cid, "2026-12-07", 1, 0, 0).unwrap();
        s.setting_set(&format!("capture.backend.{cid}"), "retina")
            .unwrap();
        assert_eq!(s.delete_camera(cid).unwrap(), 1);
        let fi: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM folder_images WHERE camera_id=?",
                [cid],
                |r| r.get(0),
            )
            .unwrap();
        let cd: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM compliance_daily WHERE camera_id=?",
                [cid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fi, 0);
        assert_eq!(cd, 0);
        assert!(s
            .setting_get(&format!("capture.backend.{cid}"))
            .unwrap()
            .is_none());
    }
}
