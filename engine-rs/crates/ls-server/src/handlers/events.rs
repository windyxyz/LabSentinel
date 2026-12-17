// events endpoints + media/evidence (ZipWriter, evidence.zip) + WS entry.
// 2026-11-12 batch A split. All fns pub(crate) for router registration.
// 2026-11-12 batch A split. Unused items in this superset `use` are cleaned by cargo fix.
use crate::state::Shared;
use crate::util::*;
use axum::body::Body;
use axum::extract::{
    ws::{WebSocket, WebSocketUpgrade},
    Path as AxPath, Query, Request, State,
};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::Extension;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::broadcast;

mod audit_pack;
pub(crate) use audit_pack::export as export_audit_pack;

pub(crate) async fn events(State(st): State<Shared>, Query(q): Query<EventsQuery>) -> Response {
    let today = ls_core::time::local_today_iso();
    let filter = q.filter(&today);
    with_read_store(&st, |s| {
        let rows = s.events_query(&filter)?;
        let total = s.events_query_count(&filter)?;
        let items: Vec<Value> = rows.iter().map(event_json).collect();
        let mut resp = Json(items).into_response();
        if let Ok(hv) = axum::http::HeaderValue::from_str(&total.to_string()) {
            resp.headers_mut()
                .insert(header::HeaderName::from_static("x-total-count"), hv);
        }
        Ok(resp)
    })
}

#[derive(serde::Deserialize)]
pub(crate) struct EventsQuery {
    limit: Option<i64>,
    offset: Option<i64>,
    camera_id: Option<i64>,
    zone_id: Option<i64>,
    status: Option<String>,
    level: Option<i64>,
    #[serde(rename = "type")]
    type_: Option<String>,
    category: Option<String>,
    start_ts: Option<String>,
    end_ts: Option<String>,
    today: Option<u8>,
    pub(super) days: Option<i64>,
    q: Option<String>,
    ai_verdict: Option<String>,
}

impl EventsQuery {
    pub(super) fn filter<'a>(&'a self, today: &'a str) -> ls_store::EventsFilter<'a> {
        let day = (self.today == Some(1)).then_some(today);
        ls_store::EventsFilter {
            camera_id: self.camera_id,
            zone_id: self.zone_id,
            status: self.status.as_deref(),
            level: self.level,
            type_: self.type_.as_deref(),
            category: self.category.as_deref(),
            start_ts: day.or(self.start_ts.as_deref()),
            end_ts: day.or(self.end_ts.as_deref()),
            search: self.q.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ai_verdict: self.ai_verdict.as_deref(),
            allowed_cameras: None,
            limit: self.limit.unwrap_or(50).clamp(0, 200),
            offset: self.offset.unwrap_or(0).max(0),
        }
    }
}

pub(crate) fn event_json(e: &ls_store::Event) -> Value {
    let vlm_verdict = e
        .vlm_verdict
        .as_deref()
        .and_then(|v| serde_json::from_str::<Value>(v).ok());
    let ai_verdict = vlm_verdict.as_ref().and_then(recognized_verdict);
    json!({"id": e.id, "ts": e.ts, "camera_id": e.camera_id, "type": e.type_,
           "category": match e.type_.as_str() {
               "photo_check" | "video_check" | "motion_recording" => "check",
               "alert_resolved" => "recovery",
               _ => "alert",
           },
           "level": e.level, "track_id": e.track_id, "detail": e.detail,
           "has_snapshot": e.snapshot.is_some(), "has_video": e.video.is_some(),
           "has_overlay": e.detections_json.is_some(), "snapshot_sha256": e.snapshot_sha256,
           "episode_id": e.episode_id, "first_ts": e.first_ts, "last_ts": e.last_ts,
           "duration_s": e.duration_s, "hit_count": e.hit_count, "peak_conf": e.peak_conf,
           "resolved_ts": e.resolved_ts, "alert_tier": e.alert_tier,
           "error_code": e.error_code, "severity": e.severity,
           "confidence_stage": e.confidence_stage, "suggestion_tts": e.suggestion_tts,
           "vlm_model": e.vlm_model, "vlm_prompt_hash": e.vlm_prompt_hash,
           "status": e.status, "handled_by": e.handled_by, "handled_ts": e.handled_ts,
           "ai_verdict": ai_verdict,
           "vlm_suppressed": e.vlm_suppressed != 0,
           "vlm_ts": e.vlm_ts,
           "vlm_verdict": vlm_verdict})
}

fn recognized_verdict(review: &Value) -> Option<&str> {
    review
        .get("verdict")?
        .as_str()
        .filter(|verdict| matches!(*verdict, "likely_true" | "likely_false" | "uncertain"))
}

pub(crate) async fn event_notes(State(st): State<Shared>, AxPath(id): AxPath<i64>) -> Response {
    with_store(&st, |store| {
        if store.event_by_id(id)?.is_none() {
            return Ok(detail_err(StatusCode::NOT_FOUND, "事件不存在").into_response());
        }
        Ok(Json(store.event_notes(id)?).into_response())
    })
}

#[derive(serde::Deserialize)]
pub(crate) struct NoteInput {
    text: String,
}

pub(crate) fn event_note_text(text: &str) -> Option<&str> {
    let text = text.trim();
    (!text.is_empty()
        && text.chars().count() <= 500
        && !text
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')))
    .then_some(text)
}

pub(crate) async fn add_event_note(
    State(st): State<Shared>,
    Extension(crate::middleware::RequestActor(actor)): Extension<crate::middleware::RequestActor>,
    AxPath(id): AxPath<i64>,
    Json(input): Json<NoteInput>,
) -> Response {
    let Some(note) = event_note_text(&input.text) else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "交接备注需填写 1–500 字")
            .into_response();
    };
    with_store(&st, |store| {
        match store.add_event_note(id, &actor, note)? {
            Some(note) => Ok((StatusCode::CREATED, Json(note)).into_response()),
            None => Ok(detail_err(StatusCode::NOT_FOUND, "事件不存在").into_response()),
        }
    })
}

pub(crate) async fn set_status(
    State(st): State<Shared>,
    Extension(crate::middleware::RequestActor(actor)): Extension<crate::middleware::RequestActor>,
    AxPath(id): AxPath<i64>,
    Json(body): Json<Value>,
) -> Response {
    let status = body
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_owned();
    if !valid_event_status(&status) {
        // T-505 契约对齐：Python 侧 EventStatusBody Literal → 422，两实现同契约
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "非法状态").into_response();
    }
    tokio::task::spawn_blocking(move || {
        with_store(&st, |store| {
            Ok(
                match record_event_status(&st, store, id, &status, &actor, None)? {
                    Some(result) => Json(result).into_response(),
                    None => detail_err(StatusCode::NOT_FOUND, "事件不存在"),
                },
            )
        })
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) fn valid_event_status(status: &str) -> bool {
    matches!(status, "new" | "acked" | "false_positive" | "ignored")
}

pub(crate) fn record_event_status(
    st: &Shared,
    store: &ls_store::Store,
    eid: i64,
    status: &str,
    actor: &str,
    reason: Option<&str>,
) -> rusqlite::Result<Option<Value>> {
    let now = iso_now();
    let handled = status != "new";
    let tx = store.conn().unchecked_transaction()?;
    if store.set_event_status(
        eid,
        status,
        handled.then_some(actor),
        handled.then_some(now.as_str()),
    )? == 0
    {
        return Ok(None);
    }
    if let Some(reason) = reason {
        store
            .add_event_note(eid, actor, reason)?
            .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    }
    tx.commit()?;
    let mut result = json!({"ok": true, "handled_by": handled.then_some(actor),
        "handled_ts": handled.then_some(now)});
    if status == "false_positive" {
        match super::dataset::stage_event_sample(st, store, eid, false) {
            Ok(sample) => result["sample_id"] = json!(sample),
            Err((_, error)) => result["sample_error"] = json!(error),
        }
    }
    Ok(Some(result))
}

pub(crate) async fn bulk_event_status(
    State(st): State<Shared>,
    Extension(crate::middleware::RequestActor(actor)): Extension<crate::middleware::RequestActor>,
    Json(body): Json<Value>,
) -> Response {
    let status = body
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let ids: Vec<i64> = body
        .get("ids")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_i64()).collect())
        .unwrap_or_default();
    if !["new", "acked", "false_positive", "ignored"].contains(&status.as_str())
        || body
            .get("ids")
            .and_then(|v| v.as_array())
            .map(|a| a.iter().any(|x| x.is_boolean()))
            .unwrap_or(false)
    {
        // 与 Python EventStatusBody Literal / bool 拒绝同契约 → 422
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "非法状态或 ids 含布尔")
            .into_response();
    }
    tokio::task::spawn_blocking(move || {
        with_store(&st, |s| {
            let (n, skipped) = s.set_events_status_bulk(&ids, &status, &actor, &iso_now())?;
            let mut sample_saved = 0;
            let mut sample_missing = 0;
            if status == "false_positive" {
                let unique: std::collections::BTreeSet<_> = ids.iter().copied().collect();
                for id in unique {
                    if super::dataset::stage_event_sample(&st, s, id, false).is_ok() {
                        sample_saved += 1;
                    } else {
                        sample_missing += 1;
                    }
                }
            }
            Ok(Json(json!({
                "ok": true,
                "updated": n,
                "skipped": skipped,
                "missing": [],
                "failed": [],
                "samples_saved": sample_saved,
                "samples_unavailable": sample_missing,
            }))
            .into_response())
        })
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) async fn events_timeline(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let days: i64 = q.get("days").and_then(|v| v.parse().ok()).unwrap_or(7);
    let cid: Option<i64> = q.get("camera_id").and_then(|v| v.parse().ok());
    let level: Option<i64> = q.get("level").and_then(|v| v.parse().ok());
    with_read_store(&st, |s| {
        let rows = s.events_timeline(days, cid, level)?;
        let days_list: Vec<Value> = rows
            .into_iter()
            .map(|(d, hours)| {
                let total: i64 = hours.iter().map(|h| h.1).sum();
                json!({"date": d, "total": total,
                       "hours": hours.into_iter().map(|(h, n, l3)|
                           json!({"hour": h, "total": n, "l3": l3})).collect::<Vec<_>>()})
            })
            .collect();
        Ok(Json(
            json!({"days": days_list.len(), "days_list": days_list}),
        ))
    })
}

pub(crate) fn event_image_path(
    st: &Shared,
    store: &ls_store::Store,
    event: &ls_store::Event,
) -> Option<std::path::PathBuf> {
    use std::path::Path;
    if let Some(file) = event
        .snapshot
        .as_deref()
        .and_then(|path| rooted_file(Path::new(&st.data_dir), Path::new(path)))
    {
        return Some(file);
    }
    let path = store.check_image_path(event.id).ok().flatten()?;
    let folder = store
        .camera(event.camera_id)
        .ok()
        .flatten()
        .filter(|c| c.type_ == "folder")?;
    rooted_file(Path::new(&folder.source), Path::new(&path))
}

pub(crate) async fn event_snapshot(State(st): State<Shared>, AxPath(eid): AxPath<i64>) -> Response {
    let file = tokio::task::spawn_blocking(move || {
        st.pool.with_read(|store| {
            Ok(store
                .event_by_id(eid)?
                .and_then(|event| event_image_path(&st, store, &event)))
        })
    })
    .await;
    let missing = || detail_err(StatusCode::NOT_FOUND, "该事件的原图或截图不可用");
    match file {
        Ok(Ok(Some(path))) => stream_image(&path, false)
            .await
            .unwrap_or_else(|_| missing()),
        Ok(Ok(None)) => missing(),
        Ok(Err(error)) => read_store_err(error),
        Err(_) => server_err(),
    }
}

pub(crate) async fn event_video(
    State(st): State<Shared>,
    AxPath(eid): AxPath<i64>,
    request: Request,
) -> Response {
    let path = {
        use std::path::Path;
        match st.pool.with_read(|store| store.event_by_id(eid)) {
            Ok(event) => event.and_then(|event| {
                rooted_file(Path::new(&st.data_dir), Path::new(event.video.as_deref()?))
            }),
            Err(error) => return read_store_err(error),
        }
    };
    let Some(path) = path else {
        return detail_err(StatusCode::NOT_FOUND, "该事件的录像不可用").into_response();
    };
    let mut file = tower_http::services::ServeFile::new(path);
    match file.try_call(request).await {
        Ok(response) => response.map(Body::new),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            detail_err(StatusCode::NOT_FOUND, "该事件的录像不可用").into_response()
        }
        Err(_) => server_err(),
    }
}

pub(crate) async fn event_overlay(State(st): State<Shared>, AxPath(eid): AxPath<i64>) -> Response {
    with_read_store(&st, |store| {
        let metadata = store
            .event_by_id(eid)?
            .and_then(|event| event.detections_json)
            .and_then(|text| serde_json::from_str::<Value>(&text).ok());
        Ok(Json(metadata).into_response())
    })
}

pub(crate) async fn event_explain(State(st): State<Shared>, AxPath(eid): AxPath<i64>) -> Response {
    with_read_store(&st, |store| {
        let Some(event) = store.event_by_id(eid)? else {
            return Ok(detail_err(StatusCode::NOT_FOUND, "事件不存在").into_response());
        };
        let recorded = event
            .detections_json
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let row = event_json(&event);
        let provenance = store.event_provenance(eid)?.and_then(|(hash, settings)| {
            serde_json::from_str::<Value>(&settings)
                .ok()
                .map(|settings| json!({"sha256": hash, "settings": settings}))
        });
        let section = event
            .episode_id
            .map(|id| store.episode_context(id))
            .transpose()?
            .flatten();
        Ok(Json(json!({
            "id": event.id,
            "event": row,
            "camera_id": event.camera_id,
            "behavior": event.type_,
            "error_code": event.error_code,
            "severity": event.severity,
            "confidence_stage": event.confidence_stage,
            "suggestion_tts": event.suggestion_tts,
            "visual": recorded.as_ref().and_then(|data| data.get("visual")),
            "provenance": provenance,
            "zone": recorded.as_ref().and_then(|data| data.get("zone_policy")),
            "evidence": {
                "has_snapshot": event.snapshot.is_some(),
                "has_video": event.video.is_some(),
                "snapshot_sha256": event.snapshot_sha256,
                "recording": store.event_recording(eid)?,
            },
            "episode": event.episode_id.map(|id| json!({
                "id": id, "first_ts": event.first_ts, "last_ts": event.last_ts,
                "duration_s": event.duration_s, "hit_count": event.hit_count,
                "peak_conf": event.peak_conf, "alert_tier": event.alert_tier,
                "resolved_ts": event.resolved_ts, "context": section,
            })),
            "review": row.get("vlm_verdict"),
            "review_ts": event.vlm_ts,
            "review_model": event.vlm_model,
            "vlm_model": event.vlm_model,
            "vlm_prompt_hash": event.vlm_prompt_hash,
            "delivery_suppressed": event.vlm_suppressed != 0,
        }))
        .into_response())
    })
}

/// LS-050：事件缩略图（宽 320px JPEG）——按需生成并缓存到 `data/thumbs/ev_<id>.jpg`，
/// 列表页使用较小的截图；缓存缺失时在阻塞线程内解码和缩放。
pub(crate) async fn event_thumb(State(st): State<Shared>, AxPath(eid): AxPath<i64>) -> Response {
    let shared = st.clone();
    match tokio::task::spawn_blocking(move || load_event_thumb(&shared, eid)).await {
        Ok(Some(bytes)) => ([(header::CONTENT_TYPE, "image/jpeg")], bytes).into_response(),
        _ => event_snapshot(State(st), AxPath(eid)).await,
    }
}

fn load_event_thumb(st: &Shared, eid: i64) -> Option<Vec<u8>> {
    let (src, cacheable) = st
        .pool
        .with_read(|store| {
            Ok(store.event_by_id(eid)?.and_then(|event| {
                let src = event_image_path(st, store, &event)?;
                Some((
                    src,
                    event.episode_id.is_none() || event.resolved_ts.is_some(),
                ))
            }))
        })
        .ok()
        .flatten()?;
    let root = std::path::Path::new(&st.data_dir);
    let cache = root.join("thumbs").join(format!("ev_{eid}.jpg"));
    if cacheable {
        if let Some(bytes) =
            rooted_file(root, &cache).and_then(|path| ls_jobs::media::read_snapshot(&path))
        {
            return Some(bytes);
        }
    }
    let raw = ls_jobs::media::read_snapshot(&src)?;
    let thumbnail = ls_jobs::media::decode_image(&raw)?.thumbnail(320, 180);
    let jpeg = ls_jobs::media::encode_jpeg(&thumbnail, 82)?;
    if cacheable {
        // 缓存不够仍直接返回计算出的缩略图，不影响查看证据。
        let _ = crate::storage::write_evidence_jpeg(st, &cache, &jpeg);
    }
    Some(jpeg)
}

/// 纯内存远程会话吊销监测（零 SQLite 轮询）：若本机关闭远程访问或重置令牌，断开移动端 WS。
pub(super) async fn socket_revoked(
    st: &Shared,
    client: crate::remote_access::ClientAccess,
    cookie_hash: Option<String>,
) {
    if !client.is_remote {
        return std::future::pending().await;
    }
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
        if let Some(ref h) = cookie_hash {
            if !st.remote.verify_cookie_hash(h) {
                break;
            }
        } else if !st.remote.is_enabled() {
            break;
        }
    }
}

pub(crate) async fn ws_events(
    State(st): State<Shared>,
    Extension(client): Extension<crate::remote_access::ClientAccess>,
    Query(query): Query<ReplayQuery>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let replay = match query.since.as_deref() {
        None => None,
        Some("latest") => Some(None),
        Some(value) => match value.parse::<i64>() {
            Ok(id) if id >= 0 => Some(Some(id)),
            _ => {
                return detail_err(StatusCode::BAD_REQUEST, "since 必须是非负事件编号或 latest")
                    .into_response()
            }
        },
    };
    let cookie_hash =
        crate::remote_access::cookie_value(&headers, crate::remote_access::COOKIE_NAME);
    let rx = st.events_tx.subscribe();
    let replay = if let Some(since) = replay {
        let pool = st.pool.clone();
        match tokio::task::spawn_blocking(move || {
            pool.with_read(|store| store.event_replay_state(since, None))
        })
        .await
        {
            Ok(Ok((latest, reset))) => {
                Some((since.map_or(latest, |cursor| cursor.min(latest)), reset))
            }
            Ok(Err(error)) => return read_store_err(error),
            Err(_) => return server_err(),
        }
    } else {
        None
    };
    ws.protocols(["labsentinel"])
        .on_upgrade(move |socket| async move {
            let stream = async {
                if let Some(initial) = replay {
                    handle_replay(socket, rx, st.pool.clone(), None, initial).await;
                } else {
                    handle_ws(socket, rx).await;
                }
            };
            tokio::select! {
                _ = stream => {},
                _ = socket_revoked(&st, client, cookie_hash) => {},
            }
        })
}

#[derive(serde::Deserialize)]
pub(crate) struct ReplayQuery {
    since: Option<String>,
}

async fn handle_replay(
    mut socket: WebSocket,
    mut rx: broadcast::Receiver<String>,
    pool: ls_store::StorePool,
    cameras: Option<Vec<i64>>,
    (mut after, history_reset): (i64, bool),
) {
    use axum::extract::ws::{close_code, CloseFrame, Message};

    const PAGE: i64 = 64;
    if socket
        .send(Message::Text(
            json!({"stream_cursor": after, "stream_history_reset": history_reset}).to_string(),
        ))
        .await
        .is_err()
    {
        return;
    }
    let period = std::time::Duration::from_secs(2);
    let mut poll = tokio::time::interval_at(tokio::time::Instant::now() + period, period);
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut more = true;
    loop {
        // The broadcast is a wake-up. Reading committed IDs in order makes reconnection,
        // concurrent producers, and lagged receivers use the same cursor.
        if more {
            let pool = pool.clone();
            let scope = cameras.clone();
            let batch = match tokio::task::spawn_blocking(move || {
                pool.with_read(|store| store.events_after_id(after, scope.as_deref(), PAGE))
            })
            .await
            {
                Ok(Ok(batch)) => batch,
                Ok(Err(error)) if ls_store::pool::is_read_pool_busy(&error) => {
                    // The browser reconnects from the last event it received.
                    // Don't report an empty page or advance past unsent events.
                    let _ = socket
                        .send(Message::Close(Some(CloseFrame {
                            code: close_code::AGAIN,
                            reason: "read pool busy; resume from cursor".into(),
                        })))
                        .await;
                    return;
                }
                _ => return,
            };
            more = batch.len() == PAGE as usize;
            for event in batch {
                if socket
                    .send(Message::Text(event_json(&event).to_string()))
                    .await
                    .is_err()
                {
                    return;
                }
                after = event.id;
            }
        }
        tokio::select! {
            message = socket.recv() => if matches!(message, None | Some(Err(_)) | Some(Ok(Message::Close(_)))) { return },
            message = rx.recv() => {
                match message {
                    Err(broadcast::error::RecvError::Closed) => return,
                    Ok(text) if is_visible_event_update(&text, after, cameras.as_deref()) => {
                        if socket.send(Message::Text(text)).await.is_err() { return; }
                    }
                    _ => {}
                }
                more = true;
            },
            _ = poll.tick() => more = true,
            _ = tokio::task::yield_now(), if more => {},
        }
    }
}

fn is_visible_event_update(text: &str, after: i64, cameras: Option<&[i64]>) -> bool {
    let Ok(event) = serde_json::from_str::<Value>(text) else {
        return false;
    };
    matches!(
        event.get("op").and_then(Value::as_str),
        Some("episode_update" | "recording_update")
    ) && event
        .get("id")
        .and_then(Value::as_i64)
        .is_some_and(|id| id <= after)
        && event
            .get("camera_id")
            .and_then(Value::as_i64)
            .is_some_and(|camera| cameras.is_none_or(|scope| scope.contains(&camera)))
}

/// LS-051：`/ws/detections/:cid` 实时检测元数据广播（受 trusted_hosts + 读令牌守卫，
/// 与 `/ws/events` 同鉴权口径）。客户端慢消费时 `handle_ws` 的 Lagged 自动丢弃，
/// 不阻塞推理线程。
pub(crate) async fn ws_detections(
    State(st): State<Shared>,
    AxPath(cid): AxPath<i64>,
    Extension(client): Extension<crate::remote_access::ClientAccess>,
    headers: axum::http::HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let channel = st.detections.subscribe(cid);
    let rx = channel.subscribe();
    let cookie_hash =
        crate::remote_access::cookie_value(&headers, crate::remote_access::COOKIE_NAME);
    ws.protocols(["labsentinel"])
        .on_upgrade(move |socket| async move {
            tokio::select! {
                _ = handle_detections_ws(socket, rx) => {},
                _ = socket_revoked(&st, client, cookie_hash) => {},
            }
            drop(channel);
        })
}

async fn handle_detections_ws(
    socket: axum::extract::ws::WebSocket,
    mut rx: tokio::sync::broadcast::Receiver<String>,
) {
    use axum::extract::ws::Message;
    let (mut sender, mut receiver) = socket.split();
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(raw) => {
                        if sender.send(Message::Text(raw)).await.is_err() { break; }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = receiver.next() => {
                if incoming.is_none() { break; } // 客户端关闭
            }
        }
    }
}

pub(crate) async fn event_evidence_zip(
    State(st): State<Shared>,
    AxPath(eid): AxPath<i64>,
) -> Response {
    let result = tokio::task::spawn_blocking(move || build_event_evidence(&st, eid)).await;
    match result {
        Ok(Ok(Some(archive))) => archive
            .into_download(&format!("event-{eid}-evidence.zip"))
            .unwrap_or_else(|error| crate::storage::archive_write_error(&error)),
        Ok(Ok(None)) => detail_err(StatusCode::NOT_FOUND, "事件无存证文件（快照/视频不存在）"),
        Ok(Err(error)) => crate::storage::archive_write_error(error.as_ref()),
        Err(_) => server_err(),
    }
}

fn build_event_evidence(
    st: &Shared,
    eid: i64,
) -> Result<Option<crate::storage::StagedArchive>, Box<dyn std::error::Error + Send + Sync>> {
    use std::io::{self, BufWriter, Write};
    use std::path::Path;
    use zip::write::SimpleFileOptions;

    let Some((event, snapshot)) = st.pool.with_read(|store| {
        Ok(store.event_by_id(eid)?.map(|event| {
            let image = event_image_path(st, store, &event);
            (event, image)
        }))
    })?
    else {
        return Ok(None);
    };
    let video = event
        .video
        .as_deref()
        .and_then(|path| rooted_file(Path::new(&st.data_dir), Path::new(path)));
    let mut files = Vec::with_capacity(2);
    for path in [snapshot, video].into_iter().flatten() {
        match std::fs::File::open(&path) {
            Ok(file) => files.push((path, file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    if files.is_empty() {
        return Ok(None);
    }

    let archive = crate::storage::StagedArchive::new(st, 256 * 1024 * 1024)?;
    let mut zip = zip::ZipWriter::new(BufWriter::new(archive));
    let format = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (path, mut file) in files {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        zip.start_file(format!("event-{eid}/{name}"), format)?;
        io::copy(&mut file, &mut zip)?;
    }
    let metadata = json!({
        "id": event.id, "ts": event.ts, "camera_id": event.camera_id, "type": event.type_,
        "level": event.level, "track_id": event.track_id, "detail": event.detail,
        "status": event.status,
        "snapshot_sha256": event.snapshot_sha256,
        "detections": event.detections_json.as_deref()
            .and_then(|value| serde_json::from_str::<Value>(value).ok()),
    });
    zip.start_file(format!("event-{eid}/evidence.json"), format)?;
    zip.write_all(&serde_json::to_vec(&metadata)?)?;
    let archive = zip.finish()?.into_inner().map_err(|err| err.into_error())?;
    Ok(Some(archive))
}

async fn handle_ws(mut socket: WebSocket, mut rx: broadcast::Receiver<String>) {
    use axum::extract::ws::Message;
    loop {
        tokio::select! {
            msg = rx.recv() => {
                match msg {
                    Ok(text) => {
                        if socket.send(Message::Text(text)).await.is_err() { break; }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod evidence_zip_tests {
    use super::*;
    use crate::tests::helpers::{req, seed_schema, test_state_cfg_dir};
    use std::io::{Cursor, Read};

    #[tokio::test]
    async fn single_event_zip_shares_export_limit_and_releases_on_cancel() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db = root.join("events.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.setting_set("storage.max_total_mb", "256").unwrap();
        let camera = store
            .conn_add_camera("test camera", "sample", "file")
            .unwrap();
        let insert = |snapshot| {
            store
                .add_event(&ls_store::NewEvent {
                    ts: "2026-12-05T12:00:00",
                    camera_id: camera,
                    type_: "no_mask",
                    level: 2,
                    track_id: 7,
                    detail: "retained",
                    snapshot,
                })
                .unwrap()
        };
        let eid = insert(Some("fixture.jpg"));
        let none = insert(None);
        let snapshot = b"\xff\xd8fixture";
        let video = vec![0x52; 192 * 1024];
        std::fs::write(root.join("fixture.jpg"), snapshot).unwrap();
        std::fs::write(root.join("event.mp4"), &video).unwrap();
        store.set_event_video(eid, "event.mp4").unwrap();

        let st = test_state_cfg_dir(db.to_str().unwrap(), "", false, root.to_str().unwrap());
        let app = crate::router::build_router(st.clone());
        let path = format!("/api/events/{eid}/evidence.zip");
        let audit = req(&app, "GET", "/api/export/audit-pack.zip", None).await;
        assert_eq!(audit.status(), StatusCode::OK);
        let single = req(&app, "GET", &path, None).await;
        assert_eq!(single.status(), StatusCode::OK);
        assert_eq!(single.headers()[header::CONTENT_TYPE], "application/zip");
        let blocked = req(&app, "GET", &path, None).await;
        assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
        drop(audit);

        let missing = req(
            &app,
            "GET",
            &format!("/api/events/{none}/evidence.zip"),
            None,
        )
        .await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);

        let bytes = http_body_util::BodyExt::collect(single.into_body())
            .await
            .unwrap()
            .to_bytes();
        let mut zip = zip::ZipArchive::new(Cursor::new(bytes)).unwrap();
        assert_eq!(zip.len(), 3);
        let entry = |zip: &mut zip::ZipArchive<Cursor<axum::body::Bytes>>, name: &str| {
            let mut out = Vec::new();
            zip.by_name(&format!("event-{eid}/{name}"))
                .unwrap()
                .read_to_end(&mut out)
                .unwrap();
            out
        };
        assert_eq!(entry(&mut zip, "fixture.jpg"), snapshot);
        assert_eq!(entry(&mut zip, "event.mp4"), video);
        let meta: Value = serde_json::from_slice(&entry(&mut zip, "evidence.json")).unwrap();
        assert_eq!(meta["id"], eid);
        assert_eq!(meta["track_id"], 7);
        let budget = st.jobs.write_budget();
        assert_eq!(budget.stats().reserved, 0);

        let limit = 256 * 1024 * 1024;
        let reservation = budget
            .reserve(root, limit, 4096..=limit, |_| Ok(limit * 2))
            .unwrap();
        let rejected = req(&app, "GET", &path, None).await;
        assert_eq!(rejected.status(), StatusCode::INSUFFICIENT_STORAGE);
        drop(reservation);
        let retry = req(&app, "GET", &path, None).await;
        assert_eq!(retry.status(), StatusCode::OK);
        drop(retry);
        assert_eq!(budget.stats().reserved, 0);
    }
}
