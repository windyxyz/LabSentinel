// A4（2026-11-12）：从 main.rs 的 #[cfg(test)] mod tests 迁出。
// 根门面 re-export（handlers/state/util/router）+ 显式 axum/serde 类型导入。
use crate::tests::helpers::*;
use crate::*;
use axum::http::StatusCode;
use serde_json::json;
use tower::ServiceExt;

#[tokio::test]
async fn retired_actuator_returns_not_found() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("actuator.db");
    let db = path.to_str().unwrap();
    ls_store::Store::open(db).unwrap().ensure_schema().unwrap();
    let app = build_router(test_state_cfg_dir(
        db,
        "",
        false,
        temp.path().to_str().unwrap(),
    ));
    let endpoint = "/api/alerts/actuator";
    assert_eq!(
        req(&app, "GET", endpoint, None).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        req(
            &app,
            "PUT",
            endpoint,
            Some(json!({"target": {"type": "http", "url": "http://192.168.1.9/signal"}}))
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn audit_pack_exports_filtered_evidence_and_verifiable_manifest() {
    use std::io::{Cursor, Read};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("audit.db");
    let root = temp.path().join("data");
    std::fs::create_dir(&root).unwrap();
    let db = path.to_str().unwrap();
    let store = ls_store::Store::open(db).unwrap();
    store.ensure_schema().unwrap();
    let add = |camera_id, detail, snapshot, provenance| {
        store
            .add_event_with_provenance(
                &ls_store::NewEvent {
                    camera_id,
                    type_: "no_mask",
                    level: 2,
                    track_id: 1,
                    detail,
                    snapshot,
                    ts: "2026-11-25T12:00:00",
                },
                ls_store::EventEvidence::default(),
                provenance,
            )
            .unwrap()
    };
    let cid = store.conn_add_camera("Local", "fixture", "rtsp").unwrap();
    let other = store.conn_add_camera("Other", "fixture", "rtsp").unwrap();
    std::fs::write(root.join("photo.jpg"), b"\xff\xd8\xffsafe-fixture").unwrap();
    std::fs::write(temp.path().join("outside.mp4"), b"not-in-export").unwrap();
    let settings = r#"{"model":"fixture"}"#;
    let provenance = crate::util::sha256_hex(settings.as_bytes());
    let first = add(
        cid,
        "=HYPERLINK(\"<script>\")",
        Some("photo.jpg"),
        Some((provenance.as_str(), settings)),
    );
    let second = add(other, "out of filter", None, None);
    assert!(store.start_event_recording(first).unwrap());
    store
        .event_recording_failed(first, "fixture_no_video")
        .unwrap();
    store.set_event_video(first, "../outside.mp4").unwrap();
    let st = test_state_cfg_dir(db, "", false, root.to_str().unwrap());
    let app = build_router(st.clone());
    let url = format!("/api/export/audit-pack.zip?camera_id={cid}");
    let full = HeldReadPool::fill(&st);
    let busy = req(&app, "GET", &url, None).await;
    println!("audit status with four leased readers: {}", busy.status());
    drop(full);
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.headers()["retry-after"], "1");
    let response = req(&app, "GET", &url, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["content-type"], "application/zip");
    // A staged download retains disk space, not the database reader.
    let readers_while_downloading = HeldReadPool::fill(&st);
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    drop(readers_while_downloading);
    let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
    fn entry(zip: &mut zip::ZipArchive<Cursor<axum::body::Bytes>>, name: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        zip.by_name(name).unwrap().read_to_end(&mut bytes).unwrap();
        bytes
    }
    let index: serde_json::Value = serde_json::from_slice(&entry(&mut zip, "events.json")).unwrap();
    assert_eq!(index["events"].as_array().unwrap().len(), 1);
    assert_eq!(index["events"][0]["id"], first);
    assert_eq!(
        index["events"][0]["recording"]["reason"],
        "fixture_no_video"
    );
    assert_eq!(index["events"][0]["provenance"]["integrity"], "verified");
    assert_eq!(
        entry(&mut zip, &format!("provenance/{provenance}.json")),
        settings.as_bytes()
    );
    assert_eq!(index["events"][0]["media"]["video"]["state"], "unavailable");
    assert!(!zip
        .file_names()
        .map(Result::unwrap)
        .any(|name| name.contains("outside") || name.starts_with(&format!("media/{second}/"))));
    let html = String::from_utf8(entry(&mut zip, "index.html")).unwrap();
    assert!(html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>"));
    let csv = String::from_utf8(entry(&mut zip, "events.csv")).unwrap();
    assert!(csv.contains("'=HYPERLINK"));
    let manifest = String::from_utf8(entry(&mut zip, "manifest.sha256")).unwrap();
    assert_eq!(manifest.lines().count(), zip.len() - 1);
    for line in manifest.lines() {
        let (hash, name) = line.split_once("  ").unwrap();
        assert_eq!(
            crate::util::sha256_hex(&entry(&mut zip, name)),
            hash,
            "{name}"
        );
    }
}

#[tokio::test]
async fn mcp_is_disabled_by_default_and_uses_only_its_own_bearer_credentials() {
    use axum::{body::Body, extract::ConnectInfo, http::Request};
    use std::net::SocketAddr;

    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("mcp.db");
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    let camera = store
        .conn_add_camera("allowed", "fixture.mp4", "file")
        .unwrap();
    let other = store
        .conn_add_camera("outside scope", "fixture.mp4", "file")
        .unwrap();
    let add = |camera_id| {
        store
            .add_event(&ls_store::NewEvent {
                camera_id,
                type_: "no_mask",
                level: 2,
                track_id: 1,
                detail: "fixture",
                snapshot: None,
                ts: "2026-11-25T12:00:00",
            })
            .unwrap()
    };
    let event = add(camera);
    let outside = add(other);
    let app = build_router(test_state_cfg_dir(
        db.to_str().unwrap(),
        "admin-test",
        true,
        temp.path().to_str().unwrap(),
    ));
    async fn send(
        app: &axum::Router,
        method: &str,
        path: &str,
        body: serde_json::Value,
        headers: &[(&str, &str)],
    ) -> axum::response::Response {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("host", "127.0.0.1")
            .header("content-type", "application/json")
            .extension(ConnectInfo(
                "127.0.0.1:37800".parse::<SocketAddr>().unwrap(),
            ));
        for &(name, value) in headers {
            request = request.header(name, value);
        }
        app.clone()
            .oneshot(request.body(Body::from(body.to_string())).unwrap())
            .await
            .unwrap()
    }
    let rpc = json!({"jsonrpc":"2.0","id":1,"method":"tools/list"});
    let config = send(
        &app,
        "GET",
        "/api/mcp/config",
        json!(null),
        &[("x-admin-token", "admin-test")],
    )
    .await;
    assert_eq!(config.status(), StatusCode::OK);
    assert_eq!(body_json(config).await["enabled"], false);
    assert_eq!(
        send(&app, "POST", "/mcp", rpc.clone(), &[]).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &app,
            "PUT",
            "/api/mcp/config",
            json!({"enabled":true}),
            &[("x-admin-token", "admin-test")]
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/mcp",
            rpc.clone(),
            &[
                ("cookie", "ls_session=fake"),
                ("x-admin-token", "admin-test")
            ]
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
    let issue = send(
        &app,
        "POST",
        "/api/mcp/tokens",
        json!({"name":"fixture","scope":"read_only","ttl_days":1}),
        &[("x-admin-token", "admin-test")],
    )
    .await;
    assert_eq!(issue.status(), StatusCode::CREATED);
    let issued = body_json(issue).await;
    let bearer = format!("Bearer {}", issued["token"].as_str().unwrap());
    let remote = Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "127.0.0.1")
        .header("content-type", "application/json")
        .header("authorization", &bearer)
        .extension(ConnectInfo(SocketAddr::from(([192, 0, 2, 10], 37800))))
        .body(Body::from(rpc.to_string()))
        .unwrap();
    assert_eq!(
        app.clone().oneshot(remote).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        send(
            &app,
            "POST",
            "/mcp",
            rpc.clone(),
            &[
                ("authorization", &bearer),
                ("origin", "https://external.example")
            ]
        )
        .await
        .status(),
        StatusCode::FORBIDDEN
    );
    let tools = send(
        &app,
        "POST",
        "/mcp",
        rpc.clone(),
        &[("authorization", &bearer)],
    )
    .await;
    assert_eq!(tools.status(), StatusCode::OK);
    assert_eq!(
        body_json(tools).await["result"]["tools"]
            .as_array()
            .unwrap()
            .len(),
        11
    );
    let path = format!("/api/mcp/tokens/{}", issued["id"].as_i64().unwrap());
    assert_eq!(
        send(
            &app,
            "DELETE",
            &path,
            json!(null),
            &[("x-admin-token", "admin-test")]
        )
        .await
        .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        send(&app, "POST", "/mcp", rpc, &[("authorization", &bearer)])
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );

    let admin = [("x-admin-token", "admin-test")];
    let invalid_policy = send(
        &app,
        "PUT",
        "/api/mcp/config",
        json!({"allowed_write_tools":["stop_camera"]}),
        &admin,
    )
    .await;
    assert_eq!(invalid_policy.status(), StatusCode::CONFLICT);
    let approved = send(
        &app,
        "PUT",
        "/api/mcp/config",
        json!({"allowed_write_tools":["add_event_note"]}),
        &admin,
    )
    .await;
    assert_eq!(approved.status(), StatusCode::OK);
    let issued = body_json(
        send(
            &app,
            "POST",
            "/api/mcp/tokens",
            json!({"name":"scoped","scope":"policy","camera_ids":[camera]}),
            &admin,
        )
        .await,
    )
    .await;
    let scoped_bearer = format!("Bearer {}", issued["token"].as_str().unwrap());
    let scoped = [("authorization", scoped_bearer.as_str())];
    let invoke = |name, arguments| json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
    let list = body_json(
        send(
            &app,
            "POST",
            "/mcp",
            invoke("list_events", json!({})),
            &scoped,
        )
        .await,
    )
    .await;
    let visible = list["result"]["structuredContent"]["events"]
        .as_array()
        .unwrap();
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0]["id"], event);
    let denied = body_json(
        send(
            &app,
            "POST",
            "/mcp",
            invoke(
                "add_event_note",
                json!({"event_id":outside,"text":"foreign"}),
            ),
            &scoped,
        )
        .await,
    )
    .await;
    assert_eq!(denied["error"]["code"], -32003);
    let allowed = body_json(
        send(
            &app,
            "POST",
            "/mcp",
            invoke(
                "add_event_note",
                json!({"event_id":event,"text":"permitted"}),
            ),
            &scoped,
        )
        .await,
    )
    .await;
    assert_eq!(store.event_notes(event).unwrap().len(), 1);
    assert!(store.event_notes(outside).unwrap().is_empty());
    let mut receipt = allowed["result"]["structuredContent"]["_receipt"].clone();
    assert_eq!(receipt["claims"]["events"][0]["event_id"], event);
    let verified = body_json(
        send(
            &app,
            "POST",
            "/api/mcp/receipts/verify",
            receipt.clone(),
            &admin,
        )
        .await,
    )
    .await;
    assert_eq!(verified["valid"], true);
    receipt["claims"]["events"][0]["event_id"] = json!(outside);
    let invalid =
        body_json(send(&app, "POST", "/api/mcp/receipts/verify", receipt, &admin).await).await;
    assert_eq!(invalid["valid"], false);
    let (rows, _) = store
        .audit_list(20, 0, Some("mcp:add_event_note"), None)
        .unwrap();
    assert!(rows.iter().any(|row| row
        .detail
        .as_deref()
        .is_some_and(|text| text.contains("denied"))));
    assert!(rows
        .iter()
        .any(|row| row.target.as_deref() == Some(&event.to_string())));
    let write_tools = [
        "trigger_folder_scan",
        "trigger_event_vlm_review",
        "add_event_note",
        "triage_event",
        "start_camera",
        "delete_alert_silence",
        "stop_camera",
        "create_alert_silence",
        "toggle_rule",
    ];
    let tools_list = json!({"jsonrpc":"2.0","id":2,"method":"tools/list"});
    let update = |names: &[&str]| json!({"allowed_write_tools":names,"confirm_high_risk":true});
    for tool in write_tools {
        assert_eq!(
            send(&app, "PUT", "/api/mcp/config", update(&[tool]), &admin)
                .await
                .status(),
            StatusCode::OK
        );
        let list = body_json(send(&app, "POST", "/mcp", tools_list.clone(), &scoped).await).await;
        let visible = list["result"]["tools"].as_array().unwrap();
        assert_eq!(visible.len(), 12, "{tool}");
        assert!(visible.iter().any(|entry| entry["name"] == tool));
    }
    assert_eq!(
        send(&app, "PUT", "/api/mcp/config", update(&write_tools), &admin)
            .await
            .status(),
        StatusCode::OK
    );
    let list = body_json(send(&app, "POST", "/mcp", tools_list, &scoped).await).await;
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 20);
    for forbidden in [
        "delete_camera",
        "delete_event",
        "list_face_people",
        "set_config",
    ] {
        let denied =
            body_json(send(&app, "POST", "/mcp", invoke(forbidden, json!({})), &scoped).await)
                .await;
        assert_eq!(denied["error"]["code"], -32003, "{forbidden}");
    }
    store
        .conn()
        .execute(
            "UPDATE mcp_tokens SET expires_at=0 WHERE id=?",
            [issued["id"].as_i64().unwrap()],
        )
        .unwrap();
    assert_eq!(
        send(
            &app,
            "POST",
            "/mcp",
            invoke("list_events", json!({})),
            &scoped
        )
        .await
        .status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn event_thumbnail_remains_available_without_cache_space() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("thumb.db");
    seed_schema(&db);
    let db = db.to_str().unwrap();
    let store = ls_store::Store::open(db).unwrap();
    let camera = store
        .conn_add_camera("camera", "fixture.mp4", "file")
        .unwrap();
    let snapshot =
        ls_jobs::media::encode_jpeg(&image::DynamicImage::new_rgb8(640, 360), 82).unwrap();
    std::fs::create_dir(temp.path().join("snapshots")).unwrap();
    std::fs::write(temp.path().join("snapshots/event.jpg"), &snapshot).unwrap();
    let id = store
        .add_event(&ls_store::NewEvent {
            camera_id: camera,
            type_: "no_mask",
            level: 2,
            track_id: 1,
            detail: "fixture",
            snapshot: Some("snapshots/event.jpg"),
            ts: "2026-12-05T12:00:00",
        })
        .unwrap();
    store.setting_set("storage.max_total_mb", "256").unwrap();
    // Simulate a tight quota without writing allocated blocks to the host's disk.
    let filler = temp.path().join("existing.bin");
    std::fs::File::create(&filler)
        .unwrap()
        .set_len(192 * 1024 * 1024)
        .unwrap();
    let uri = format!("/api/events/{id}/thumb");
    let query = |app: Router, uri: String| async move {
        let response = req(&app, "GET", &uri, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-type"], "image/jpeg");
        http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes()
    };
    let cache = temp.path().join(format!("thumbs/ev_{id}.jpg"));
    let app = build_router(test_state_cfg_dir(
        db,
        "",
        false,
        temp.path().to_str().unwrap(),
    ));
    let limited = query(app.clone(), uri.clone()).await;
    let image = ls_jobs::media::decode_image(&limited).unwrap();
    assert_eq!((image.width(), image.height()), (320, 180));
    assert!(!cache.exists());
    store.setting_set("storage.max_total_mb", "512").unwrap();
    let persisted = query(app, uri).await;
    assert_eq!(std::fs::read(&cache).unwrap(), persisted.as_ref());
    assert_eq!(limited, persisted);
    assert_eq!(
        std::fs::read(temp.path().join("snapshots/event.jpg")).unwrap(),
        snapshot
    );
    println!("thumbnail HTTP 200 in both cases; no cache at 256 MiB, cached at 512 MiB");
}

#[tokio::test]
async fn event_video_supports_bounded_range_playback() {
    use axum::{body::Body, http::Request};

    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("evidence.db");
    let db = path.to_str().unwrap();
    let root = temp.path().to_str().unwrap();
    let store = ls_store::Store::open(db).unwrap();
    store.ensure_schema().unwrap();
    let camera = store
        .conn_add_camera("camera", "fixture.mp4", "file")
        .unwrap();
    let id = store
        .add_event(&ls_store::NewEvent {
            camera_id: camera,
            type_: "no_mask",
            level: 2,
            track_id: 1,
            detail: "fixture",
            snapshot: None,
            ts: "2026-11-25T12:00:00",
        })
        .unwrap();
    std::fs::write(temp.path().join("event.mp4"), b"0123456789").unwrap();
    store.set_event_video(id, "event.mp4").unwrap();
    let app = build_router(test_state_cfg_dir(db, "", false, root));
    let response = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/events/{id}/video"))
                .header("host", "127.0.0.1")
                .header("range", "bytes=3-5")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.headers()["content-range"], "bytes 3-5/10");
    let bytes = http_body_util::BodyExt::collect(response.into_body())
        .await
        .unwrap()
        .to_bytes();
    assert_eq!(&bytes[..], b"345");
}

#[tokio::test]
async fn scene_pack_preview_protects_custom_rules_and_is_idempotent() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("scenes.db");
    let path = db.to_str().unwrap();
    let store = ls_store::Store::open(path).unwrap();
    store.ensure_schema().unwrap();
    let first = store.conn_add_camera("First", "input.mp4", "file").unwrap();
    let second = store
        .conn_add_camera("Second", "input.mp4", "file")
        .unwrap();
    let app = build_router(test_state(path));
    let new_choice =
        |pack| json!({"pack_id": pack, "targets": [{"camera_id": first}, {"camera_id": second} ]});
    let mut first_choice = new_choice("wet_chem");
    let preview = body_json(
        req(
            &app,
            "POST",
            "/api/scene-packs/preview",
            Some(first_choice.clone()),
        )
        .await,
    )
    .await;
    first_choice["preview_hash"] = preview["preview_hash"].clone();
    let applied = body_json(
        req(
            &app,
            "POST",
            "/api/scene-packs/apply",
            Some(first_choice.clone()),
        )
        .await,
    )
    .await;
    assert_eq!(applied["applied"], 2);
    assert_eq!(
        store.lab_rules(first).unwrap().ppe_policies,
        store.lab_rules(second).unwrap().ppe_policies
    );
    assert_eq!(
        req(
            &app,
            "POST",
            "/api/scene-packs/apply",
            Some(first_choice.clone())
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    let no_change = body_json(
        req(
            &app,
            "POST",
            "/api/scene-packs/preview",
            Some(new_choice("wet_chem")),
        )
        .await,
    )
    .await;
    assert_eq!(no_change["changes"][0]["action"], "unchanged");
    let conflict = body_json(
        req(
            &app,
            "POST",
            "/api/scene-packs/preview",
            Some(new_choice("biosafety")),
        )
        .await,
    )
    .await;
    assert_eq!(conflict["changes"][0]["action"], "conflict");
}

#[tokio::test]
async fn laboratory_rules_validate_and_apply_atomically() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("lab.db");
    let path = db.to_str().unwrap();
    let store = ls_store::Store::open(path).unwrap();
    store.ensure_schema().unwrap();
    let camera = store.conn_add_camera("Camera", "test.mp4", "file").unwrap();
    let state = test_state(path);
    let app = build_router(state.clone());
    let endpoint = format!("/api/cameras/{camera}/lab-rules");
    let initial = body_json(req(&app, "GET", &endpoint, None).await).await;
    assert_eq!(initial["ppe_policies"], json!([]));
    let specification = json!({
        "reference_lines":[{"name":"橱前", "kind":"hood_lean", "points":[[0.15,0.45],[0.75,0.45]]}],
        "ppe_policies":[{"alternatives":[["coat", "mask"],["coat","gloves","goggles"]]}],
        "fixed_checks":[{"kind":"spill_or_leak","roi":[0.2,0.35,0.7,0.85],"hold_s":4}]
    });
    let saved = req(&app, "PUT", &endpoint, Some(specification.clone())).await;
    assert_eq!(saved.status(), StatusCode::OK);
    assert_eq!(
        state
            .workers
            .policy_revision
            .load(std::sync::atomic::Ordering::Acquire),
        1
    );
    let mut bad = specification.clone();
    bad["ppe_policies"][0]["zone_id"] = json!(123_456);
    let rejected = req(&app, "PUT", &endpoint, Some(bad)).await;
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let updated = body_json(req(&app, "GET", &endpoint, None).await).await;
    assert_eq!(
        updated["ppe_policies"][0]["alternatives"],
        specification["ppe_policies"][0]["alternatives"]
    );
    assert_eq!(updated["fixed_checks"][0]["kind"], "spill_or_leak");
}

#[tokio::test]
async fn analysis_source_settings_persist_without_exposing_stream_credentials() {
    let temp = tempfile::tempdir().unwrap();
    let db = temp.path().join("analysis.db");
    let path = db.to_str().unwrap();
    let store = ls_store::Store::open(path).unwrap();
    store.ensure_schema().unwrap();
    let cid = store
        .conn_add_camera("cam", "rtsp://localhost/main", "rtsp")
        .unwrap();
    let app = build_router(test_state(path));
    let endpoint = format!("/api/cameras/{cid}/analysis-source");
    let substream = "rtsp://operator:fixture-secret@localhost/sub";
    assert_eq!(
        req(
            &app,
            "PUT",
            &endpoint,
            Some(json!({"mode":"substream","source":"file:///video.mp4"}))
        )
        .await
        .status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    let saved = body_json(
        req(
            &app,
            "PUT",
            &endpoint,
            Some(json!({"mode":"substream","source":substream,"capture_backend":"ffmpeg"})),
        )
        .await,
    )
    .await;
    assert_eq!(saved["analysis_mode"], "substream");
    assert_eq!(saved["capture_preference"], "ffmpeg");
    assert_eq!(
        store.camera(cid).unwrap().unwrap().analysis_source,
        substream
    );
    let visible = body_json(req(&app, "GET", "/api/cameras", None).await).await;
    assert_eq!(visible[0]["analysis_mode"], "substream");
    assert_eq!(visible[0]["capture_preference"], "ffmpeg");
    assert!(!visible.to_string().contains("fixture-secret"));
    let relay = body_json(req(&app, "PUT", &endpoint, Some(json!({"mode":"relay"}))).await).await;
    assert_eq!(relay["analysis_mode"], "relay");
    assert_eq!(relay["capture_preference"], "ffmpeg");
    let camera = store.camera(cid).unwrap().unwrap();
    assert!(camera.analysis_shared);
    assert!(camera.analysis_source.is_empty());
    let invalid = req(&app, "PUT", &endpoint, Some(json!({"mode":"invalid_mode"}))).await;
    assert_eq!(invalid.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(store.camera(cid).unwrap().unwrap().analysis_shared);
    let restored = body_json(
        req(
            &app,
            "PUT",
            &endpoint,
            Some(json!({"mode":"relay","capture_backend":"ffmpeg"})),
        )
        .await,
    )
    .await;
    assert_eq!(restored["capture_preference"], "ffmpeg");
}

#[tokio::test]
async fn dahua_create_persists_main_and_substream_without_echoing_password() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("dahua.db");
    let path = database.to_str().unwrap();
    let store = ls_store::Store::open(path).unwrap();
    store.ensure_schema().unwrap();
    let app = build_router(test_state(path));
    let result = req(
        &app,
        "POST",
        "/api/cameras",
        Some(json!({
            "name": "NVR", "type": "rtsp", "group_name": "Lab",
            "dahua": {"host":"192.168.1.10","port":554,"channel":3,
                      "username":"operator","password":"fixture-secret","substream":true}
        })),
    )
    .await;
    assert_eq!(result.status(), StatusCode::OK);
    let created = body_json(result).await;
    assert!(!created.to_string().contains("fixture-secret"));
    let camera = store
        .camera(created["id"].as_i64().unwrap())
        .unwrap()
        .unwrap();
    assert!(camera.source.ends_with("channel=3&subtype=0"));
    assert!(camera.analysis_source.ends_with("channel=3&subtype=1"));
    assert_eq!(camera.group_name, "Lab");
}

#[tokio::test]
async fn dataset_export_contains_only_verified_samples_with_normalized_labels() {
    use std::io::Read;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("dataset.db");
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    let pool = dir.path().join("dataset_pool");
    std::fs::create_dir(&pool).unwrap();
    let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(&vec![100; 100 * 100 * 3], 100, 100).unwrap();
    let boxes = r#"[{"class":"person","x1":25,"y1":25,"x2":75,"y2":75}]"#;
    for n in 0..6 {
        let name = format!("sample{n}.jpg");
        std::fs::write(pool.join(&name), &jpeg).unwrap();
        let id = store
            .add_dataset_sample(
                "event",
                &n.to_string(),
                None,
                &format!("dataset_pool/{name}"),
                100,
                100,
                boxes,
            )
            .unwrap();
        if n < 5 {
            store.update_dataset_sample(id, boxes, "verified").unwrap();
        }
    }
    let app = build_router(test_state_cfg_dir(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
    ));
    let response = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/dataset/export.zip")
                .header("host", "localhost")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
    let names: Vec<_> = zip
        .file_names()
        .map(|name| name.unwrap().into_owned())
        .collect();
    assert_eq!(
        names
            .iter()
            .filter(|name| name.starts_with("images/train/"))
            .count(),
        4
    );
    assert_eq!(
        names
            .iter()
            .filter(|name| name.starts_with("images/val/"))
            .count(),
        1
    );
    assert!(!names.iter().any(|name| name.ends_with("event_6.jpg")));
    let label_name = names
        .iter()
        .find(|name| name.starts_with("labels/val/"))
        .unwrap();
    let mut label = String::new();
    zip.by_name(label_name)
        .unwrap()
        .read_to_string(&mut label)
        .unwrap();
    assert_eq!(label, "7 0.500000 0.500000 0.500000 0.500000");
    assert!(zip.by_name("data.yaml").is_ok());
}

#[tokio::test]
async fn detections_socket_enforces_host_and_remote_guard_and_delivers_frames() {
    use futures_util::StreamExt;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("detections.db");
    seed_schema(&db);
    let st = test_state_cfg_dir(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
    );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!("ws://{}/ws/detections/42", listener.local_addr().unwrap());
    let app = build_router(st.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut invalid = url.clone().into_client_request().unwrap();
    invalid
        .headers_mut()
        .insert("host", "invalid.example".parse().unwrap());
    let mut unauth_remote = url.clone().into_client_request().unwrap();
    unauth_remote
        .headers_mut()
        .insert("x-forwarded-for", "203.0.113.5".parse().unwrap());
    for (request, status) in [(invalid, 400), (unauth_remote, 403)] {
        match tokio_tungstenite::connect_async(request).await {
            Err(tokio_tungstenite::tungstenite::Error::Http(response)) => {
                assert_eq!(response.status().as_u16(), status)
            }
            other => panic!("expected HTTP rejection, got {other:?}"),
        }
    }
    let authorized = url.into_client_request().unwrap();
    let (mut socket, _) = tokio_tungstenite::connect_async(authorized).await.unwrap();
    assert!(st.detections.subscribed(99).is_none());
    let other = st.detections.subscribe(99);
    let _other_receiver = other.subscribe();
    other.send(json!({"camera_id": 99}).to_string()).unwrap();
    let frame = json!({"camera_id":42,"ts":"2026-11-22T08:00:00","img_w":1280,"img_h":720,"tracks":[],"zones":[]});
    st.detections
        .subscribed(42)
        .unwrap()
        .send(frame.to_string())
        .unwrap();
    let received = tokio::time::timeout(std::time::Duration::from_secs(2), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(received.to_text().unwrap()).unwrap(),
        frame
    );
    server.abort();
}

#[tokio::test]
async fn sensitivity_preset_updates_person_and_ppe_thresholds() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("preset.db");
    seed_schema(&db);
    let state = test_state_cfg(db.to_str().unwrap(), "", false);
    let app = build_router(state);
    let response = req(
        &app,
        "PUT",
        "/api/detect/config",
        Some(json!({"sensitivity": "sensitive"})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    let camera = store.conn_add_camera("preset", "fixture", "file").unwrap();
    let config = crate::worker::WorkerConfig::from_db(&store, camera)
        .unwrap()
        .unwrap();
    assert_eq!(config.detector.conf, 0.32);
    assert_eq!(crate::worker::ppe_thresholds(&store, true), (0.42, 0.40));
    let response = req(&app, "GET", "/api/detect/config", None).await;
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let prefs: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(prefs["sensitivity"], "sensitive");

    let bad = req(
        &app,
        "PUT",
        "/api/detect/config",
        Some(json!({"sensitivity": 4})),
    )
    .await;
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        store.setting_get("detector.conf").unwrap().as_deref(),
        Some("0.32")
    );
}

#[tokio::test]
async fn detection_runtime_migrates_old_preferences_and_rejects_partial_writes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("runtime.db");
    seed_schema(&db);
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    store.setting_set("runtime.ep", "cpu").unwrap();
    let app = build_router(test_state_cfg(db.to_str().unwrap(), "", false));
    let response = req(&app, "GET", "/api/detect/config", None).await;
    let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
        .await
        .unwrap();
    let prefs: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert!(matches!(
        prefs["runtime"]["backend"].as_str(),
        Some("dml" | "auto_vulkan" | "vulkan")
    ));
    assert_eq!(prefs["runtime"]["ep"], "dml");
    assert_eq!(prefs["runtime"]["camera_devices"], json!([]));

    for invalid in [
        json!({"backend": "dml", "gpu_id": "vulkan:-1"}),
        json!({"backend": "dml", "gpu_id": "luid:123456789abcdefz"}),
        json!({"backend": "dml", "gpu_id": "luid:0000000000000000"}),
        json!({"backend": "dml", "gpu_id": "uuid:00000000000000000000000000000000"}),
        json!({"backend": "dml", "gpu_id": "uuid:0102030405060708"}),
        json!({"backend": "dml", "ep": "cpu"}),
        json!({"backend": 2}),
    ] {
        let response = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({"runtime": invalid})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        assert!(matches!(
            crate::detect::runtime_backend(&store).as_str(),
            "dml" | "auto_vulkan" | "vulkan"
        ));
    }
    if prefs["runtime"]["vulkan_available"] == false {
        let response = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({"runtime": {"backend": "auto_vulkan"}})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    }

    // LS-109: requesting bare `"cpu"` as default backend must be rejected (422)
    let cpu_rejected = req(
        &app,
        "PUT",
        "/api/detect/config",
        Some(json!({"runtime": {"ep": "cpu"}})),
    )
    .await;
    assert_eq!(cpu_rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);

    store.setting_set("runtime.backend", "auto_vulkan").unwrap();
    for runtime in [json!({"backend": "dml", "gpu_id": "vulkan:1"})] {
        let response = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({"runtime": runtime})),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(crate::detect::runtime_backend(&store), "dml");
    assert_eq!(
        store.setting_get("runtime.ep").unwrap().as_deref(),
        Some("dml")
    );
    assert_eq!(
        crate::detect::runtime_vulkan_adapter(&store),
        ls_infer::yolo::VulkanAdapter::Index(1)
    );
    let response = req(
        &app,
        "PUT",
        "/api/detect/config",
        Some(json!({"runtime": {"gpu_id": "luid:0102030405060708"}})),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        store.setting_get("runtime.gpu_id").unwrap().as_deref(),
        Some("luid:0102030405060708")
    );
}

#[tokio::test]
async fn events_socket_replays_committed_ids_in_order_after_reconnect() {
    use futures_util::StreamExt;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("replay.db");
    let st = test_state_cfg(db.to_str().unwrap(), "", false);
    let store = ls_store::Store::open(&st.db_path).unwrap();
    store.ensure_schema().unwrap();
    let add = |camera_id| {
        store
            .add_event(&ls_store::NewEvent {
                camera_id,
                type_: "enter",
                level: 2,
                track_id: 0,
                detail: "replay fixture",
                snapshot: None,
                ts: "2026-11-23T12:00:00",
            })
            .unwrap()
    };
    let first = add(1);
    let since = add(2);
    let second = add(1);
    let third = add(2);
    let scoped = store.events_after_id(first, Some(&[1]), 64).unwrap();
    assert_eq!(
        scoped.iter().map(|event| event.id).collect::<Vec<_>>(),
        vec![second]
    );
    assert_eq!(
        store.event_replay_state(Some(first), Some(&[1])).unwrap(),
        (second, false)
    );
    assert_eq!(
        store.event_replay_state(Some(since), Some(&[1])).unwrap(),
        (second, true)
    );

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let url = format!(
        "ws://{}/ws/events?since={since}",
        listener.local_addr().unwrap()
    );
    let app = build_router(st.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let full = HeldReadPool::fill(&st);
    let first_attempt = tokio_tungstenite::connect_async(url.as_str()).await;
    println!(
        "WS replay with four leased readers upgraded: {}",
        first_attempt.is_ok()
    );
    drop(full);
    let Err(tokio_tungstenite::tungstenite::Error::Http(busy)) = first_attempt else {
        panic!("saturated replay must return a retryable HTTP failure before upgrading");
    };
    assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(busy.headers()["retry-after"], "1");
    let (mut socket, _) = tokio_tungstenite::connect_async(url.as_str())
        .await
        .unwrap();
    let next = async |socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >| {
        let message = tokio::time::timeout(std::time::Duration::from_secs(3), socket.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str::<serde_json::Value>(message.to_text().unwrap()).unwrap()
    };
    let initial = next(&mut socket).await;
    assert_eq!(initial["stream_cursor"], since);
    assert_eq!(initial["stream_history_reset"], false);
    assert_eq!(next(&mut socket).await["id"], second);
    assert_eq!(next(&mut socket).await["id"], third);
    let full = HeldReadPool::fill(&st);
    let fourth = add(1);
    let fifth = add(2);
    st.events_tx.send(json!({"id": fifth}).to_string()).unwrap();
    let message = tokio::time::timeout(std::time::Duration::from_secs(3), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(full);
    let tokio_tungstenite::tungstenite::Message::Close(Some(frame)) = message else {
        panic!("saturated replay page must not deliver events from an out-of-pool connection");
    };
    println!(
        "WS close while replaying with four leases: {}",
        u16::from(frame.code)
    );
    assert_eq!(u16::from(frame.code), 1013);
    let resumed_url = format!("{}?since={third}", url.split_once('?').unwrap().0);
    let (mut resumed, _) = tokio_tungstenite::connect_async(resumed_url).await.unwrap();
    assert_eq!(next(&mut resumed).await["stream_cursor"], third);
    assert_eq!(next(&mut resumed).await["id"], fourth);
    assert_eq!(next(&mut resumed).await["id"], fifth);
    store
        .conn()
        .execute("DELETE FROM events WHERE id=?", [since])
        .unwrap();
    let (mut reconnect, _) = tokio_tungstenite::connect_async(url).await.unwrap();
    let expired = next(&mut reconnect).await;
    assert_eq!(expired["stream_cursor"], since);
    assert_eq!(expired["stream_history_reset"], true);
    assert_eq!(next(&mut reconnect).await["id"], second);
    assert_eq!(next(&mut reconnect).await["id"], third);
    server.abort();
}

#[tokio::test]

async fn live_and_system_contract() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let app = build_router(test_state(db.to_str().unwrap()));
    let r = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health/live")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json(r).await, json!({"status": "ok"}));
    let r2 = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/system")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let j = body_json(r2).await;
    assert_eq!(j["version"], "1.0.0");
    assert_eq!(j["schema_version"], ls_store::SCHEMA_VERSION_LATEST);
}

#[tokio::test]

async fn maintenance_and_backup_routes() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let app = build_router(test_state(db.to_str().unwrap()));
    for retired in ["/api/maintenance/status", "/api/maintenance/preview"] {
        let r = req(&app, "GET", retired, None).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND, "{retired}");
    }
    for (uri, method) in [
        ("/api/backups/status", "GET"),
        ("/api/escalation/status", "GET"),
    ] {
        let r = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method(method)
                    .uri(uri)
                    .header("host", "127.0.0.1")
                    .body(axum::body::Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{uri}");
    }
    let r = app
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/backups/run")
                .header("host", "127.0.0.1")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json(r).await["started"], true);
}

#[tokio::test]

async fn batch3_import_evidence_and_status() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let st = test_state_cfg_dir(
        db.to_str().unwrap(),
        "adm",
        false,
        dir.path().to_str().unwrap(),
    );
    let app = build_router(Arc::clone(&st));
    // config/import：merge 导入两台摄像头 + 区域
    let import_body = json!({"mode": "merge", "data": {
        "cameras": [
            {"name": "导入A", "source": "rtsp://u:p@192.168.1.10/s", "type": "rtsp"},
            {"name": "导入B", "source": "b.mp4", "type": "file"}],
        "zones": [
            {"camera_name": "导入A", "name": "台面", "polygon": [[0,0],[50,0],[50,50]]}]},
    });
    let r = req_hdr(
        &app,
        "POST",
        "/api/config/import",
        Some(import_body.clone()),
        &[("x-admin-token", "adm")],
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "import");
    let j = body_json(r).await;
    assert_eq!(j["created"]["cameras"], 2);
    assert_eq!(j["created"]["zones"], 1);
    // 重复导入 → merge 按名称去重
    let r = req_hdr(
        &app,
        "POST",
        "/api/config/import",
        Some(import_body),
        &[("x-admin-token", "adm")],
    )
    .await;
    let j = body_json(r).await;
    assert_eq!(j["created"]["cameras"], 0);
    assert_eq!(j["skipped"]["cameras"].as_array().unwrap().len(), 2);
    // replace 未确认 → 400
    let r = req_hdr(
        &app,
        "POST",
        "/api/config/import",
        Some(json!({"mode": "replace", "data": {"cameras": []}})),
        &[("x-admin-token", "adm")],
    )
    .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    // evidence.zip：造快照文件 → 打包可解
    {
        let s = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let _eid = s
            .add_event(&ls_store::NewEvent {
                camera_id: 1,
                type_: "enter",
                level: 2,
                track_id: 1,
                detail: "存证",
                snapshot: Some("snapshots/ev.jpg"),
                ts: &format!("{}T10:00:00", crate::util::iso_days_ago(1)),
            })
            .unwrap();
        let snap_dir = dir.path().join("snapshots");
        std::fs::create_dir_all(&snap_dir).unwrap();
        std::fs::write(snap_dir.join("ev.jpg"), b"\xff\xd8fake-jpeg").unwrap();
    }
    let r = req(&app, "GET", "/api/events/1/evidence.zip", None).await;
    assert_eq!(r.status(), StatusCode::OK, "zip");
    let b = http_body_util::BodyExt::collect(r.into_body())
        .await
        .unwrap()
        .to_bytes();
    // ZIP 魔数（本地文件头）
    assert_eq!(&b[0..4], &0x0403_4b50u32.to_le_bytes());
    assert!(b.len() > 100);
    // 审计包导出替代旧 export/evidence.zip
    let r = req(&app, "GET", "/api/export/audit-pack.zip?days=30", None).await;
    assert_eq!(r.status(), StatusCode::OK, "export audit-pack.zip");
    assert_eq!(
        req(&app, "GET", "/api/export/evidence.zip?days=30", None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    // plugins：已退役 → 404
    let r = req(&app, "GET", "/api/plugins/p1/logs", None).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    // 人员库使用统一 /api/face/config 与 /api/face/library，旧 /api/face/persons 404
    assert_eq!(
        req(&app, "GET", "/api/face/persons", None).await.status(),
        StatusCode::NOT_FOUND
    );
    let r = req(&app, "GET", "/api/face/config", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(&app, "GET", "/api/face/library", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    // alert-test：无渠道配置 → sent=0 且 200
    let r = req(&app, "POST", "/api/alert-test", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(body_json(r).await["sent"], 0);
}

#[tokio::test]

async fn csrf_and_host_guard() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("csrf.db");
    seed_schema(&db);
    let app = build_router(test_state_cfg_dir(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
    ));
    let r = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/api/backups/run")
                .header("host", "127.0.0.1")
                .header("origin", "https://evil.example")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::FORBIDDEN);
    let r2 = app
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/system")
                .header("host", "evil.example")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::BAD_REQUEST);
}

// ==== R2-309 批次 1 集成测试 ====

#[tokio::test]

async fn zones_and_rules_crud() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let app = build_router(test_state(db.to_str().unwrap()));
    // 建摄像头
    let r = req(
        &app,
        "POST",
        "/api/cameras",
        Some(json!({"name": "cam", "source": "x.mp4", "type": "file"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let cid = body_json(r).await["id"].as_i64().unwrap();
    // 区域：POST/GET/DELETE
    let r = req(
        &app,
        "POST",
        "/api/zones",
        Some(json!({"camera_id": cid, "name": "台面",
                     "polygon": [[0,0],[100,0],[100,100]]})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "add zone");
    let zid = body_json(r).await["id"].as_i64().unwrap();
    let r = req(&app, "GET", &format!("/api/zones?camera_id={cid}"), None).await;
    let rows = body_json(r).await;
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["name"], "台面");
    assert!(rows[0]["polygon"].is_array(), "polygon 解析为 JSON 数组");
    assert_eq!(rows[0]["leave_grace_frames"], 12);
    let r = req(
        &app,
        "PUT",
        &format!("/api/zones/{zid}"),
        Some(json!({
            "anchor_mode": "upper_body", "margin_px": 8, "leave_grace_frames": 5
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(&app, "GET", &format!("/api/zones?camera_id={cid}"), None).await;
    let rows = body_json(r).await;
    assert_eq!(rows[0]["anchor_mode"], "upper_body");
    assert_eq!(rows[0]["margin_px"], 8);
    assert_eq!(rows[0]["leave_grace_frames"], 5);
    assert_eq!(rows[0]["polygon"], json!([[0, 0], [100, 0], [100, 100]]));
    let r = req(&app, "DELETE", &format!("/api/zones/{zid}"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    // 规则：POST/GET/DELETE
    let r = req(
        &app,
        "POST",
        "/api/rules",
        Some(
            json!({"camera_id": cid, "zone_id": null, "behavior": "enter",
                     "level": 2, "cooldown_s": 30}),
        ),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "add rule");
    let rid = body_json(r).await["id"].as_i64().unwrap();
    let r = req(&app, "GET", "/api/rules", None).await;
    assert_eq!(body_json(r).await.as_array().unwrap().len(), 1);
    let r = req(&app, "DELETE", &format!("/api/rules/{rid}"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(
        &app,
        "POST",
        "/api/rules",
        Some(json!({
            "camera_id":cid, "behavior":"no_mask","grace_s":10, "warn_ratio":0.7,
        })),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let rid = body_json(r).await["id"].as_i64().unwrap();
    let r = req(
        &app,
        "PUT",
        &format!("/api/rules/{rid}"),
        Some(json!({"grace_s":12,"warn_ratio":0.6})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(&app, "GET", "/api/rules", None).await;
    let rules = body_json(r).await;
    assert_eq!(rules[0]["grace_s"], 12);
    assert_eq!(rules[0]["warn_ratio"], 0.6);
}

#[tokio::test]
async fn spatial_masks_and_false_positive_spots_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("spatial.db");
    seed_schema(&db);
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    let cid = store.conn_add_camera("camera", "x.mp4", "file").unwrap();
    let second_camera = store.conn_add_camera("other", "y.mp4", "file").unwrap();
    let app = build_router(test_state(db.to_str().unwrap()));
    let bounds = [30.0, 35.0, 100.0, 110.0];
    let eid = store
        .add_event_with_evidence(
            &ls_store::NewEvent {
                camera_id: cid,
                type_: "no_mask",
                level: 2,
                track_id: 9,
                detail: "fixture",
                snapshot: None,
                ts: "2026-11-24T12:00:00",
            },
            ls_store::EventEvidence {
                bbox: Some(bounds),
                ..Default::default()
            },
        )
        .unwrap();
    let remember = format!("/api/events/{eid}/remember-spot");
    assert_eq!(
        req(&app, "POST", &remember, None).await.status(),
        StatusCode::UNPROCESSABLE_ENTITY
    );
    store
        .set_event_status(eid, "false_positive", None, None)
        .unwrap();
    let first = body_json(req(&app, "POST", &remember, None).await).await;
    let second = body_json(req(&app, "POST", &remember, None).await).await;
    let spot_id = first["id"].as_i64().unwrap();
    assert_eq!(first["id"], second["id"]);
    let mask = body_json(
        req(
            &app,
            "POST",
            &format!("/api/cameras/{cid}/masks"),
            Some(json!({
                "name": "屏幕", "kind": "motion", "polygon": [[0,0],[150,0],[150,100],[0,100]]
            })),
        )
        .await,
    )
    .await;
    let mask_id = mask["id"].as_i64().unwrap();
    let rows =
        body_json(req(&app, "GET", &format!("/api/cameras/{cid}/spatial"), None).await).await;
    assert_eq!(rows["masks"][0]["kind"], "motion");
    assert_eq!(rows["spots"][0]["bbox"], json!(bounds));
    let policy = crate::spatial::SpatialPolicy::read(&store, cid).unwrap();
    assert!(policy.suppress(&store, cid, "no_mask", bounds, "2026-11-24T12:00:00"));
    assert!(!policy.suppress(&store, cid, "person_fall", bounds, "2026-11-24T12:00:00"));
    let audit = body_json(
        req(
            &app,
            "GET",
            &format!("/api/review/suppressions?camera_id={cid}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(audit.as_array().unwrap().len(), 1);
    assert_eq!(audit[0]["reason"], "remembered_spot");
    assert_eq!(audit[0]["source_id"], spot_id);
    assert_eq!(
        req(
            &app,
            "DELETE",
            &format!("/api/cameras/{second_camera}/masks/{mask_id}"),
            None
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        req(
            &app,
            "DELETE",
            &format!("/api/cameras/{cid}/masks/{mask_id}"),
            None
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(
        req(
            &app,
            "DELETE",
            &format!("/api/cameras/{cid}/fp-spots/{spot_id}"),
            None
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert!(!crate::spatial::SpatialPolicy::read(&store, cid)
        .unwrap()
        .suppress(&store, cid, "no_mask", bounds, "2026-11-24T12:00:00"));
}

#[tokio::test]
async fn episode_explanation_and_suppression_samples_follow_evidence() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("review.db");
    seed_schema(&db);
    let root = dir.path().to_str().unwrap();
    let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
    let cid = store
        .conn_add_camera("review", "source.mp4", "file")
        .unwrap();
    let at = "2026-11-24T10:24:00";
    let eid = store.add_event_with_evidence(
        &ls_store::NewEvent {
            camera_id: cid, type_: "enter_no_ppe", level: 2, track_id: 1, detail: "fixture",
            snapshot: None, ts: at,
        },
        ls_store::EventEvidence {
            detections_json: Some(r#"{"visual":{"violation_confidence":0.8,"assignment_gap":0.3},"zone_policy":{"name":"台面","spatial":{"anchor_mode":"upper_body"}}}"#),
            ..Default::default()
        },
    ).unwrap();
    store
        .finish_event_vlm(
            eid,
            r#"{"verdict":"likely_false","confidence":0.88,"reason":"fixture","model":"local-vision"}"#,
            at,
            false,
            false,
        )
        .unwrap();
    let state =
        super::helpers::test_state_custom(db.to_str().unwrap(), "adm", true, root, true, "");
    let app = build_router(state);
    let admin = [("x-admin-token", "adm")];
    let explain = body_json(
        req_hdr(
            &app,
            "GET",
            &format!("/api/events/{eid}/explain"),
            None,
            &admin,
        )
        .await,
    )
    .await;
    assert_eq!(explain["visual"]["assignment_gap"], 0.3);
    assert_eq!(explain["zone"]["spatial"]["anchor_mode"], "upper_body");
    assert_eq!(explain["review"]["verdict"], "likely_false");
    assert_eq!(explain["review_model"], "local-vision");
    let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(&[120; 64 * 64 * 3], 64, 64).unwrap();
    let frame = crate::spatial::AuditFrame {
        data_dir: root,
        jpeg: Some(&jpeg),
        pixels: None,
    };
    assert!(crate::spatial::audit(
        &store,
        cid,
        "filter_mask",
        8,
        "enter_no_ppe",
        at,
        Some(&frame)
    ));
    assert!(crate::spatial::audit(
        &store,
        cid,
        "filter_mask",
        8,
        "enter_no_ppe",
        at,
        Some(&frame)
    ));
    let rows = store.suppressions(Some(cid), None, 20).unwrap();
    let audit = &rows[0];
    assert!(audit.has_snapshot);
    assert_eq!(audit.hits, 2);
    let snapshot = format!("/api/review/suppressions/{}/snapshot", audit.id);
    let response = req_hdr(&app, "GET", &snapshot, None, &admin).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        axum::body::to_bytes(response.into_body(), 1_000_000)
            .await
            .unwrap()
            .as_ref(),
        jpeg
    );
    let sample = format!("/api/review/suppressions/{}/sample", audit.id);
    let first = body_json(req_hdr(&app, "POST", &sample, None, &admin).await).await;
    let second = body_json(req_hdr(&app, "POST", &sample, None, &admin).await).await;
    assert_eq!(first["sample"]["source_type"], "suppression");
    assert!(first["sample"]["id"].is_i64());
    assert_eq!(first["sample"]["id"], second["sample"]["id"]);
}

#[tokio::test]

async fn audit_and_bulk_and_stats() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let app = build_router(test_state(db.to_str().unwrap()));
    let r = req(
        &app,
        "POST",
        "/api/cameras",
        Some(json!({"name": "cam", "source": "x.mp4", "type": "file"})),
    )
    .await;
    let cid = body_json(r).await["id"].as_i64().unwrap();
    // 造两条事件
    {
        let s = ls_store::Store::open(&db.to_string_lossy()).unwrap();
        for i in 0..2 {
            s.add_event(&ls_store::NewEvent {
                camera_id: cid,
                type_: "enter",
                level: 2,
                track_id: i,
                detail: "t",
                snapshot: None,
                // 相对日期（回归修复：硬编码 2026-11-09 在 7 天窗外后 stats_quality 必炸）
                ts: &format!("{}T10:00:00", crate::util::iso_days_ago(1)),
            })
            .unwrap();
        }
    }
    // 批量处置
    let r = req(
        &app,
        "POST",
        "/api/events/bulk-status",
        Some(json!({"ids": [1, 2], "status": "acked"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK, "bulk");
    assert_eq!(body_json(r).await["updated"], 2);
    // 422：非法状态
    let r = req(
        &app,
        "POST",
        "/api/events/bulk-status",
        Some(json!({"ids": [1], "status": "bogus"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::UNPROCESSABLE_ENTITY);
    // 审计：写请求已记录（含批量处置）
    let r = req(&app, "GET", "/api/audit?limit=50", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let j = body_json(r).await;
    assert!(j["total"].as_i64().unwrap() >= 2, "audit rows recorded");
    // 统计
    let r = req(&app, "GET", "/api/stats/daily?days=3", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    let j = body_json(r).await;
    assert_eq!(j["days"].as_array().unwrap().len(), 3);
    let r = req(
        &app,
        "GET",
        &format!("/api/stats/hourly?date={}", crate::util::iso_days_ago(1)),
        None,
    )
    .await;
    assert_eq!(body_json(r).await["hours"][10]["total"], 2);
    let r = req(&app, "GET", "/api/events/timeline?days=2", None).await;
    assert_eq!(body_json(r).await["days_list"].as_array().unwrap().len(), 2);
    let r = req(&app, "GET", "/api/stats/quality?days=7", None).await;
    assert_eq!(body_json(r).await["total"], 2);
    // CSV
    let r = req(&app, "GET", "/api/export/events.csv", None).await;
    assert!(r.status() == StatusCode::OK);
    let r = req(&app, "GET", "/api/export/stats.csv", None).await;
    assert!(r.status() == StatusCode::OK);
    // 指标 & meta & 诊断包（已退役 /api/diagnostics/summary → 404）
    assert_eq!(
        req(&app, "GET", "/api/diagnostics/summary", None)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    for uri in ["/api/metrics", "/api/v1/meta"] {
        let r = req(&app, "GET", uri, None).await;
        assert_eq!(r.status(), StatusCode::OK, "{uri}");
    }
}

#[tokio::test]

async fn silences_calendar_templates() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    seed_schema(&db);
    let app = build_router(test_state(db.to_str().unwrap()));
    // 静默
    let r = req(
        &app,
        "POST",
        "/api/alert-silences",
        Some(json!({"scope": "camera", "target": "1",
                     "reason": "检修", "until_ts": "2026-12-01T00:00:00"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let sid = body_json(r).await["id"].as_i64().unwrap();
    let r = req(&app, "GET", "/api/alert-silences", None).await;
    assert_eq!(body_json(r).await.as_array().unwrap().len(), 1);
    let r = req(&app, "DELETE", &format!("/api/alert-silences/{sid}"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
    // 日历
    let r = req(
        &app,
        "POST",
        "/api/calendar",
        Some(json!({"date": "2026-12-25", "mode": "holiday", "note": "圣诞"})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(&app, "GET", "/api/calendar", None).await;
    assert_eq!(body_json(r).await.as_array().unwrap().len(), 1);
    let r = req(&app, "DELETE", "/api/calendar/2026-12-25", None).await;
    assert_eq!(r.status(), StatusCode::OK);
    // 模板
    let r = req(
        &app,
        "POST",
        "/api/rule-templates",
        Some(json!({"name": "夜间入侵", "config": {"behavior": "enter", "level": 3}})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let tid = body_json(r).await["id"].as_i64().unwrap();
    let r = req(
        &app,
        "PUT",
        &format!("/api/rule-templates/{tid}"),
        Some(json!({"name": "夜间入侵v2", "config": {"behavior": "exit", "level": 2}})),
    )
    .await;
    assert_eq!(r.status(), StatusCode::OK);
    let r = req(&app, "GET", "/api/rule-templates", None).await;
    let j = body_json(r).await;
    assert_eq!(j[0]["name"], "夜间入侵v2");
    assert_eq!(j[0]["config"]["level"], 2);
    let r = req(&app, "DELETE", &format!("/api/rule-templates/{tid}"), None).await;
    assert_eq!(r.status(), StatusCode::OK);
}

#[tokio::test]
async fn testserver_host_gated_by_testing() {
    // R2-108 对齐（深审发现 Rust 侧 testserver 曾无条件豁免，Python 已按测试态门控）
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t.db");
    // 生产态（testing=false）：testserver → 400
    let st = test_state_custom(
        db.to_str().unwrap(),
        "",
        false,
        dir.path().to_str().unwrap(),
        false,
        "",
    );
    let app = build_router(st);
    let r = app
        .clone()
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health/live")
                .header("host", "testserver")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        r.status(),
        StatusCode::BAD_REQUEST,
        "生产态 testserver 必须被拒"
    );
    // 对照：白名单内主机放行
    let r2 = axum::http::Request::builder()
        .uri("/api/health/live")
        .header("host", "127.0.0.1")
        .body(axum::body::Body::empty())
        .unwrap();
    let r2 = app.oneshot(r2).await.unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    // 测试态（testing=true）：testserver 放行
    let dir2 = tempfile::tempdir().unwrap();
    let st2 = test_state(dir2.path().join("t2.db").to_str().unwrap());
    let app2 = build_router(st2);
    let r3 = app2
        .oneshot(
            axum::http::Request::builder()
                .uri("/api/health/live")
                .header("host", "testserver")
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(r3.status(), StatusCode::OK, "测试态 testserver 放行");
}
