//! RA5-UX（ADR-0011 增量）：接入引导与便捷操作的后端支撑。
//!
//! - `GET /api/fs/list?path=`：目录浏览（盘符/子项）——前端目录选择器数据源，
//!   全盘浏览为本机单用户产品的设计边界（admin 令牌门控）；
//! - `GET /api/setup/status`：Welcome 引导向导所需状态（相机/模型/通知渠道/
//!   设备配对/VLM 配置是否完成）；
//! - `PUT /api/models/active`：检测模型切换（写入 app_settings，重启相机生效）
//!   ——模型模块化的 UI 可选面（本地清单来自 /api/models/local）。

use axum::extract::State;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::{json, Value};

use crate::state::Shared;
use crate::util::{detail_err, with_store};

/// GET /api/fs/list?path=<目录>——目录浏览（前端目录选择器数据源）。
pub(crate) async fn fs_list(axum::extract::RawQuery(q): axum::extract::RawQuery) -> Response {
    let q = q.unwrap_or_default();
    let path = q
        .split('&')
        .find_map(|kv| kv.split_once('=').filter(|(k, _)| *k == "path"))
        .map(|(_, v)| urldecode(v))
        .unwrap_or_default();
    if path.is_empty() {
        // 盘符列举（Windows：A:\\..Z\\ 探测）
        let mut drives = Vec::new();
        for b in b'A'..=b'Z' {
            let letter = b as char;
            let drive_path = format!("{letter}:\\");
            let p = std::path::Path::new(&drive_path);
            if p.is_dir() {
                drives.push(json!({"name": format!("{letter}:"), "path": drive_path}));
            }
        }
        return Json(json!({"drives": drives})).into_response();
    }
    let dir = std::path::PathBuf::from(&path);
    if !dir.is_dir() {
        return detail_err(axum::http::StatusCode::NOT_FOUND, "目录不存在").into_response();
    }
    let mut entries: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let Ok(ft) = e.file_type() else { continue };
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('$') {
                continue; // 系统卷影/隐藏盘符项
            }
            entries.push(json!({
                "name": name,
                "path": e.path().to_string_lossy(),
                "is_dir": ft.is_dir(),
            }));
        }
    }
    entries.sort_by_key(|v: &Value| !v.get("is_dir").and_then(|x| x.as_bool()).unwrap_or(false));
    let parent = dir.parent().map(|p| p.to_string_lossy().into_owned());
    Json(json!({"path": dir.to_string_lossy(), "parent": parent, "entries": entries}))
        .into_response()
}

fn urldecode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len()
                && bytes[i + 1].is_ascii_hexdigit()
                && bytes[i + 2].is_ascii_hexdigit() =>
            {
                let hex = [bytes[i + 1], bytes[i + 2]];
                if let Ok(s2) = std::str::from_utf8(&hex) {
                    if let Ok(b) = u8::from_str_radix(s2, 16) {
                        out.push(b);
                        i += 3;
                        continue;
                    }
                }
                out.push(b'%');
                i += 1;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// GET /api/setup/status——Welcome 引导向导所需状态（前端判断未完成步骤）。
pub(crate) async fn setup_status(State(st): State<Shared>) -> Response {
    with_store(&st, |s| {
        let cams = s.cameras().unwrap_or_default();
        let models = std::path::Path::new(&st.data_dir)
            .join("models")
            .read_dir()
            .map(|rd| {
                rd.flatten()
                    .filter(|e| e.path().extension().map(|x| x == "onnx").unwrap_or(false))
                    .count()
            })
            .unwrap_or(0);
        let model_active = s.setting_get("model.active").ok().flatten().is_some()
            || std::env::var("LS_MODEL_PATH")
                .map(|v| !v.is_empty())
                .unwrap_or(false);
        let alert_cfg = !st.jobs.alert_channels_snapshot().is_empty();
        let remote_ready = st.remote.is_enabled();
        let vlm = s
            .setting_get("detect.mode")
            .ok()
            .flatten()
            .is_some_and(|m| matches!(m.trim(), "api" | "cascade"))
            || s.setting_get("detect.profiles")
                .ok()
                .flatten()
                .is_some_and(|p| p.trim().len() > 2);
        Ok(Json(json!({
            "steps": {
                "camera_added": !cams.is_empty(),
                "model_selected": model_active || models > 0,
                "notify_configured": alert_cfg,
                "remote_ready": remote_ready,
                "vlm_ready": vlm,
            },
            "cameras": cams.len(),
            "local_models": models,
        }))
        .into_response())
    })
}

/// PUT /api/models/active {path}——检测模型切换（本地清单内路径；重启相机生效）。
pub(crate) async fn models_active(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let path = body
        .get("path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if path.is_empty() {
        let st2 = st.clone();
        return tokio::task::spawn_blocking(move || {
            let _swap = crate::handlers::misc_status::PERSON_SWAP_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Err(e) = st2
                .pool
                .with_write(|store| store.setting_set("model.active", ""))
            {
                return detail_err(
                    axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    &format!("清除人员模型配置失败: {e}"),
                )
                .into_response();
            }
            let restarted = crate::worker::restart_all_running_unlocked(&st2);
            Json(json!({"ok": true, "cleared": true, "restarted": restarted})).into_response()
        })
        .await
        .unwrap_or_else(|_| crate::util::server_err());
    }
    if crate::util::is_unc_path(&path) {
        return detail_err(axum::http::StatusCode::FORBIDDEN, "禁止网络/UNC 模型路径")
            .into_response();
    }
    let Ok(cand_path) = std::path::Path::new(&path).canonicalize() else {
        return detail_err(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "path 必须指向一个已存在的 .onnx 文件",
        )
        .into_response();
    };
    if !cand_path.is_file()
        || !cand_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"))
    {
        return detail_err(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "path 必须指向一个 .onnx 文件",
        )
        .into_response();
    }
    let allowed_roots = [
        std::path::PathBuf::from(&st.data_dir).join("models"),
        crate::deploy::default_install_root().join("models"),
        std::path::PathBuf::from("models"),
    ];
    let in_allowed = allowed_roots.iter().any(|root| {
        root.canonicalize()
            .ok()
            .is_some_and(|r| cand_path.starts_with(&r))
    });
    if !in_allowed {
        return detail_err(
            axum::http::StatusCode::FORBIDDEN,
            "模型路径必须位于 models/ 或数据目录 models/ 内（已拒绝越界路径）",
        )
        .into_response();
    }
    let st2 = st.clone();
    tokio::task::spawn_blocking(move || {
        let _swap = crate::handlers::misc_status::PERSON_SWAP_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dev_res = st2.pool.with_read(|store| {
            Ok(st2.compute.resolve_device(
                store,
                "model_validate:person",
                "人员模型校验",
                "model_validate",
            ))
        });
        let use_gpu = match dev_res {
            Ok(Ok(d)) => d.use_gpu(),
            Ok(Err(reason)) => {
                return crate::compute::gpu_paused_error("model_validate:person", &reason);
            }
            Err(_) => return crate::util::server_err(),
        };
        let _inflight_cpu = (!use_gpu).then(|| st2.compute.enter_inflight_cpu());
        if !use_gpu && !st2.compute.allow_cpu_for("model_validate:person") {
            return crate::compute::gpu_paused_error(
                "model_validate:person",
                "人员模型校验受限 CPU 授权已撤销，已暂停校验",
            );
        }
        let validation = match crate::handlers::misc_status::validate_onnx_candidate(
            &cand_path, "person", None, use_gpu,
        ) {
            Ok(v) => v,
            Err(err) => {
                if use_gpu && !crate::compute::is_model_format_or_contract_error(&err) {
                    let reason = format!("GPU 不可用或人员模型初始化失败（未自动切换 CPU）：{err}");
                    st2.compute.mark_paused(
                        "model_validate:person",
                        "人员模型校验",
                        "model_validate",
                        &reason,
                        None,
                    );
                    return crate::compute::gpu_paused_error("model_validate:person", &reason);
                }
                return detail_err(
                    axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                    &format!("人员模型校验失败（已保留现有可用模型）：{err}"),
                )
                .into_response();
            }
        };
        drop(_inflight_cpu);
        let canon_str = crate::util::strip_windows_verbatim(&cand_path);
        if let Err(e) = st2
            .pool
            .with_write(|store| store.setting_set("model.active", &canon_str))
        {
            return detail_err(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                &format!("切换人员模型配置失败（已保留现有可用模型）: {e}"),
            )
            .into_response();
        }
        let restarted = crate::worker::restart_all_running_unlocked(&st2);
        Json(json!({
            "ok": true,
            "validated": true,
            "validation": validation,
            "restarted": restarted,
            "note": "已校验并切换检测模型，即时生效"
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| crate::util::server_err())
}
