// A4（2026-11-12）：从 main.rs 的 #[cfg(test)] mod tests 迁出。
// 根门面 re-export（handlers/state/util/router）+ 显式 axum/serde 类型导入。
use crate::tests::helpers::*;
use crate::*;
use axum::http::StatusCode;
use tower::ServiceExt;

#[tokio::test]
async fn checks_remain_queryable_without_polluting_alert_disposition_or_ai_review() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let db_path = db.to_str().unwrap();
    let store = ls_store::Store::open(db_path).unwrap();
    let timestamp = format!("{}T00:00:00", ls_core::time::local_today_iso());
    let open_alert = store
        .add_event(&ls_store::NewEvent {
            camera_id: 1,
            type_: "enter",
            level: 2,
            track_id: 1,
            detail: "open",
            snapshot: None,
            ts: &timestamp,
        })
        .unwrap();
    let handled_alert = store
        .add_event(&ls_store::NewEvent {
            camera_id: 1,
            type_: "enter",
            level: 2,
            track_id: 2,
            detail: "handled",
            snapshot: None,
            ts: &timestamp,
        })
        .unwrap();
    store
        .set_event_status(handled_alert, "false_positive", None, None)
        .unwrap();
    store
        .add_check_event(1, "video_check", "recorded check", &timestamp, None)
        .unwrap();
    store
        .finish_event_vlm(
            open_alert,
            r#"{"verdict":"likely_false","reason":"fixture","model":"audit-model"}"#,
            &timestamp,
            false,
            false,
        )
        .unwrap();
    drop(store);
    let app = build_router(test_state(db_path));
    async fn result(app: &axum::Router, path: &str) -> serde_json::Value {
        let response = req(app, "GET", path, None).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        let bytes = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    assert_eq!(result(&app, "/api/system").await["unhandled_today"], 1);
    let checks = result(&app, "/api/events?category=check").await;
    assert_eq!(checks.as_array().unwrap().len(), 1);
    let reviewed = result(&app, "/api/events?ai_verdict=likely_false").await;
    assert_eq!(reviewed.as_array().unwrap().len(), 1);
    assert_eq!(reviewed[0]["id"], open_alert);
    assert_eq!(reviewed[0]["vlm_verdict"]["reason"], "fixture");
    assert_eq!(reviewed[0]["vlm_model"], "audit-model");
    assert_eq!(reviewed[0]["status"], "new");
    assert_ne!(
        result(&app, "/api/events?ai_verdict=none").await[0]["id"],
        open_alert
    );
    let quality = result(&app, "/api/stats/quality?camera_id=1").await;
    assert_eq!(quality["total"], 2);
    assert_eq!(quality["handled"], 1);
    assert_eq!(quality["unhandled"], 1);
    assert_eq!(quality["false_positive_rate"], 1.0);
    assert_eq!(quality["by_camera"][0]["rate"], 1.0);
    assert_eq!(quality["by_ai_verdict"]["likely_false"], 1);
    assert_eq!(quality["by_ai_verdict"]["likely_true"], 0);
}

#[tokio::test]
async fn report_range_matches_aggregated_csv_and_keeps_the_pdf_route_retired() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let db_path = db.to_str().unwrap();
    let store = ls_store::Store::open(db_path).unwrap();
    let camera = store.conn_add_camera("测试", "fixture", "file").unwrap();
    let other = store
        .conn_add_camera("别的机位", "fixture", "file")
        .unwrap();
    for (id, ts, level, name) in [
        (camera, "2024-02-27T23:59:59", 1, "previous"),
        (camera, "2024-02-28T00:00:00", 2, "first"),
        (camera, "2024-02-29T23:59:59", 3, "leap"),
        (other, "2024-02-29T23:59:00", 2, "other-camera"),
        (camera, "2024-03-02T00:00:00", 1, "next"),
    ] {
        store
            .add_event(&ls_store::NewEvent {
                camera_id: id,
                ts,
                level,
                detail: name,
                type_: "enter",
                track_id: 1,
                snapshot: None,
            })
            .unwrap();
    }
    let app = build_router(test_state_cfg_dir(
        db_path,
        "",
        false,
        dir.path().to_str().unwrap(),
    ));
    let params = format!("start_ts=2024-02-28&end_ts=2024-03-01&camera_id={camera}");
    let response = req(&app, "GET", &format!("/api/stats/daily?{params}"), None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    let rows = body["days"].as_array().unwrap();
    let totals: Vec<_> = rows
        .iter()
        .map(|r| (r["date"].as_str().unwrap(), r["total"].as_i64().unwrap()))
        .collect();
    println!("daily totals: {totals:?}");
    assert_eq!(
        totals,
        [("2024-02-28", 1), ("2024-02-29", 1), ("2024-03-01", 0)]
    );
    assert_eq!(rows[0]["l2"], 1);
    assert_eq!(rows[1]["l3"], 1);

    let response = req(
        &app,
        "GET",
        &format!("/api/export/stats.csv?{params}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        body.as_ref(),
        b"date,total,l1,l2,l3\n2024-02-28,1,0,1,0\n2024-02-29,1,0,0,1\n2024-03-01,0,0,0,0\n"
    );

    let response = req(
        &app,
        "GET",
        &format!("/api/export/events.csv?{params}"),
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    let csv = std::str::from_utf8(&body).unwrap();
    assert_eq!(csv.lines().count(), 3);
    assert!(csv.contains(",first\n") && csv.contains(",leap\n"));

    let recent = req(&app, "GET", "/api/stats/daily?days=2", None).await;
    assert_eq!(body_json(recent).await["days"].as_array().unwrap().len(), 2);
    let recent = req(
        &app,
        "GET",
        &format!("/api/export/events.csv?days=2&camera_id={camera}"),
        None,
    )
    .await;
    let body = axum::body::to_bytes(recent.into_body(), 4096)
        .await
        .unwrap();
    assert_eq!(
        body.as_ref(),
        b"id,ts,camera_id,type,level,track_id,status,detail\n"
    );

    for invalid in [
        "start_ts=2024-02-28",
        "start_ts=2024-03-01&end_ts=2024-02-28",
        "start_ts=2025-02-29&end_ts=2025-03-01",
        "start_ts=2024-01-01&end_ts=2024-04-01",
    ] {
        for endpoint in ["/api/stats/daily", "/api/export/stats.csv"] {
            assert_eq!(
                req(&app, "GET", &format!("{endpoint}?{invalid}"), None)
                    .await
                    .status(),
                StatusCode::BAD_REQUEST,
                "{endpoint}?{invalid}"
            );
        }
    }
    assert_eq!(
        req(&app, "GET", "/api/export/monthly.pdf?month=2024-02", None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ==== 2026-11-11 深审简化批：R2-108 对齐 + web_dist 接线 ====

#[tokio::test]
async fn web_dist_static_serving_and_spa_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let web = dir.path().join("web");
    std::fs::create_dir_all(&web).unwrap();
    std::fs::write(web.join("index.html"), "<html>lab-ui</html>").unwrap();
    std::fs::write(web.join("app.js"), b"console.log(1)").unwrap();
    let db = dir.path().join("t.db");
    let st = test_state_custom(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
        true,
        web.to_str().unwrap(),
    );
    let app = build_router(st);
    // 首页直接命中
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let b = http_body_util::BodyExt::collect(r.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(b.as_ref(), b"<html>lab-ui</html>");
    // 未命中路径 → SPA 回退 index.html（vue-router history 模式）
    let app2 = build_router(test_state_custom(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
        true,
        web.to_str().unwrap(),
    ));
    let r2 = app2
        .oneshot(
            axum::http::Request::builder()
                .uri("/events")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    let b2 = http_body_util::BodyExt::collect(r2.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(b2.as_ref(), b"<html>lab-ui</html>");
    // web_dist 为空 → 不挂载静态服务（/ 与未命中路径都 404）
    let dir3 = tempfile::tempdir().unwrap();
    let st3 = test_state_custom(
        dir3.path().join("t3.db").to_str().unwrap(),
        "",
        false,
        dir3.path().to_str().unwrap(),
        true,
        "",
    );
    let app3 = build_router(st3);
    let r3 = app3
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn static_cache_policy_headers() {
    // 2026-11-12：兑现文件头「缓存策略」——/assets/* hash 文件名 immutable，
    // index/SPA 回退 no-cache（协商校验，发版即生效）。
    let dir = tempfile::tempdir().unwrap();
    let web = dir.path().join("web");
    std::fs::create_dir_all(web.join("assets")).unwrap();
    std::fs::write(web.join("index.html"), "<html>lab-ui</html>").unwrap();
    std::fs::write(
        web.join("assets").join("index-abc123.js"),
        b"console.log(1)",
    )
    .unwrap();
    let db = dir.path().join("t.db");
    let st = test_state_custom(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
        true,
        web.to_str().unwrap(),
    );
    let app = build_router(st);

    // /assets/* → immutable 一年
    let r = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/assets/index-abc123.js")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        r.headers()[axum::http::header::CACHE_CONTROL],
        "public, max-age=31536000, immutable"
    );

    // 首页 → no-cache
    let r2 = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(r2.headers()[axum::http::header::CACHE_CONTROL], "no-cache");

    // SPA 回退 → 同样 no-cache
    let r3 = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/events")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK);
    assert_eq!(r3.headers()[axum::http::header::CACHE_CONTROL], "no-cache");
}

#[tokio::test]
async fn read_pool_limits_live_connections_without_blocking_the_writer() {
    use std::{sync::mpsc, thread, time::Duration};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("readers.db");
    seed_schema(&db);
    let st = test_state_cfg_dir(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
    );
    let app = crate::router::build_router(st.clone());
    let failure = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _: rusqlite::Result<()> = st.pool.with_read(|_| panic!("test read failed"));
    }));
    assert!(failure.is_err());
    assert!(st
        .pool
        .with_read(|_| Err::<(), _>(rusqlite::Error::QueryReturnedNoRows))
        .is_err());

    let (entered, started) = mpsc::channel();
    let mut releases = Vec::new();
    let mut readers = Vec::new();
    for _ in 0..4 {
        let pool = st.pool.clone();
        let entered = entered.clone();
        let (release, hold) = mpsc::channel::<()>();
        releases.push(release);
        readers.push(thread::spawn(move || {
            pool.with_read(|store| {
                assert_eq!(
                    store
                        .conn()
                        .pragma_query_value(None, "query_only", |r| r.get::<_, u8>(0))?,
                    1
                );
                entered.send(()).unwrap();
                let _ = hold.recv_timeout(Duration::from_secs(10));
                store.schema_version()
            })
        }));
    }
    drop(entered);
    for _ in 0..4 {
        started.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    let over_limit = st.pool.with_read(|_| Ok(()));
    let listed = req_hdr(&app, "GET", "/api/events", None, &[]).await;
    let status = req_hdr(&app, "GET", "/api/system", None, &[]).await;
    let write = st
        .pool
        .with_write(|store| store.setting_set("fixture.reader_pool", "writer-ok"));
    drop(releases);
    for reader in readers {
        assert!(reader.join().unwrap().unwrap() > 0);
    }
    println!(
        "all four read leases checked out: extra_read_accepted={} events={} system={}",
        over_limit.is_ok(),
        listed.status(),
        status.status()
    );
    write.unwrap();
    assert!(over_limit.is_err());
    assert_eq!(listed.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(listed.headers()["retry-after"], "1");
    assert_eq!(status.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        st.pool
            .with_read(|store| store.setting_get("fixture.reader_pool"))
            .unwrap()
            .as_deref(),
        Some("writer-ok")
    );
    let listed = req_hdr(&app, "GET", "/api/events", None, &[]).await;
    assert_eq!(listed.status(), StatusCode::OK);
}
