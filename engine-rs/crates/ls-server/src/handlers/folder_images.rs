// folder-images endpoints + CSV.
// 2026-11-12 batch A split. All fns pub(crate) for router registration.
// 2026-11-12 batch A split. Unused items in this superset `use` are cleaned by cargo fix.
use crate::state::Shared;
use crate::util::*;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Value};

pub(crate) async fn folder_images_list(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let parse_i64 = |k: &str| q.get(k).and_then(|v| v.parse().ok());
    let camera_id = parse_i64("camera_id");
    let key = parse_i64("key").map(|v| v != 0);
    let violation = parse_i64("violation").map(|v| v != 0);
    let start_ts = q.get("start_ts").map(|s| s.as_str());
    let end_ts = q.get("end_ts").map(|s| s.as_str());
    let error_only = q.get("error_only").map(|v| v == "1").unwrap_or(false);
    let limit = parse_i64("limit").unwrap_or(60).clamp(1, 500);
    let offset = parse_i64("offset").unwrap_or(0).max(0);
    with_read_store(&st, |s| {
        let f = ls_store::FolderImageFilter {
            camera_id,
            key,
            violation,
            start_ts,
            end_ts,
            error_only,
            limit,
            offset,
        };
        let rows = s.folder_images(&f)?;
        let total =
            s.count_folder_images(camera_id, key, violation, start_ts, end_ts, error_only)?;
        let names: std::collections::HashMap<i64, String> =
            s.cameras()?.into_iter().map(|c| (c.id, c.name)).collect();
        Ok(Json(
            json!({"items": rows.iter().map(|r| folder_row_json(r, true))
            .collect::<Vec<_>>(), "total": total, "limit": limit, "offset": offset,
            "camera_names": names}),
        )
        .into_response())
    })
}

pub(crate) async fn folder_images_summary(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let days: i64 = q
        .get("days")
        .and_then(|v| v.parse().ok())
        .unwrap_or(7)
        .clamp(1, 3650);
    let camera_id: Option<i64> = q.get("camera_id").and_then(|v| v.parse().ok());
    with_read_store(&st, |s| {
        let cams = s.cameras()?;
        let rows = s.folder_image_summary(days, camera_id)?;
        let mut items: Vec<Value> = Vec::new();
        let mut totals = std::collections::BTreeMap::<String, i64>::new();
        for k in ["total", "key", "violation", "persons", "errors"] {
            totals.insert(k.into(), 0);
        }
        let mut seen: std::collections::HashSet<i64> = Default::default();
        for r in &rows {
            let cid = r.camera_id;
            let cam = cams.iter().find(|c| c.id == cid);
            items.push(
                json!({"camera_id": cid, "camera_name": cam.map(|c| &c.name),
                "status": cam.map(|c| &c.status), "total": r.total, "key": r.key_n,
                "violation": r.violation_n, "persons": r.persons_sum,
                "in_zone": r.in_zone_sum, "errors": r.error_n,
                "last_image_ts": r.last_image_ts, "last_processed_ts": r.last_processed_ts}),
            );
            seen.insert(cid);
            for (k, val) in [
                ("total", r.total),
                ("key", r.key_n),
                ("violation", r.violation_n),
                ("persons", r.persons_sum),
                ("errors", r.error_n),
            ] {
                *totals.entry(k.into()).or_insert(0) += val;
            }
        }
        // 尚无识别记录的 folder 摄像头也列出（UI 显示"等待图片"）
        for c in &cams {
            if c.type_ != "folder" || seen.contains(&c.id) {
                continue;
            }
            if camera_id.map(|x| x != c.id).unwrap_or(false) {
                continue;
            }
            items.push(json!({"camera_id": c.id, "camera_name": c.name,
                "status": c.status, "total": 0, "key": 0, "violation": 0,
                "persons": 0, "in_zone": 0, "errors": 0,
                "last_image_ts": null, "last_processed_ts": null}));
        }
        items.sort_by_key(|x| x["camera_id"].as_i64().unwrap_or(0));
        Ok(Json(
            json!({"days": days, "items": items, "totals": totals}),
        ))
    })
}

/// POST /folders/{cid}/scan（RA1.3 摘 503）：wake-or-start（Python folder_scan 契约）。
/// 运行中的 folder worker → 置 wake（下轮立即扫描）；未运行 → 启动 folder worker。
pub(crate) async fn folder_scan(State(st): State<Shared>, AxPath(cid): AxPath<i64>) -> Response {
    with_store(&st, |store| {
        Ok(match request_folder_scan(&st, store, cid) {
            Ok(started) => {
                let message = if started {
                    "图片文件夹接入已启动"
                } else {
                    "已触发立即扫描"
                };
                Json(json!({"ok": true, "started": started, "msg": message})).into_response()
            }
            Err(FolderScanError::Missing) => detail_err(StatusCode::NOT_FOUND, "camera not found"),
            Err(FolderScanError::WrongType) => {
                detail_err(StatusCode::BAD_REQUEST, "该摄像头不是图片文件夹源")
            }
            Err(FolderScanError::Failed(error)) => {
                detail_err(StatusCode::INTERNAL_SERVER_ERROR, &error)
            }
        })
    })
}

pub(crate) enum FolderScanError {
    Missing,
    WrongType,
    Failed(String),
}

pub(crate) fn request_folder_scan(
    st: &Shared,
    store: &ls_store::Store,
    cid: i64,
) -> Result<bool, FolderScanError> {
    let camera = store
        .camera(cid)
        .map_err(|_| FolderScanError::Failed("暂时无法查询摄像头".into()))?
        .ok_or(FolderScanError::Missing)?;
    if camera.type_ != "folder" {
        return Err(FolderScanError::WrongType);
    }
    let started = if st.workers.get(cid).is_some() {
        false
    } else {
        super::cameras::start_camera_worker(st, store, cid)
            .map_err(FolderScanError::Failed)?
            .ok_or(FolderScanError::Missing)?
    };
    if !started {
        if let Some(worker) = st.workers.get(cid) {
            worker.wake.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    Ok(started)
}

pub(crate) fn folder_row_json(r: &ls_store::FolderImageRow, path_full: bool) -> Value {
    let list = |raw: Option<&str>| -> Vec<Value> {
        raw.and_then(|raw| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    };
    let zones: Vec<_> = list(r.zones.as_deref())
        .into_iter()
        .filter_map(|zone| {
            zone.as_str()
                .or_else(|| zone["name"].as_str())
                .map(str::to_owned)
        })
        .collect();
    let violations: Vec<_> = list(r.violations.as_deref())
        .into_iter()
        .filter_map(|violation| {
            if let Some(behavior) = violation.as_str() {
                Some(json!({"type": behavior}))
            } else if violation["type"].is_string() {
                Some(violation)
            } else {
                None
            }
        })
        .collect();
    let mut v = json!({"id": r.id, "camera_id": r.camera_id, "name": r.name,
        "ts": r.ts, "processed_ts": r.processed_ts, "width": r.width,
        "height": r.height, "persons": r.persons, "in_zone": r.in_zone,
        "ppe_no": r.ppe_no, "ppe_wearing": r.ppe_wearing, "key": r.key,
        "violation": r.violation, "event_id": r.event_id,
        "snapshot": r.snapshot, "error": r.error, "zones": zones, "violations": violations,
        "thumb_url": format!("/api/folder-images/{}/thumb", r.id),
        "file_url": format!("/api/folder-images/{}/file", r.id)});
    if path_full {
        v["path"] = json!(r.path);
    }
    v
}

/// Only serve a recorded original physically inside its camera source or data directory.
pub(crate) async fn folder_image_file(
    State(st): State<Shared>,
    AxPath(iid): AxPath<i64>,
) -> Response {
    use std::path::Path;

    let resolved = tokio::task::spawn_blocking(move || {
        let record = st.pool.with_read(|store| {
            let Some(record) = store.folder_image(iid)? else {
                return Ok(None);
            };
            let camera = store.camera(record.camera_id).ok().flatten();
            Ok(Some((record.path, camera.map(|camera| camera.source))))
        })?;
        let Some((record, source)) = record else {
            return Ok(Err(detail_err(
                StatusCode::NOT_FOUND,
                "image record not found",
            )));
        };
        let path = Path::new(&record).canonicalize().ok().filter(|path| {
            [source.as_deref(), Some(st.data_dir.as_str())]
                .into_iter()
                .flatten()
                .any(|root| rooted_file(Path::new(root), path).is_some())
        });
        Ok::<_, rusqlite::Error>(path.ok_or_else(|| {
            detail_err(
                StatusCode::FORBIDDEN,
                "记录路径不在该摄像头源目录内（已拒绝）",
            )
        }))
    })
    .await;
    let path = match resolved {
        Ok(Ok(Ok(path))) => path,
        Ok(Ok(Err(response))) => return response,
        Ok(Err(error)) => return read_store_err(error),
        Err(_) => return server_err(),
    };
    stream_image(&path, true).await.unwrap_or_else(|_| {
        detail_err(
            StatusCode::NOT_FOUND,
            "原图片文件不存在（可能已被系统清理）",
        )
    })
}

pub(crate) async fn folder_image_thumb(
    State(st): State<Shared>,
    AxPath(iid): AxPath<i64>,
) -> Response {
    let data_dir = st.data_dir.clone();
    let thumb = tokio::task::spawn_blocking(move || {
        rooted_file(
            std::path::Path::new(&data_dir),
            std::path::Path::new(&format!("thumbs/img_{iid}.jpg")),
        )
    })
    .await;
    if let Ok(Some(path)) = thumb {
        if let Ok(response) = stream_image(&path, true).await {
            return response;
        }
    }
    folder_image_file(State(st), AxPath(iid)).await
}

pub(crate) async fn folder_images_csv(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let parse_i64 = |k: &str| q.get(k).and_then(|v| v.parse().ok());
    let camera_id = parse_i64("camera_id");
    let key = parse_i64("key").map(|v| v != 0);
    let violation = parse_i64("violation").map(|v| v != 0);
    let start_ts = q.get("start_ts").map(|s| s.as_str());
    let end_ts = q.get("end_ts").map(|s| s.as_str());
    let error_only = q.get("error_only").map(|v| v == "1").unwrap_or(false);
    with_read_store(&st, |s| {
        let f = ls_store::FolderImageFilter {
            camera_id,
            key,
            violation,
            start_ts,
            end_ts,
            error_only,
            limit: 10_000,
            offset: 0,
        };
        let rows = s.folder_images(&f)?;
        let mut out = String::from(
            "id,camera_id,ts,name,persons,in_zone,ppe_no,ppe_wearing,key,violation,error\n",
        );
        for r in &rows {
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{}\n",
                r.id,
                r.camera_id,
                csv_escape(&r.ts),
                csv_escape(r.name.as_deref().unwrap_or("")),
                r.persons,
                r.in_zone,
                r.ppe_no,
                r.ppe_wearing,
                r.key as i64,
                r.violation as i64,
                csv_escape(r.error.as_deref().unwrap_or(""))
            ));
        }
        Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], out).into_response())
    })
}

#[cfg(test)]
mod image_stream_tests {
    use crate::router::build_router;
    use crate::tests::helpers::{req, seed_schema, test_state_cfg_dir};
    use axum::http::{header, StatusCode};
    use http_body_util::BodyExt;
    use image::ImageEncoder;

    #[tokio::test]
    async fn original_images_reach_clients_in_bounded_chunks() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path();
        let data = base.join("data");
        let source = base.join("camera");
        let outside = base.join("camera-other");
        for dir in [&data, &source, &outside] {
            std::fs::create_dir(dir).unwrap();
        }
        let db = data.join("fixture.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let camera = store
            .conn_add_camera("folder", source.to_str().unwrap(), "folder")
            .unwrap();
        let mut random = 7_u32;
        let raw: Vec<u8> = (0..400 * 400 * 3)
            .map(|_| {
                random ^= random << 13;
                random ^= random >> 17;
                random ^= random << 5;
                random as u8
            })
            .collect();
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&raw, 400, 400, image::ExtendedColorType::Rgb8)
            .unwrap();
        assert!(bytes.len() > 3 * 64 * 1024);
        std::fs::write(data.join("event.jpg"), &bytes).unwrap();
        let original = source.join("original.png");
        let rejected = outside.join("rejected.png");
        std::fs::write(&original, &bytes).unwrap();
        std::fs::write(&rejected, &bytes).unwrap();
        let ts = "2026-12-06T09:00:00";
        let eid = store
            .add_event(&ls_store::NewEvent {
                ts,
                camera_id: camera,
                type_: "no_mask",
                level: 2,
                track_id: 1,
                detail: "original bytes",
                snapshot: Some("event.jpg"),
            })
            .unwrap();
        let add = |p: &std::path::Path| {
            store
                .add_folder_image(
                    camera,
                    p.to_str().unwrap(),
                    None,
                    1,
                    bytes.len() as i64,
                    ts,
                    ts,
                    Some(400),
                    Some(400),
                    0,
                    0,
                    0,
                    0,
                    "[]",
                    "[]",
                    false,
                    false,
                    None,
                    None,
                )
                .unwrap()
        };
        let iid = add(&original);
        let denied = add(&rejected);
        let app = build_router(test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            data.to_str().unwrap(),
        ));
        let thumb_url = format!("/api/folder-images/{iid}/thumb");
        for (uri, cache_header) in [
            (format!("/api/events/{eid}/snapshot"), None),
            (
                format!("/api/folder-images/{iid}/file"),
                Some("private, max-age=3600"),
            ),
            (thumb_url.clone(), Some("private, max-age=3600")),
        ] {
            let resp = req(&app, "GET", &uri, None).await;
            assert_eq!(resp.status(), StatusCode::OK, "{uri}");
            assert_eq!(resp.headers()[header::CONTENT_TYPE], "image/png", "{uri}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                cache_header
            );
            let mut body = resp.into_body();
            let mut rebuilt = Vec::new();
            let mut largest = 0;
            while let Some(frame) = body.frame().await {
                if let Ok(chunk) = frame.unwrap().into_data() {
                    largest = largest.max(chunk.len());
                    rebuilt.extend_from_slice(&chunk);
                }
            }
            println!(
                "{uri}: {} original bytes, largest chunk {largest}",
                rebuilt.len()
            );
            assert_eq!(rebuilt, bytes, "{uri}");
            assert!((1..=64 * 1024).contains(&largest), "{uri}: chunk={largest}");
        }
        let thumbs = data.join("thumbs");
        std::fs::create_dir(&thumbs).unwrap();
        let jpeg = b"\xff\xd8\xffcache";
        std::fs::write(thumbs.join(format!("img_{iid}.jpg")), jpeg).unwrap();
        let response = req(&app, "GET", &thumb_url, None).await;
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/jpeg");
        assert_eq!(
            response
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            jpeg
        );
        assert_eq!(
            req(
                &app,
                "GET",
                &format!("/api/folder-images/{denied}/file"),
                None
            )
            .await
            .status(),
            StatusCode::FORBIDDEN,
        );
        assert_eq!(
            req(
                &app,
                "GET",
                &format!("/api/folder-images/{denied}/thumb"),
                None
            )
            .await
            .status(),
            StatusCode::FORBIDDEN,
        );
        assert_eq!(
            req(&app, "GET", "/api/events/99999/snapshot", None)
                .await
                .status(),
            StatusCode::NOT_FOUND,
        );
    }
}
