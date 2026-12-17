//! ls-jobs 集成测试：与 Python `retention.py` / `backup_data.py` / `escalation.py` 的
//! 关键语义逐条对齐（清理范围、路径安全、宽限期、紧急三档、备份 zip 兼容、升级提醒）。

use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ls_jobs::backup::{self, BackupConfig};
use ls_jobs::escalation::{self, EscalationConfig, EscalationRow};
use ls_store::Store;
use rusqlite::Connection;

fn make_db(dir: &Path) -> PathBuf {
    let path = dir.join("data").join("labsentinel.db");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let c = Connection::open(&path).unwrap();
    for stmt in [
        "CREATE TABLE schema_version(version INTEGER PRIMARY KEY, applied_at TEXT)",
        "CREATE TABLE app_settings(key TEXT PRIMARY KEY, value TEXT NOT NULL)",
        "INSERT INTO schema_version VALUES(13,'2026-01-01T00:00:00')",
        "CREATE TABLE events(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT, camera_id INTEGER, \
         type TEXT, level INTEGER, track_id INTEGER, detail TEXT, snapshot TEXT, video TEXT, \
         status TEXT DEFAULT 'new', handled_by TEXT, handled_ts TEXT, escalated_ts TEXT, \
         ai_review TEXT, ai_review_ts TEXT, ai_review_model TEXT, \
         vlm_verdict TEXT, vlm_ts TEXT, vlm_suppressed INTEGER DEFAULT 0)",
        "CREATE TABLE alert_deliveries(id INTEGER PRIMARY KEY AUTOINCREMENT, event_id INTEGER, \
         channel TEXT, status TEXT DEFAULT 'pending', attempts INTEGER DEFAULT 0, \
         last_error TEXT, updated_ts TEXT)",
        "CREATE TABLE audit_log(id INTEGER PRIMARY KEY AUTOINCREMENT, ts TEXT NOT NULL, \
         request_id TEXT, actor TEXT, action TEXT NOT NULL, target TEXT, status_code INTEGER, \
         detail TEXT)",
        "CREATE TABLE folder_images(id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER NOT NULL, \
         path TEXT NOT NULL, name TEXT, mtime_ns INTEGER NOT NULL DEFAULT 0, \
         size INTEGER NOT NULL DEFAULT 0, ts TEXT NOT NULL, processed_ts TEXT NOT NULL, \
         width INTEGER, height INTEGER, persons INTEGER DEFAULT 0, in_zone INTEGER DEFAULT 0, \
         ppe_no INTEGER DEFAULT 0, ppe_wearing INTEGER DEFAULT 0, zones TEXT, violations TEXT, \
         key INTEGER DEFAULT 0, violation INTEGER DEFAULT 0, event_id INTEGER, snapshot TEXT, \
         error TEXT)",
        "CREATE TABLE alert_silences(id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT, target TEXT, \
         reason TEXT, created_ts TEXT, until_ts TEXT, created_by TEXT)",
    ] {
        c.execute(stmt, []).unwrap();
    }
    drop(c);
    path
}

fn insert_event(
    db: &Path,
    ts: &str,
    type_: &str,
    level: i64,
    snapshot: Option<&str>,
    video: Option<&str>,
    status: &str,
) -> i64 {
    let c = Connection::open(db).unwrap();
    c.execute(
        "INSERT INTO events(ts,camera_id,type,level,track_id,detail,snapshot,video,status) \
         VALUES(?,1,?,?,7,'测试事件',?,?,?)",
        rusqlite::params![ts, type_, level, snapshot, video, status],
    )
    .unwrap();
    c.last_insert_rowid()
}

fn touch_old(path: &Path, age_s: u64) {
    let f = fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(age_s))
        .unwrap();
}

#[test]
fn backup_zip_layout_verify_and_python_tool_compat() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_db(dir.path());
    insert_event(&db, "2026-01-01T00:00:00", "enter", 2, None, None, "new");
    let data = dir.path().join("data");
    let snaps = data.join("snapshots");
    fs::create_dir_all(&snaps).unwrap();
    fs::write(snaps.join("x.jpg"), b"media").unwrap();

    let mut cfg = BackupConfig::for_data_dir(&data);
    cfg.include_media = true;
    let out = dir.path().join("out.zip");
    let outcome = backup::run_backup(&cfg, &out).unwrap();
    assert_eq!(outcome.entries, 3);
    assert_eq!(outcome.media_files, 1);
    assert_eq!(outcome.integrity_check, "ok");

    let mut archive = zip::ZipArchive::new(fs::File::open(&out).unwrap()).unwrap();
    let names: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .map(|s| s.to_string())
        .collect();
    assert!(names.contains(&"manifest.json".to_string()));
    assert!(names.contains(&"labsentinel.db".to_string()));
    assert!(names.contains(&"media/snapshots/x.jpg".to_string()));
    let mut mtext = String::new();
    archive
        .by_name("manifest.json")
        .unwrap()
        .read_to_string(&mut mtext)
        .unwrap();
    let m: serde_json::Value = serde_json::from_str(&mtext).unwrap();
    for key in [
        "created_at",
        "source_data_dir",
        "db_bytes",
        "db_sha256",
        "media_files",
        "media_bytes",
        "integrity_check",
        "tool_version",
    ] {
        assert!(m.get(key).is_some(), "manifest 缺字段 {key}");
    }
    assert_eq!(m["db_sha256"].as_str().unwrap().len(), 64);

    let report = backup::verify_zip(&out).unwrap();
    assert_eq!(report.media_entries, 1);
    assert_eq!(report.integrity_check, "ok");

    // 跨语言兼容：Python backup_data.py verify 必须能读 Rust 产出的 zip。
    let repo = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let script = repo.join("scripts").join("backup_data.py");
    if script.exists() {
        let attempt = std::process::Command::new("python")
            .arg("-I")
            .arg(&script)
            .args(["verify", "--zip"])
            .arg(&out)
            .output();
        match attempt {
            Ok(o) => {
                let stdout = String::from_utf8_lossy(&o.stdout);
                let stderr = String::from_utf8_lossy(&o.stderr);
                assert!(
                    o.status.success(),
                    "Python verify 拒绝 Rust 备份: {stdout} {stderr}"
                );
            }
            Err(_) => eprintln!("跳过：本机无 python，跨语言 zip 兼容未在本轮验证"),
        }
    }
}

#[test]
fn backup_auto_prune_keeps_latest() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_db(dir.path());
    insert_event(&db, "2026-01-01T00:00:00", "enter", 2, None, None, "new");
    let data = dir.path().join("data");
    let mut cfg = BackupConfig::for_data_dir(&data);
    cfg.keep = 1;
    let first = backup::run_auto_backup(&cfg).unwrap();
    let first_path = PathBuf::from(&first.path);
    // 挪成"很旧"的备份，确保第二轮清理能命中
    let old = backup::backup_dir(&cfg).join("auto-20000101-000000.zip");
    fs::rename(&first_path, &old).unwrap();
    touch_old(&old, 86_400 * 365);
    let second = backup::run_auto_backup(&cfg).unwrap();
    let files = backup::auto_files(&cfg);
    assert_eq!(files.len(), 1, "keep=1 只保留最新一份");
    assert!(files[0].ends_with(&second.name));
    assert!(!old.exists());
}

#[test]
fn triggered_backup_shares_write_budget_and_preserves_last_good_zip() {
    use ls_jobs::{disk_budget, Jobs, JobsConfig};
    use std::sync::Arc;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let db = root.join("custom-file.db");
    let store = Store::open(db.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    store.setting_set("storage.max_total_mb", "256").unwrap();
    let mut cfg = JobsConfig::default_for_db(&db);
    cfg.backup.keep = 1;
    let backup_root = backup::backup_dir(&cfg.backup);
    let jobs = Arc::new(Jobs::new(db, cfg));
    let wait = || {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let status = jobs.backup_status();
            if status["running"] == false {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "backup did not settle"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    assert!(jobs.trigger_backup());
    assert!(wait()["last_error"].is_null());
    let first = jobs.backup_last().unwrap();
    let old_path = backup_root.join("auto-20000101-000000.zip");
    fs::rename(first.path, &old_path).unwrap();
    touch_old(&old_path, 86_400);
    let backup_contents = fs::read(&old_path).unwrap();

    let limit = disk_budget::quota_bytes(&store);
    let other_writer = jobs
        .write_budget()
        .reserve(root, limit, 1..=limit, ls_jobs::paths::disk_free_bytes)
        .unwrap();
    assert!(jobs.trigger_backup());
    let error = wait()["last_error"].as_str().unwrap().to_owned();
    assert!(error.contains("存储配额不足"), "{error}");
    assert_eq!(fs::read(&old_path).unwrap(), backup_contents);
    assert_eq!(fs::read_dir(&backup_root).unwrap().count(), 1);
    assert!(!fs::read_dir(root).unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with("backup-snapshot-")));
    drop(other_writer);

    assert!(jobs.trigger_backup());
    assert!(wait()["last_error"].is_null());
    assert!(!old_path.exists());
    let latest = jobs.backup_last().unwrap();
    assert_eq!(
        backup::verify_zip(Path::new(&latest.path))
            .unwrap()
            .integrity_check,
        "ok"
    );
    assert_eq!(jobs.write_budget().stats().reserved, 0);
    println!(
        "shared quota rejected the backup without rotating; retry published {} bytes",
        latest.zip_bytes
    );
}

#[test]
fn backup_restore_is_conservative() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_db(dir.path());
    insert_event(&db, "2026-01-01T00:00:00", "enter", 2, None, None, "new");
    let data = dir.path().join("data");
    let cfg = BackupConfig::for_data_dir(&data);
    let out = dir.path().join("snap.zip");
    backup::run_backup(&cfg, &out).unwrap();

    let c = Connection::open(&db).unwrap();
    c.execute(
        "INSERT INTO events(ts,camera_id,type,level,track_id,detail,status) \
         VALUES('2026-01-02T00:00:00',1,'enter',2,1,'备份后新增','new')",
        [],
    )
    .unwrap();
    drop(c);

    // 无 force：拒绝且不改动
    assert!(backup::restore_zip(&cfg, &out, false, false).is_err());
    let store = Store::open(db.to_str().unwrap()).unwrap();
    assert_eq!(store.count_events().unwrap(), 2);
    drop(store); // Windows 下占着连接会阻止 db 改名

    // force：转存 .bak 后恢复
    let report = backup::restore_zip(&cfg, &out, true, false).unwrap();
    assert_eq!(report.integrity_check, "ok");
    let store = Store::open(db.to_str().unwrap()).unwrap();
    assert_eq!(store.count_events().unwrap(), 1);
    let baks: Vec<_> = fs::read_dir(&data)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_str()
                .is_some_and(|n| n.starts_with("labsentinel.db.bak-"))
        })
        .collect();
    assert_eq!(baks.len(), 1, "覆盖前必须转存 .bak");
}

#[test]
fn escalation_only_unhandled_high_level_once() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_db(dir.path());
    let old = ls_core::time::local_hours_ago_iso(2);
    let target = insert_event(&db, &old, "enter", 3, None, None, "new");
    insert_event(&db, &old, "enter", 1, None, None, "new"); // 级别不足
    insert_event(&db, &old, "enter", 3, None, None, "acked"); // 已处置
    let already = insert_event(&db, &old, "enter", 3, None, None, "new");
    let c = Connection::open(&db).unwrap();
    c.execute(
        "UPDATE events SET escalated_ts='2026-01-01T00:00:00' WHERE id=?",
        [already],
    )
    .unwrap();
    drop(c);

    let store = Store::open(db.to_str().unwrap()).unwrap();
    let cfg = EscalationConfig {
        after_min: 15,
        min_level: 3,
        batch: 20,
        ..EscalationConfig::default()
    };
    let seen = std::sync::Mutex::new(Vec::<String>::new());
    let send = |_row: &EscalationRow, text: &str| {
        seen.lock().unwrap().push(text.to_string());
        true
    };
    let out = escalation::run_once(&store, &cfg, None, Some(&send)).unwrap();
    assert_eq!(out.checked, 1);
    assert_eq!(out.escalated, 1);
    let texts = seen.lock().unwrap();
    assert!(texts[0].contains("⏰ 未处置提醒（已 120 分钟）"));
    assert!(texts[0].contains("有人进入监控区"));

    let c = Connection::open(&db).unwrap();
    let escalated: Option<String> = c
        .query_row(
            "SELECT escalated_ts FROM events WHERE id=?",
            [target],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        escalated.is_some(),
        "提醒后必须写 escalated_ts（失败也标记）"
    );
    drop(c);

    let again = escalation::run_once(&store, &cfg, None, Some(&send)).unwrap();
    assert_eq!(again.checked, 0, "同一事件不重复提醒");
}

#[test]
fn escalation_disabled_when_after_min_zero() {
    let dir = tempfile::tempdir().unwrap();
    let db = make_db(dir.path());
    let store = Store::open(db.to_str().unwrap()).unwrap();
    let cfg = EscalationConfig {
        after_min: 0,
        ..EscalationConfig::default()
    };
    let out = escalation::run_once(&store, &cfg, None, None).unwrap();
    assert_eq!(out.disabled, Some(true));
    assert_eq!(out.escalated, 0);
}

#[test]
fn render_alert_matches_python_default_template() {
    let row = EscalationRow {
        id: 1,
        ts: "2026-01-01T00:00:00".into(),
        camera_id: 3,
        type_: "enter".into(),
        level: 2,
        track_id: 7,
        detail: "张三进入 A 区".into(),
    };
    assert_eq!(
        escalation::render_alert(&row, escalation::DEFAULT_TEMPLATE),
        "⚠️ L2 有人进入监控区 · 2026-01-01T00:00:00\n摄像头 #3 · track 7\n张三进入 A 区"
    );
    let occ = EscalationRow {
        type_: "occupancy_over".into(),
        ..row
    };
    assert!(!escalation::render_alert(&occ, escalation::DEFAULT_TEMPLATE).contains("track"));
}

#[test]
fn escalation_renders_default_dispatch_template_and_modern_event_types() {
    let row = EscalationRow {
        id: 2,
        ts: "2026-12-07T10:00:00".into(),
        camera_id: 5,
        type_: "ppe_policy".into(),
        level: 3,
        track_id: 9,
        detail: "未按区域穿戴要求佩戴护目镜".into(),
    };
    let rendered = escalation::render_alert_with_camera(
        &row,
        "有机合成间",
        ls_dispatch::DEFAULT_ALERT_TEMPLATE,
    );
    assert_eq!(
        rendered,
        "【LabSentinel·严重】防护穿戴不符合当前区域策略\n摄像头：有机合成间\n未按区域穿戴要求佩戴护目镜"
    );
    assert!(!rendered.contains("{severity}"));
    assert!(!rendered.contains("{camera}"));
}

#[test]
fn disk_budget_reserve_does_not_hold_lock_during_free_space_check() {
    let dir = tempfile::tempdir().unwrap();
    let budget = ls_jobs::disk_budget::DiskBudget::default();
    let limit = ls_jobs::disk_budget::DATABASE_HEADROOM + 1024 * 1024;
    let lease = budget
        .reserve(dir.path(), limit, 1024..=4096, |_| {
            // 若在持有互斥锁时调用 free_space，此处调用 stats() 将直接死锁
            let snap = budget.stats();
            assert_eq!(snap.reserved, 0);
            Ok(ls_jobs::disk_budget::DATABASE_HEADROOM + 1024 * 1024)
        })
        .unwrap();
    assert_eq!(lease.maximum(), 4096);
    drop(lease);
    assert_eq!(budget.stats().reserved, 0);
}

#[test]
fn jobs_scheduler_starts_and_stops() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("labsentinel.db");
    let store = Store::open(db.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    store.migrate().unwrap();
    let cfg = ls_jobs::JobsConfig::default_for_db(&db);
    let jobs = std::sync::Arc::new(ls_jobs::Jobs::new(db.clone(), cfg));
    jobs.start();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if jobs.backup_last().is_some() && jobs.backup_status()["running"] == false {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    jobs.stop();
    assert!(jobs.backup_last().is_some(), "调度器已运行首次自动备份");
}

// ---- LS-053：重试退避 / 日报调度纯函数 ----

#[test]
fn retry_backoff_is_exponential_and_capped() {
    assert_eq!(ls_jobs::retry_backoff_s(0), 30);
    assert_eq!(ls_jobs::retry_backoff_s(1), 120);
    assert_eq!(ls_jobs::retry_backoff_s(2), 600);
    assert_eq!(ls_jobs::retry_backoff_s(3), 1800);
    assert_eq!(ls_jobs::retry_backoff_s(4), 3600);
    assert_eq!(ls_jobs::retry_backoff_s(99), 3600);
}

#[test]
fn report_due_respects_time_and_same_day_dedup() {
    assert!(!ls_jobs::report_due(
        false,
        "18:00",
        "19:00",
        "2026-11-22",
        None
    ));
    assert!(!ls_jobs::report_due(
        true,
        "18:00",
        "17:59",
        "2026-11-22",
        None
    ));
    assert!(ls_jobs::report_due(
        true,
        "18:00",
        "18:00",
        "2026-11-22",
        None
    ));
    assert!(ls_jobs::report_due(
        true,
        "18:00",
        "19:00",
        "2026-11-22",
        Some("2026-11-21")
    ));
    assert!(!ls_jobs::report_due(
        true,
        "18:00",
        "19:00",
        "2026-11-22",
        Some("2026-11-22")
    ));
}

#[test]
fn weekly_due_checks_weekday_and_same_week_dedup() {
    // 周一=1；今天周三=3
    assert!(!ls_jobs::weekly_due(
        true,
        1,
        "09:00",
        3,
        "10:00",
        "2026-11-25",
        None
    ));
    assert!(!ls_jobs::weekly_due(
        true,
        1,
        "09:00",
        1,
        "08:59",
        "2026-11-23",
        None
    ));
    assert!(ls_jobs::weekly_due(
        true,
        1,
        "09:00",
        1,
        "09:00",
        "2026-11-23",
        None
    ));
    // 同周已发（周一发过，周三再检查也不发）
    assert!(!ls_jobs::weekly_due(
        true,
        1,
        "09:00",
        3,
        "10:00",
        "2026-11-25",
        Some("2026-11-23")
    ));
}

#[test]
fn report_text_contains_metrics_and_top_cameras() {
    let mut names = std::collections::HashMap::new();
    names.insert(1, "试剂区".to_string());
    let sample = ls_store::ComplianceCounts {
        frames: 7,
        cameras: 1,
        compliant: 3,
        violations: 1,
        unknown: 2,
    };
    let text = ls_jobs::report_text("日报", 10, 3, 2, &[(1, 3)], &names, &sample);
    assert!(text.contains("事件总数：10"));
    assert!(text.contains("警告及严重事件：3"));
    assert!(text.contains("未处置：2"));
    assert!(text.contains("合规率（本地抽样）：75.0%"));
    assert!(text.contains("已判定 4 次，未知 2 次"));
    assert!(text.contains("试剂区（3 次）"));
}

#[test]
fn startup_recovers_interrupted_deliveries_without_requeueing_success() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("retry.db");
    let store = Store::open(db_path.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    let previous = store.add_delivery(900, "webhook").unwrap();
    let success = store.add_delivery(901, "webhook").unwrap();
    store.update_delivery(success, "ok", 1, None).unwrap();
    let jobs = std::sync::Arc::new(ls_jobs::Jobs::new(
        db_path.clone(),
        ls_jobs::JobsConfig::default_for_db(&db_path),
    ));
    jobs.start();
    let active = store.add_delivery(902, "webhook").unwrap();
    let recovered = store.delivery_by_id(previous).unwrap().unwrap();
    assert_eq!(recovered.1, "retry");
    assert!(recovered.3.unwrap().contains("上次进程退出"));
    assert_eq!(store.delivery_by_id(success).unwrap().unwrap().1, "ok");
    assert!(!jobs.retry_now(active).unwrap());
    assert!(jobs.retry_now(previous).unwrap());
    assert_eq!(
        store.delivery_by_id(previous).unwrap().unwrap().1,
        "dead_letter"
    );
    jobs.stop();
}

#[test]
fn retry_consumer_honors_delay_and_manual_retry_reaches_dead_letter() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("retry.db");
    let store = Store::open(db_path.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    let id = store.add_delivery(999, "webhook").unwrap();
    store
        .update_delivery(id, "failed", 1, Some("test failure"))
        .unwrap();
    let jobs = ls_jobs::Jobs::new(
        db_path.clone(),
        ls_jobs::JobsConfig::default_for_db(&db_path),
    );
    jobs.retry_tick();
    assert_eq!(store.delivery_by_id(id).unwrap().unwrap().1, "failed");
    assert!(jobs.retry_now(id).unwrap());
    assert_eq!(store.delivery_by_id(id).unwrap().unwrap().1, "dead_letter");
}

#[test]
fn committed_alert_intent_delivers_once_with_a_receipt() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("outbox.db");
    let store = Store::open(db_path.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    let event_id = store
        .add_event_with_outbox(
            &ls_store::NewEvent {
                camera_id: 1,
                type_: "no_mask",
                level: 2,
                track_id: 5,
                detail: "fixture",
                snapshot: None,
                ts: "2026-11-25T12:00:00",
            },
            ls_store::EventEvidence::default(),
            None,
            Some(ls_store::AlertDispatchKind::Initial),
        )
        .unwrap();

    let receiver = TcpListener::bind("127.0.0.1:0").unwrap();
    receiver.set_nonblocking(true).unwrap();
    let url = format!("http://{}/", receiver.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(8);
        let mut stream = loop {
            match receiver.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "告警投递等待超时");
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("回环接收失败: {error}"),
            }
        };
        // Windows can inherit the listener's nonblocking mode on accept.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut req = BufReader::new(&mut stream);
        let mut idempotency = None;
        let mut length = 0;
        loop {
            let mut line = String::new();
            assert!(req.read_line(&mut line).unwrap() > 0);
            if line == "\r\n" {
                break;
            }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("idempotency-key") {
                    idempotency = Some(value.trim().to_owned());
                } else if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        req.read_exact(&mut vec![0; length]).unwrap();
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .unwrap();
        idempotency
    });

    // 使用新消费者模拟事件提交后、渠道派发前进程退出。
    let jobs = ls_jobs::Jobs::new(
        db_path.clone(),
        ls_jobs::JobsConfig::default_for_db(&db_path),
    );
    jobs.set_alert_channels(vec![(
        ls_dispatch::Channel::Webhook,
        ls_dispatch::ChannelConfig {
            url,
            allow_http: true,
            ..Default::default()
        },
    )]);
    jobs.retry_tick();
    let rows = store.deliveries(None, 10).unwrap();
    assert_eq!(rows.len(), 1, "重启后需消费已提交的告警意图");
    assert_eq!(rows[0].status, "ok");
    assert_eq!(rows[0].attempts, 1);
    let (key, code): (String, i64) = store
        .conn()
        .query_row(
            "SELECT idempotency_key, receipt_code FROM alert_deliveries WHERE event_id=?",
            [event_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(server.join().unwrap().as_deref(), Some(key.as_str()));
    assert_eq!(code, 200);
    assert_eq!(store.recover_interrupted_deliveries().unwrap(), 0);
    jobs.retry_tick();
    assert_eq!(store.deliveries(None, 10).unwrap().len(), 1);
}
