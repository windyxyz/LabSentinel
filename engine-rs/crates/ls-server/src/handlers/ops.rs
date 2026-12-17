// backup/maintenance/escalation (ls-jobs delegation).
// 2026-11-12 batch A split. All fns pub(crate) for router registration.
// 2026-11-12 batch A split. Unused items in this superset `use` are cleaned by cargo fix.
use crate::state::Shared;
use crate::util::*;
use axum::extract::{Path as AxPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Value};

pub(crate) async fn backups_run(State(st): State<Shared>) -> Response {
    if !st.jobs.trigger_backup() {
        return detail_err(StatusCode::CONFLICT, "备份正在进行中").into_response();
    }
    Json(json!({"started": true})).into_response()
}

pub(crate) async fn backups_status(State(st): State<Shared>) -> Json<Value> {
    Json(st.jobs.backup_status())
}

pub(crate) async fn escalation_status(State(st): State<Shared>) -> Response {
    match st.jobs.escalation_status() {
        Ok(v) => Json(v).into_response(),
        Err(_) => server_err(),
    }
}

// ==== R2-309 批次 1 新增 handlers（契约 1:1 对齐 Python） ====

pub(crate) async fn audit_list(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let limit: i64 = q.get("limit").and_then(|v| v.parse().ok()).unwrap_or(50);
    let offset: i64 = q.get("offset").and_then(|v| v.parse().ok()).unwrap_or(0);
    let action = q.get("action").map(|s| s.as_str());
    let actor = q.get("actor").map(|s| s.as_str());
    with_read_store(&st, |s| {
        let (rows, total) = s.audit_list(limit, offset, action, actor)?;
        Ok(Json(json!({"items": rows.iter().map(|r| json!({
                "id": r.id, "ts": r.ts, "request_id": r.request_id, "actor": r.actor,
                "action": r.action, "target": r.target, "status_code": r.status_code}))
            .collect::<Vec<_>>(), "total": total})))
    })
}

pub(crate) async fn deliveries_list(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let status = q.get("status").map(|s| s.as_str());
    let limit = q
        .get("limit")
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(50)
        .clamp(1, 100);
    if let Some(event) = q.get("event_id") {
        let Ok(event_id) = event.parse::<i64>() else {
            return detail_err(StatusCode::BAD_REQUEST, "事件编号格式不正确").into_response();
        };
        return with_read_store(&st, |s| {
            Ok(Json(json!(s.event_deliveries(event_id, status, limit)?)))
        });
    }
    with_read_store(&st, |s| Ok(Json(json!(s.deliveries(status, limit)?))))
}

pub(crate) async fn retry_delivery(State(st): State<Shared>, AxPath(did): AxPath<i64>) -> Response {
    match tokio::task::spawn_blocking(move || st.jobs.retry_now(did)).await {
        Ok(Ok(true)) => Json(json!({"ok": true})).into_response(),
        Ok(Ok(false)) => {
            detail_err(StatusCode::NOT_FOUND, "delivery not found or already sent").into_response()
        }
        _ => server_err(),
    }
}

pub(crate) async fn silences_list(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let active_only = q
        .get("active")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false);
    let now_dt = ls_core::time::local_now_civil();
    with_read_store(&st, |s| {
        let rows = s.silences()?;
        let out: Vec<Value> = rows
            .iter()
            .filter_map(|x| {
                let rem_s = ls_core::time::parse_local_datetime(&x.until_ts)
                    .map(|u| {
                        now_dt
                            .until(u)
                            .map(|span| {
                                span.get_seconds()
                                    + span.get_minutes() * 60
                                    + i64::from(span.get_hours()) * 3600
                                    + i64::from(span.get_days()) * 86400
                            })
                            .unwrap_or_else(|_| ls_core::time::diff_minutes(u, now_dt) * 60)
                    })
                    .unwrap_or(0)
                    .max(0);
                if active_only && rem_s <= 0 {
                    return None;
                }
                Some(json!({
                    "id": x.id, "scope": x.scope, "target": x.target,
                    "reason": x.reason, "created_ts": x.created_ts,
                    "until_ts": x.until_ts, "remaining_s": rem_s,
                }))
            })
            .collect();
        Ok(Json(out))
    })
}

#[derive(Clone, Copy)]
pub(crate) enum SilenceTarget<'a> {
    Camera(i64),
    Global,
    Level(i64),
    Type(&'a str),
}

impl<'a> SilenceTarget<'a> {
    pub(crate) fn parse(scope: &str, target: Option<&'a str>) -> Option<Self> {
        match (scope, target) {
            ("global" | "all", _) => Some(Self::Global),
            ("camera", Some(target)) => {
                let id = target.parse::<i64>().ok()?;
                (id > 0 && target == id.to_string()).then_some(Self::Camera(id))
            }
            ("level", Some("1")) => Some(Self::Level(1)),
            ("level", Some("2")) => Some(Self::Level(2)),
            ("level", Some("3")) => Some(Self::Level(3)),
            ("type", Some(target)) if !target.trim().is_empty() => Some(Self::Type(target)),
            _ => None,
        }
    }

    pub(crate) fn fields(self) -> (&'static str, Option<String>) {
        match self {
            Self::Camera(id) => ("camera", Some(id.to_string())),
            Self::Global => ("global", None),
            Self::Level(level) => ("level", Some(level.to_string())),
            Self::Type(kind) => ("type", Some(kind.to_owned())),
        }
    }

    pub(crate) fn save(
        self,
        store: &ls_store::Store,
        reason: Option<&str>,
        until: &str,
    ) -> rusqlite::Result<i64> {
        let (scope, target) = self.fields();
        store.add_silence(scope, target.as_deref(), reason, until)
    }
}

pub(crate) async fn add_silence(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(target) = SilenceTarget::parse(
        body.get("scope")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        body.get("target").and_then(Value::as_str),
    ) else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "静默范围或目标无效").into_response();
    };
    let reason = body.get("reason").and_then(|v| v.as_str());
    let until = body
        .get("until_ts")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .or_else(|| {
            // LS-042：兼容前端传 duration_s（秒），自动换算本地 until_ts
            body.get("duration_s")
                .and_then(|v| v.as_i64())
                .filter(|&d| d > 0)
                .map(|d| ls_core::time::format_iso(ls_core::time::local_offset_secs(d)))
        })
        .unwrap_or_default();
    if until.is_empty() {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "until_ts 或 duration_s 必填",
        )
        .into_response();
    }
    with_store(&st, |s| {
        let sid = target.save(s, reason, &until)?;
        Ok(Json(json!({"id": sid, "until_ts": until})).into_response())
    })
}

pub(crate) async fn delete_silence(State(st): State<Shared>, AxPath(sid): AxPath<i64>) -> Response {
    with_store(&st, |s| {
        if s.delete_silence(sid)? {
            Ok(Json(json!({"ok": true})).into_response())
        } else {
            Ok(detail_err(StatusCode::NOT_FOUND, "silence not found").into_response())
        }
    })
}

pub(crate) async fn calendar_list(State(st): State<Shared>) -> Response {
    with_read_store(&st, |s| {
        let rows = s.calendar_exceptions()?;
        Ok(Json(
            rows.iter()
                .map(|c| json!({"date": c.date, "mode": c.mode, "note": c.note}))
                .collect::<Vec<_>>(),
        ))
    })
}

pub(crate) async fn set_calendar(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let date = body
        .get("date")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let mode = body
        .get("mode")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let note = body
        .get("note")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if date.is_empty() || (mode != "workday" && mode != "holiday") {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "date 必填；mode 必须是 workday|holiday",
        )
        .into_response();
    }
    with_store(&st, |s| {
        s.set_calendar_exception(&date, &mode, &note)?;
        st.workers.notify_policy_changed();
        Ok(Json(json!({"date": date, "mode": mode, "note": note})).into_response())
    })
}

pub(crate) async fn delete_calendar(
    State(st): State<Shared>,
    AxPath(d): AxPath<String>,
) -> Response {
    with_store(&st, |s| {
        if s.delete_calendar_exception(&d)? {
            st.workers.notify_policy_changed();
            Ok(Json(json!({"ok": true})).into_response())
        } else {
            Ok(detail_err(StatusCode::NOT_FOUND, "calendar exception not found").into_response())
        }
    })
}

// ---- 规则模板（任务116） ----
