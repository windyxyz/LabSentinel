// health/system/metrics/diagnostics/meta/signing/status placeholder endpoints/face/ppe/ws.
// 2026-11-12 batch A split. All fns pub(crate) for router registration.
// 2026-11-12 batch A split. Unused items in this superset `use` are cleaned by cargo fix.
use crate::discovery;
use crate::state::Shared;
use crate::util::*;
use axum::extract::{Query, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Value};
use std::sync::Arc;

pub(crate) async fn health_live() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

pub(crate) async fn health_ready(State(st): State<Shared>) -> Response {
    match ls_store::Store::open(&st.db_path) {
        Ok(s) => match s.integrity_check() {
            Ok(v) if v == "ok" => {
                Json(json!({"status": "ready", "checks": {"db": {"ok": true}}})).into_response()
            }
            _ => (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({"status": "degraded"})),
            )
                .into_response(),
        },
        Err(_) => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"status": "degraded", "checks": {"db": {"ok": false}}})),
        )
            .into_response(),
    }
}

pub(crate) async fn system(State(st): State<Shared>) -> Response {
    with_read_store(&st, |s| {
        let cams = s.cameras().unwrap_or_default();
        let outages = s.camera_outages().unwrap_or_default();
        let today = s.today_event_counts().unwrap_or_default();
        let today_iso = ls_core::time::local_today_iso();
        let unhandled = s
            .events_query_count(&ls_store::EventsFilter {
                status: Some("new"),
                category: Some("alert"),
                start_ts: Some(&today_iso),
                end_ts: Some(&today_iso),
                ..Default::default()
            })
            .unwrap_or(0);
        let (pending, failed, ok) = s.delivery_counts().unwrap_or((0, 0, 0));
        let mut today_counts = std::collections::BTreeMap::new();
        for (lv, n) in &today {
            today_counts.insert(lv.to_string(), *n);
        }
        let (providers, gpu_pref, gpu_active) = {
            let ep = crate::detect::runtime_ep_pref(s);
            let arr = match crate::detect::runtime_backend(s).as_str() {
                "auto_vulkan" | "vulkan" => {
                    json!(["Vulkan", "DmlExecutionProvider", "CPUExecutionProvider"])
                }
                "dml" => json!(["DmlExecutionProvider", "CPUExecutionProvider"]),
                _ => json!(["CPUExecutionProvider"]),
            };
            let active = ls_infer::yolo::ep_used();
            (arr, ep, active)
        };
        let detect = {
            let dcfg = crate::detect::DetectCfg::load(s, std::path::Path::new(&st.data_dir));
            let u = crate::detect::usage_today(s, &dcfg);
            json!({"mode": dcfg.mode,
                   "usage": {"count": u.count, "budget": u.budget,
                             "exhausted": u.exhausted()}})
        };
        let (motion_total, motion_skipped) = st.workers.motion_stats();
        let adapters = crate::gpu_enum::adapters();
        let hardware_validation =
            crate::detect::hardware_validation_status(s, &st.version, &adapters);
        let slow_inference = st.workers.slow_inference_status();
        Ok(Json(json!({
            "version": st.version,
            "schema_version": s.schema_version().unwrap_or(0),
            "backend": "rust",
            "perf": {"motion": {"total_frames": motion_total, "skipped_frames": motion_skipped,
                     "skip_ratio": if motion_total > 0 { motion_skipped as f64 / motion_total as f64 } else { 0.0 }},
                     "analysis": st.workers.performance_summary()},
            "cameras": cams.iter().map(|c| {
                let (age, last_frame, reconnects) = super::cameras::capture_health(&st, c.id);
                json!({"id": c.id, "name": c.name, "status": c.status, "type": c.type_,
                    "offline_since": outages.get(&c.id), "last_frame_at": last_frame,
                    "frame_age_s": age, "reconnect_count": reconnects})
            }).collect::<Vec<_>>(),
            "today_counts": today_counts,
            "unhandled_today": unhandled,
            "alerts": {"pending": pending, "failed": failed, "ok": ok},
            "components": {"engine": {"state": if cams.iter().any(|c| c.status == "running") { "running" } else { "idle" }},
                "go2rtc": {"ok": st.go2rtc.status()["running"].as_bool().unwrap_or(false)}},
            "config_issues": {"fail": 0, "warn": 0, "source_issues": []},
            "detect": detect,
            "providers": providers,
            "gpu_pref": gpu_pref,
            "gpu_active": gpu_active,
            "hardware_validation": hardware_validation,
            "slow_inference": slow_inference,
        })))
    })
}

/// LS-051：go2rtc 进程状态 / 一键开关。
pub(crate) async fn go2rtc_status(State(st): State<Shared>) -> Json<Value> {
    Json(st.go2rtc.status())
}

pub(crate) async fn go2rtc_configure(
    State(st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    let Some(enabled) = body.get("enabled").and_then(|v| v.as_bool()) else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "enabled 必须是布尔值")
            .into_response();
    };
    if ls_store::Store::open(&st.db_path)
        .and_then(|s| s.setting_set("go2rtc.enabled", if enabled { "1" } else { "0" }))
        .is_err()
    {
        return server_err();
    }
    st.go2rtc.set_enabled(enabled);
    Json(json!({"ok": true, "status": st.go2rtc.status()})).into_response()
}

// ---- LS-053：日报/周报调度、局域网配置、开机自启 ----

pub(crate) async fn reports_schedule_get(State(st): State<Shared>) -> Response {
    with_store(&st, |s| {
        let get = |k: &str| s.setting_get(k).ok().flatten().unwrap_or_default();
        Ok(Json(json!({
            "daily_enabled": matches!(get("report.daily_enabled").trim(), "1"|"true"|"yes"|"on"),
            "daily_time": if get("report.daily_time").is_empty() { "18:00".to_string() } else { get("report.daily_time") },
            "weekly_enabled": matches!(get("report.weekly_enabled").trim(), "1"|"true"|"yes"|"on"),
            "weekly_day": get("report.weekly_day").parse::<u8>().ok().filter(|d| (1..=7).contains(d)).unwrap_or(1),
            "weekly_time": if get("report.weekly_time").is_empty() { "18:00".to_string() } else { get("report.weekly_time") },
            "last_daily_date": get("report.last_daily_date"),
            "last_weekly_date": get("report.last_weekly_date"),
        })).into_response())
    })
}

pub(crate) async fn reports_schedule_put(
    State(st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    let hm_ok = |v: &str| {
        let mut it = v.split(':');
        let h = it.next().and_then(|x| x.parse::<u8>().ok());
        let m = it.next().and_then(|x| x.parse::<u8>().ok());
        it.next().is_none() && h.is_some_and(|h| h < 24) && m.is_some_and(|m| m < 60)
    };
    for key in ["daily_time", "weekly_time"] {
        if let Some(v) = body.get(key).and_then(|x| x.as_str()) {
            if !hm_ok(v) {
                return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "时间格式必须 HH:MM")
                    .into_response();
            }
        }
    }
    if let Some(d) = body.get("weekly_day").and_then(|x| x.as_u64()) {
        if !(1..=7).contains(&d) {
            return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "weekly_day 必须在 1~7")
                .into_response();
        }
    }
    with_store(&st, |s| {
        if let Some(v) = body.get("daily_enabled").and_then(|x| x.as_bool()) {
            s.setting_set("report.daily_enabled", if v { "1" } else { "0" })?;
        }
        if let Some(v) = body.get("daily_time").and_then(|x| x.as_str()) {
            s.setting_set("report.daily_time", v)?;
        }
        if let Some(v) = body.get("weekly_enabled").and_then(|x| x.as_bool()) {
            s.setting_set("report.weekly_enabled", if v { "1" } else { "0" })?;
        }
        if let Some(v) = body.get("weekly_day").and_then(|x| x.as_u64()) {
            s.setting_set("report.weekly_day", &v.to_string())?;
        }
        if let Some(v) = body.get("weekly_time").and_then(|x| x.as_str()) {
            s.setting_set("report.weekly_time", v)?;
        }
        Ok(Json(json!({"ok": true})).into_response())
    })
}

/// POST /api/reports/send-now——立即汇总今日并推送（测试日报配置）。
pub(crate) async fn reports_send_now(State(st): State<Shared>) -> Response {
    tokio::task::spawn_blocking(move || {
        let today = ls_core::time::local_today_iso();
        let Ok((summary, names, compliance)) = st.pool.with_read(|store| {
            let summary =
                store.report_summary(&format!("{today}T00:00:00"), &format!("{today}T23:59:59"))?;
            let names: std::collections::HashMap<i64, String> = store
                .cameras()
                .unwrap_or_default()
                .into_iter()
                .map(|c| (c.id, c.name))
                .collect();
            let compliance = store
                .compliance_counts(&today, &today, None, None)
                .unwrap_or_default();
            Ok((summary, names, compliance))
        }) else {
            return server_err();
        };
        let text = ls_jobs::report_text(
            "日报",
            summary.total,
            summary.violation,
            summary.unhandled,
            &summary.top,
            &names,
            &compliance,
        );
        let channels = st.jobs.alert_channels_snapshot();
        let mut sent = 0;
        let mut errors = Vec::new();
        for (ch, cfg) in &channels {
            let d = ls_dispatch::deliver_with_backoff(*ch, cfg, 2, &text, None, &[0, 0, 0]);
            if d.ok {
                sent += 1;
            } else if let Some(e) = d.error {
                errors.push(format!("{}: {e}", ch.name()));
            }
        }
        Json(json!({"ok": sent > 0 || channels.is_empty(), "sent": sent,
                    "channels": channels.len(), "errors": errors, "text": text}))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) async fn network_get(State(st): State<Shared>) -> Response {
    let path = crate::envfile::network_path(&st.data_dir);
    let content = std::fs::read_to_string(&path).unwrap_or_default();
    let get = |key| crate::envfile::get_key(&content, key).or_else(|| std::env::var(key).ok());
    let host = get("LS_HOST").unwrap_or_else(|| "127.0.0.1".into());
    let port = get("LS_PORT")
        .and_then(|v| v.parse::<u16>().ok())
        .unwrap_or(8000);
    let trusted = get("LS_TRUSTED_HOSTS").unwrap_or_default();
    #[cfg(windows)]
    let managed_by_scm = crate::service::active();
    #[cfg(not(windows))]
    let managed_by_scm = false;
    Json(json!({
        "lan": !crate::is_loopback_host(&host),
        "host": host, "port": port,
        "trusted_hosts": trusted,
        "managed_by_scm": managed_by_scm,
        "remote_enabled": st.remote.is_enabled(),
        "env_path": path.to_string_lossy(),
    }))
    .into_response()
}

/// PUT /api/system/network——写 .env（保留旧键/注释）；远程访问令牌由 /api/remote/config 轻量管理。
pub(crate) async fn network_put(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    static NET_CONFIG: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = NET_CONFIG.lock().unwrap_or_else(|e| e.into_inner());
    let path = crate::envfile::network_path(&st.data_dir);
    let mut content = std::fs::read_to_string(&path).unwrap_or_default();
    let lan = body.get("lan").and_then(|v| v.as_bool());
    let port = body.get("port").and_then(|v| v.as_u64());
    if let Some(p) = port {
        if !(1..=65535).contains(&p) {
            return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "端口必须在 1~65535")
                .into_response();
        }
    }
    if let Some(l) = lan {
        content =
            crate::envfile::set_key(&content, "LS_HOST", if l { "0.0.0.0" } else { "127.0.0.1" });
    }
    if let Some(p) = port {
        content = crate::envfile::set_key(&content, "LS_PORT", &p.to_string());
    }
    if let Some(t) = body.get("trusted_hosts").and_then(|v| v.as_str()) {
        if t.contains(['\n', '\r']) {
            return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "可信主机列表不能包含换行")
                .into_response();
        }
        content = crate::envfile::set_key(&content, "LS_TRUSTED_HOSTS", t.trim());
    }
    if let Err(e) = crate::envfile::write_env(&path, &content) {
        return detail_err(
            StatusCode::INTERNAL_SERVER_ERROR,
            &format!("写入 .env 失败: {e}"),
        )
        .into_response();
    }
    Json(json!({"ok": true, "env_path": path.to_string_lossy()})).into_response()
}

/// POST /api/system/restart——拉起新进程后优雅退出旧进程（.env 已落盘）。
pub(crate) async fn system_restart(State(st): State<Shared>) -> Response {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RESTARTING: AtomicBool = AtomicBool::new(false);
    let exe = std::env::current_exe()
        .unwrap_or_else(|_| std::path::PathBuf::from("labsentinel-server.exe"));
    let args: Vec<String> = std::env::args()
        .skip(1)
        .filter(|a| matches!(a.as_str(), "--launch" | "--tray"))
        .collect();
    let mut cmd = std::process::Command::new(&exe);
    let old_port = std::env::var("LS_PORT")
        .ok()
        .and_then(|p| p.parse::<u16>().ok())
        .unwrap_or(8000);
    cmd.args(&args)
        .arg("--wait-for-old-port")
        .arg(old_port.to_string());
    let content =
        std::fs::read_to_string(crate::envfile::network_path(&st.data_dir)).unwrap_or_default();
    let host = crate::envfile::get_key(&content, "LS_HOST")
        .or_else(|| std::env::var("LS_HOST").ok())
        .unwrap_or_else(|| "127.0.0.1".into());
    let port = crate::envfile::get_key(&content, "LS_PORT")
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(old_port);
    if port != old_port && std::net::TcpListener::bind((host.as_str(), port)).is_err() {
        return detail_err(
            StatusCode::CONFLICT,
            "新端口不可用，当前服务继续运行。请换一个端口后重试。",
        )
        .into_response();
    }
    #[cfg(windows)]
    if crate::service::active() {
        tokio::spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            crate::service::request(crate::service::Command::Restart);
        });
        return Json(json!({"ok": true, "spawned": true})).into_response();
    }
    if RESTARTING.swap(true, Ordering::AcqRel) {
        return detail_err(StatusCode::CONFLICT, "服务正在重启").into_response();
    }
    for key in crate::envfile::NETWORK_KEYS {
        if let Some(value) = crate::envfile::get_key(&content, key) {
            cmd.env(key, value);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    if cmd.spawn().is_err() {
        RESTARTING.store(false, Ordering::Release);
        return detail_err(StatusCode::INTERNAL_SERVER_ERROR, "无法启动新服务进程").into_response();
    }
    let st2 = Arc::clone(&st);
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        crate::graceful_shutdown(&st2, "网页重启服务");
    });
    Json(json!({"ok": true, "spawned": true})).into_response()
}

/// Windows 开机自启：HKCU\...\Run\LabSentinel（免管理员，reg.exe + CREATE_NO_WINDOW）。
#[cfg(windows)]
const AUTOSTART_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
#[cfg(windows)]
const AUTOSTART_NAME: &str = "LabSentinel";

#[cfg(windows)]
fn reg_run(args: &[&str]) -> Result<String, String> {
    let mut cmd = std::process::Command::new("reg");
    cmd.args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output().map_err(|e| format!("reg.exe 启动失败: {e}"))?;
    if !out.status.success() {
        return Err(format!("reg.exe 退出码: {}", out.status));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub(crate) async fn autostart_get() -> Response {
    #[cfg(windows)]
    {
        if crate::service::active() {
            return Json(json!({"supported": true, "enabled": true, "managed_by_scm": true}))
                .into_response();
        }
        let enabled = tokio::task::spawn_blocking(|| {
            reg_run(&["query", AUTOSTART_KEY, "/v", AUTOSTART_NAME]).is_ok()
        })
        .await
        .unwrap_or(false);
        Json(json!({"supported": true, "enabled": enabled})).into_response()
    }
    #[cfg(not(windows))]
    {
        Json(json!({"supported": false, "enabled": false})).into_response()
    }
}

pub(crate) async fn autostart_put(Json(body): Json<Value>) -> Response {
    #[cfg(windows)]
    if crate::service::active() {
        return detail_err(StatusCode::CONFLICT, "自启由 Windows 服务管理器设置").into_response();
    }
    let Some(enabled) = body.get("enabled").and_then(|v| v.as_bool()) else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "enabled 必须是布尔值")
            .into_response();
    };
    #[cfg(windows)]
    {
        let res = tokio::task::spawn_blocking(move || {
            if enabled {
                let exe = std::env::current_exe()
                    .unwrap_or_else(|_| std::path::PathBuf::from("labsentinel-server.exe"));
                let val = format!("\"{}\" --launch --tray", exe.display());
                reg_run(&[
                    "add",
                    AUTOSTART_KEY,
                    "/v",
                    AUTOSTART_NAME,
                    "/t",
                    "REG_SZ",
                    "/d",
                    &val,
                    "/f",
                ])
            } else if reg_run(&["query", AUTOSTART_KEY, "/v", AUTOSTART_NAME]).is_ok() {
                reg_run(&["delete", AUTOSTART_KEY, "/v", AUTOSTART_NAME, "/f"])
            } else {
                Ok(String::new())
            }
        })
        .await
        .unwrap_or_else(|_| Err("任务异常".into()));
        match res {
            Ok(_) => Json(json!({"supported": true, "enabled": enabled})).into_response(),
            Err(e) => detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e).into_response(),
        }
    }
    #[cfg(not(windows))]
    {
        let _ = enabled;
        Json(json!({"supported": false, "enabled": false})).into_response()
    }
}

pub(crate) static PPE_SWAP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
pub(crate) static PERSON_SWAP_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn prune_old_model_slots(slots_root: &std::path::Path, prefix: &str, keep_dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(slots_root) else {
        return;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if p != keep_dir
            && p.is_dir()
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(prefix))
        {
            let _ = std::fs::remove_dir_all(&p);
        }
    }
}

/// LS-055：模型 A/B 对比评测——同一批样本分别用当前模型与候选模型顺序推理，
/// 返回平均单帧耗时与检出数量（DirectML 会话内部已走 dml_lock 串行）。
pub(crate) async fn ppe_benchmark(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    tokio::task::spawn_blocking(move || run_ppe_benchmark(&st, &body))
        .await
        .unwrap_or_else(|_| server_err())
}

fn run_ppe_benchmark(st: &Shared, body: &Value) -> Response {
    let candidate = body
        .get("candidate_path")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if candidate.is_empty() {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "candidate_path 必填").into_response();
    }
    // 安全校验：禁止 UNC / 网络路径（防 Windows SMB NTLM 泄漏），放行本地 \\?\C:\... 并限制在受信任模型目录内
    if crate::util::is_unc_path(&candidate) {
        return detail_err(StatusCode::FORBIDDEN, "禁止网络/UNC 候选模型路径").into_response();
    }
    let Ok(cand_path) = std::path::Path::new(&candidate).canonicalize() else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "候选模型路径不存在").into_response();
    };
    if !cand_path.is_file()
        || !cand_path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("onnx"))
    {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "候选模型不是有效 .onnx 文件",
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
            StatusCode::FORBIDDEN,
            "候选模型必须位于 models/ 或数据目录 models/ 内（已拒绝越界路径）",
        )
        .into_response();
    }
    // 当前模型路径（env > app_settings > 随包）
    let Ok(store) = ls_store::Store::open(&st.db_path) else {
        return server_err();
    };
    let dev = match st.compute.resolve_device(
        &store,
        "model_validate:ppe_benchmark",
        "PPE 模型对比测试",
        "model_validate",
    ) {
        Ok(d) => d,
        Err(reason) => {
            return crate::compute::gpu_paused_error("model_validate:ppe_benchmark", &reason);
        }
    };
    let use_gpu = dev.use_gpu();
    let _inflight_cpu = (!use_gpu).then(|| st.compute.enter_inflight_cpu());
    if !use_gpu && !st.compute.allow_cpu_for("model_validate:ppe_benchmark") {
        return crate::compute::gpu_paused_error(
            "model_validate:ppe_benchmark",
            "PPE 模型对比测试受限 CPU 授权已撤销，已暂停测试",
        );
    }
    let current = std::env::var("LS_PPE_MODEL")
        .ok()
        .filter(|v| !v.is_empty())
        .or_else(|| store.setting_get("ppe_model").ok().flatten())
        .filter(|p| std::path::Path::new(p).is_file())
        .or_else(|| {
            let p = crate::deploy::default_install_root().join("models/yolo11n_ppe.onnx");
            p.is_file().then(|| p.to_string_lossy().into_owned())
        });
    let Some(current) = current else {
        return detail_err(StatusCode::CONFLICT, "当前无可用实验服模型").into_response();
    };
    // 样本：标注池（最多 20 张）→ 无则内置样张
    let mut images: Vec<(Vec<u8>, u32, u32)> = Vec::new();
    if let Ok(samples) = store.dataset_samples(None, 20) {
        for s in samples {
            let Some(p) = super::dataset::sample_path(st, &s.image_path) else {
                continue;
            };
            if let Ok((bgr, w, h)) = ls_ingest::decode_image(&p, 640, 640) {
                images.push((bgr, w, h));
            }
        }
    }
    if images.is_empty() {
        // 内置样张：纯色 640×360 BGR
        let mut bgr = Vec::with_capacity(640 * 360 * 3);
        for y in 0..360usize {
            for x in 0..640usize {
                let center = (x as i64 - 320).pow(2) + (y as i64 - 180).pow(2) < 80 * 80;
                bgr.extend_from_slice(if center {
                    &[200, 210, 220]
                } else {
                    &[80, 60, 40]
                });
            }
        }
        images.push((bgr, 640, 360));
    }
    use ls_infer::yolo::OutputFormat;
    let current_format = store
        .setting_get("ppe.output_format")
        .ok()
        .flatten()
        .and_then(|format| OutputFormat::parse(&format).ok().flatten());
    drop(store);
    let candidate_format = match body.get("candidate_format") {
        None => None,
        Some(value) => match value
            .as_str()
            .ok_or("candidate_format 必须是字符串".to_string())
            .and_then(OutputFormat::parse)
        {
            Ok(format) => format,
            Err(err) => return detail_err(StatusCode::UNPROCESSABLE_ENTITY, &err).into_response(),
        },
    };
    let run = |path: &std::path::Path, format: Option<OutputFormat>| -> Result<Value, String> {
        let classes = ls_analyzer::ppe::load_class_names(path);
        if classes.is_empty() {
            return Err("模型缺少配套 .classes.txt 类名表".into());
        }
        if !ls_analyzer::ppe::PpeConfig::default().supports_labels(&classes) {
            return Err("PPE 类名表缺少必需的实验服违规/穿戴类别（no lab coat / lab coat）".into());
        }
        let specs: Vec<_> = (0..classes.len()).map(|index| (index, 0.25, 0.0)).collect();
        let mut model = ls_infer::yolo::YoloModel::load(path, 640, 0.25, 0.5, 0.0, None, use_gpu)?;
        model.use_output_format(format);
        let mut total_ms = 0f64;
        let mut counts = vec![0usize; classes.len()];
        let mut per_image = Vec::with_capacity(images.len());
        for (index, (bgr, w, h)) in images.iter().enumerate() {
            let t = std::time::Instant::now();
            let detections = model.detect_classes(bgr, *w, *h, &specs)?;
            let elapsed = t.elapsed().as_secs_f64() * 1000.0;
            total_ms += elapsed;
            for (count, boxes) in counts.iter_mut().zip(&detections) {
                *count += boxes.len();
            }
            per_image.push(json!({"index": index + 1, "ms": elapsed,
                "detections": detections.iter().map(Vec::len).sum::<usize>()}));
        }
        let (_, hash) = cached_file_sha256(path).unwrap_or_default();
        Ok(json!({
            "output_format": model.output_format().as_str(),
            "avg_ms": total_ms / images.len() as f64,
            "detections": counts.iter().sum::<usize>(),
            "classes": classes.iter().zip(counts).map(|(class, count)| json!({"class": class, "count": count})).collect::<Vec<_>>(),
            "per_image": per_image, "input": model.input_dimensions(), "format": "ONNX", "sha256": hash,
        }))
    };
    let current_res = run(std::path::Path::new(&current), current_format);
    let cand_res = run(&cand_path, candidate_format);
    drop(_inflight_cpu);
    if use_gpu {
        for err in [current_res.as_ref().err(), cand_res.as_ref().err()]
            .into_iter()
            .flatten()
        {
            if !crate::compute::is_model_format_or_contract_error(err) {
                let reason =
                    format!("GPU 不可用或 PPE 对比测试初始化失败（未自动切换 CPU）：{err}");
                st.compute.mark_paused(
                    "model_validate:ppe_benchmark",
                    "PPE 模型对比测试",
                    "model_validate",
                    &reason,
                    None,
                );
                return crate::compute::gpu_paused_error("model_validate:ppe_benchmark", &reason);
            }
        }
    }
    if body.get("activate").and_then(Value::as_bool) == Some(true) && cand_res.is_ok() {
        let _swap = PPE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if std::env::var("LS_PPE_MODEL").is_ok_and(|p| !p.trim().is_empty()) {
            return detail_err(StatusCode::CONFLICT, "LS_PPE_MODEL 正在覆盖网页选择")
                .into_response();
        }
        let slots_root = std::path::Path::new(&st.data_dir)
            .join("models")
            .join("slots");
        let slot_dir = slots_root.join(format!("ppe-{}", crate::util::uuid_like()));
        if let Err(e) = std::fs::create_dir_all(&slot_dir) {
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("创建不可变模型槽位失败: {e}"),
            )
            .into_response();
        }
        let slot_onnx = slot_dir.join("model.onnx");
        let slot_cls = slot_dir.join("model.classes.txt");
        let src_cls = cand_path.with_extension("classes.txt");
        if let Err(e) = std::fs::copy(&cand_path, &slot_onnx).and_then(|_| {
            if src_cls.is_file() {
                std::fs::copy(&src_cls, &slot_cls).map(|_| ())
            } else {
                Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "missing classes file",
                ))
            }
        }) {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("复制模型与类名至槽位失败（已保留现有模型）: {e}"),
            )
            .into_response();
        }
        let slot_onnx_str = crate::util::strip_windows_verbatim(&slot_onnx);
        if st
            .pool
            .with_write(|s| {
                s.settings_set(&[
                    ("ppe_model", slot_onnx_str.as_str()),
                    (
                        "ppe.output_format",
                        candidate_format.map_or("auto", OutputFormat::as_str),
                    ),
                    ("ppe.enabled", "1"),
                ])
            })
            .is_err()
        {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return server_err();
        }
        crate::worker::restart_all_running_unlocked(st);
        prune_old_model_slots(&slots_root, "ppe-", &slot_dir);
    }
    Json(json!({
        "ok": current_res.is_ok() && cand_res.is_ok(),
        "images": images.len(),
        "current": current_res.unwrap_or_else(|e| json!({"error": e})),
        "candidate": cand_res.unwrap_or_else(|e| json!({"error": e})),
    }))
    .into_response()
}

// ---- 一键脱敏诊断包 ----

/// GET /api/diagnostics/bundle.zip——LS-011 升级版脱敏诊断包：
/// 版本/物理 GPU 枚举/角色级推理设备/算力暂停与 CPU 限额快照/硬件验证指纹/性能 P50-P95 与慢推理健康态/
/// 脱敏配置/最近 50 条失败投递摘要/近 2 天主日志/受限 crash.log（最多尾部 256 KiB）。
pub(crate) async fn diagnostics_bundle(State(st): State<Shared>) -> Response {
    tokio::task::spawn_blocking(move || {
        use std::io::Write;
        let mut cursor = std::io::Cursor::new(Vec::<u8>::new());
        {
            let mut zip = zip::ZipWriter::new(&mut cursor);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated);
            let mut add = |name: &str, data: &[u8]| {
                if zip.start_file(name, opts).is_ok() {
                    let _ = zip.write_all(data);
                }
            };
            add("version.txt", format!("LabSentinel {}\n", st.version).as_bytes());
            let adapters = crate::gpu_enum::adapters();
            let inference_devices = st.workers.inference_devices();
            let compute = st.compute.status(&adapters);
            let performance = st.workers.performance_summary();
            let slow_inference = st.workers.slow_inference_status();
            let (hardware_validation, redacted_cfg, failed_deliveries) = st
                .pool
                .with_read(|s| {
                    let hw = crate::detect::hardware_validation_status(s, &st.version, &adapters);
                    let mut redacted = serde_json::Map::new();
                    if let Ok(settings) = s.settings_by_prefix("") {
                        for (k, v) in settings {
                            let value = match k.as_str() {
                                "go2rtc.enabled"
                                | "report.daily_enabled"
                                | "report.weekly_enabled"
                                | "perf.motion_gate_enabled"
                                | "perf.motion_event_recording"
                                | "ppe.enabled"
                                | "ppe.coat_confirm_enabled" => {
                                    Some(json!(matches!(v.as_str(), "1" | "true" | "on")))
                                }
                                "runtime.backend" | "detect.mode" | "ppe.output_format" => {
                                    Some(json!(v))
                                }
                                _ => None,
                            };
                            if let Some(value) = value {
                                redacted.insert(k, value);
                            }
                        }
                    }
                    let failed: Vec<Value> = s
                        .deliveries(None, 200)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|d| d.status != "ok")
                        .take(50)
                        .map(|d| {
                            let clean_err = d
                                .last_error
                                .as_deref()
                                .map(crate::logger::redact_crash_text);
                            json!({
                                "id": d.id,
                                "event_id": d.event_id,
                                "channel": d.channel,
                                "status": d.status,
                                "attempts": d.attempts,
                                "receipt_code": d.receipt_code,
                                "latency_ms": d.latency_ms,
                                "last_error": clean_err,
                                "updated_ts": d.updated_ts,
                            })
                        })
                        .collect();
                    Ok((hw, Value::Object(redacted), failed))
                })
                .unwrap_or_else(|_| (Value::Null, json!({}), Vec::new()));
            let ffmpeg = ls_core::bin::find("ffmpeg");
            let go2rtc =
                crate::go2rtc::Go2rtcSupervisor::resolve_bin(&crate::deploy::default_install_root());
            let system = json!({
                "version": st.version,
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "data_dir_set": !st.data_dir.is_empty(),
                "gpu_adapters": adapters,
                "inference_devices": inference_devices,
                "compute": compute,
                "hardware_validation": hardware_validation,
                "slow_inference": slow_inference,
                "performance": performance,
                "ffmpeg": {"path_found": ffmpeg.is_file(), "file": ffmpeg.file_name().map(|s| s.to_string_lossy().to_string())},
                "go2rtc": {"found": go2rtc.is_some()},
                "go2rtc_running": st.go2rtc.status()["running"],
            });
            add(
                "system.json",
                serde_json::to_string_pretty(&system)
                    .unwrap_or_default()
                    .as_bytes(),
            );
            add(
                "config.redacted.json",
                serde_json::to_string_pretty(&redacted_cfg)
                    .unwrap_or_default()
                    .as_bytes(),
            );
            add(
                "failed_deliveries.redacted.json",
                serde_json::to_string_pretty(&failed_deliveries)
                    .unwrap_or_default()
                    .as_bytes(),
            );
            let logs_dir = std::path::Path::new(&st.data_dir).join("logs");
            for days in 0..2 {
                let date = ls_core::time::local_days_ago_date(days).replace('-', "");
                let name = format!("server-{date}.log");
                if let Some(path) = rooted_file(&logs_dir, std::path::Path::new(&name)) {
                    if let Ok(raw) = std::fs::read_to_string(path) {
                        let clean = redact_diagnostic_log(&raw);
                        add(&format!("logs/{name}"), clean.as_bytes());
                    }
                }
            }
            if let Some(crash_tail) =
                crate::logger::read_crash_tail(std::path::Path::new(&st.data_dir), 256 * 1024)
            {
                let clean_crash: String = crash_tail
                    .lines()
                    .map(|l| format!("{}\n", crate::logger::redact_crash_text(l)))
                    .collect();
                add("logs/crash.log", clean_crash.as_bytes());
            }
            let _ = zip.finish();
        }
        (
            [
                (header::CONTENT_TYPE, "application/zip"),
                (
                    header::CONTENT_DISPOSITION,
                    "attachment; filename=\"labsentinel-diagnostics.zip\"",
                ),
            ],
            cursor.into_inner(),
        )
            .into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

fn redact_diagnostic_log(raw: &str) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    for line in raw.lines() {
        let mut parts = line.splitn(3, ' ');
        let (Some(ts), Some(level)) = (parts.next(), parts.next()) else {
            continue;
        };
        if ts.len() == 19
            && ts
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'-' | b':' | b'T'))
            && matches!(level, "[INFO]" | "[WARN]" | "[ERROR]" | "[PANIC]")
        {
            let _ = writeln!(out, "{ts} {level} ***");
        }
    }
    out
}

#[cfg(test)]
#[test]
fn diagnostics_removes_freeform_secrets_including_continuations() {
    let raw = "2026-11-22T09:00:00 [WARN] rtsp://user:rtsp-secret@host\nSMTP smtp-secret\n2026-11-22T09:10:00 [ERROR] api-secret";
    assert_eq!(
        redact_diagnostic_log(raw),
        "2026-11-22T09:00:00 [WARN] ***\n2026-11-22T09:10:00 [ERROR] ***\n"
    );
}

pub(crate) async fn metrics(State(st): State<Shared>) -> Response {
    let (cams, events) = match ls_store::Store::open(&st.db_path) {
        Ok(s) => (
            s.cameras().map(|c| c.len()).unwrap_or(0),
            s.count_events().unwrap_or(0),
        ),
        Err(_) => (0, 0),
    };
    let body = format!(
        "# HELP labsentinel_cameras_total configured cameras\n\
         # TYPE labsentinel_cameras_total gauge\n\
         labsentinel_cameras_total {cams}\n\
         # HELP labsentinel_events_total stored events\n\
         # TYPE labsentinel_events_total gauge\n\
         labsentinel_events_total {events}\n\
         # HELP labsentinel_schema_version db schema version\n\
         # TYPE labsentinel_schema_version gauge\n\
         labsentinel_schema_version {}\n",
        ls_store::SCHEMA_VERSION_LATEST
    );
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

pub(crate) async fn api_v1_meta() -> Json<Value> {
    Json(json!({
        "types": {
            "enter": "进入区域", "exit": "离开区域",
            "no_lab_coat": "未穿实验服", "glove": "手套", "goggles": "护目镜"
        },
        "levels": {"1": "提示", "2": "一般", "3": "严重"},
        "statuses": {"new": "未处置", "acked": "已确认",
                     "false_positive": "误报", "ignored": "忽略"}
    }))
}

/// RA5（模型模块化）：本地可用模型清单——models/ 目录 + LS_MODEL_PATH/
/// LS_PPE_MODEL 指向项，供网页端"检测后端"选择（用户自备第三方 ONNX 亦入册）。
pub(crate) async fn models_local(State(st): State<Shared>) -> Response {
    let mut items: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<String> = Default::default();
    let install_models = crate::deploy::default_install_root().join("models");
    for name in ["yolo11n.onnx", "yolo26n.onnx"] {
        if let Some(path) =
            ls_analyzer::ppe::anchored_child(&install_models, name).filter(|path| path.is_file())
        {
            seen.insert(name.into());
            items.push(json!({"name": name, "path": path, "kind": "bundled_person", "trial": name == "yolo26n.onnx"}));
        }
    }
    // 扫描目录：data_dir/models/（按需下载/自备模型落位）+ env 指向项
    let models_dir = std::path::Path::new(&st.data_dir).join("models");
    if let Ok(rd) = std::fs::read_dir(&models_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "onnx").unwrap_or(false) {
                let name = p
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if seen.insert(name.clone()) {
                    items.push(json!({
                        "name": name,
                        "path": p.to_string_lossy(),
                        "kind": "onnx",
                        "size_bytes": std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0),
                    }));
                }
            }
        }
    }
    for env_key in ["LS_MODEL_PATH", "LS_PPE_MODEL", "LS_MODEL_FP32"] {
        if let Ok(p) = std::env::var(env_key) {
            let pp = std::path::Path::new(p.trim()).to_path_buf();
            if pp.is_file() {
                let name = pp
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if seen.insert(name.clone()) {
                    items.push(json!({
                        "name": name,
                        "path": pp.to_string_lossy(),
                        "kind": env_key,
                        "size_bytes": std::fs::metadata(&pp).map(|m| m.len()).unwrap_or(0),
                    }));
                }
            }
        }
    }
    let selected = ls_store::Store::open(&st.db_path)
        .ok()
        .and_then(|store| store.setting_get("model.active").ok().flatten())
        .filter(|path| !path.is_empty());
    Json(json!({"models": items, "active_person_model": selected})).into_response()
}

pub(crate) async fn mqtt_status(State(st): State<Shared>) -> Response {
    // RA2-S2：MQTT 事件桥接线（默认关零行为变化）。字段对齐 Python
    // mqtt_bridge.status()：queue_depth/error 为 Rust stats 未覆盖项，如实 0/null。
    let enabled = std::env::var("LS_MQTT_ENABLED")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let host = std::env::var("LS_MQTT_HOST").unwrap_or_else(|_| "127.0.0.1".into());
    let topic_prefix =
        std::env::var("LS_MQTT_TOPIC_PREFIX").unwrap_or_else(|_| "labsentinel".into());
    let (published, dropped, failed, connected) = match &st.mqtt {
        Some(bus) => {
            let (p, d, f, c) = bus.stats.snapshot();
            (p as i64, d as i64, f as i64, c)
        }
        None => (0, 0, 0, false),
    };
    Json(json!({
        "enabled": enabled,
        "available": st.mqtt.is_some(),
        "connected": connected,
        "published": published, "dropped": dropped, "failed": failed,
        "queue_depth": 0,
        "host": host, "topic_prefix": topic_prefix,
        "error": null,
    }))
    .into_response()
}

/// 版本比较（只升不降，T-110 / LS-044 修复字典序：`"0.3.9" > "0.4.0"` 必须为 false）。
fn version_gt(a: &str, b: &str) -> bool {
    let pa: Vec<u64> = a
        .split('.')
        .map(|s| s.trim().parse().unwrap_or(0))
        .collect();
    let pb: Vec<u64> = b
        .split('.')
        .map(|s| s.trim().parse().unwrap_or(0))
        .collect();
    let n = pa.len().max(pb.len());
    for i in 0..n {
        let va = pa.get(i).copied().unwrap_or(0);
        let vb = pb.get(i).copied().unwrap_or(0);
        if va != vb {
            return va > vb;
        }
    }
    false
}

const DEFAULT_UPDATE_MANIFEST_URL: &str =
    "https://github.com/windyxyz/LabSentinel/releases/latest/download/latest.json";
const DEFAULT_UPDATE_MIRROR_URL: &str =
    "https://gh-proxy.com/https://github.com/windyxyz/LabSentinel/releases/latest/download/latest.json";
const DEFAULT_UPDATE_URL_HOSTS: &str =
    "github.com,objects.githubusercontent.com,release-assets.githubusercontent.com,gh-proxy.com,mirror.ghproxy.com";

fn valid_update_source_url(raw: &str, allow_http: bool) -> Result<String, String> {
    let trimmed = raw.trim();
    let parsed = ::url::Url::parse(trimmed).map_err(|_| "更新清单 URL 格式无效".to_string())?;
    let scheme = parsed.scheme();
    if scheme != "https" && !(allow_http && scheme == "http") {
        return Err("清单 URL 必须 https（LS_UPDATE_ALLOW_HTTP=1 可豁免内网测试）".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("更新清单 URL 禁止携带凭据".into());
    }
    if parsed.host_str().unwrap_or("").is_empty() {
        return Err("更新清单 URL 缺少主机名".into());
    }
    Ok(trimmed.to_string())
}

fn url_allowed(url: &str, hosts_csv: &str, allow_http: bool) -> bool {
    let Ok(parsed) = ::url::Url::parse(url.trim()) else {
        return false;
    };
    let scheme = parsed.scheme();
    if scheme != "https" && !(allow_http && scheme == "http") {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    let Some(host) = parsed.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    hosts_csv
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .any(|h| !h.is_empty() && h == host)
}

fn build_update_sources(testing: bool) -> Vec<String> {
    let env_primary = std::env::var("LS_UPDATE_MANIFEST_URL")
        .ok()
        .map(|v| v.trim().to_string());
    let mut sources = Vec::new();
    match env_primary.as_deref() {
        Some(v) if matches!(v.to_ascii_lowercase().as_str(), "off" | "0" | "disabled") => {
            return Vec::new();
        }
        Some(v) if !v.is_empty() => {
            sources.push(v.to_string());
        }
        _ => {
            if testing {
                return Vec::new();
            }
            sources.push(DEFAULT_UPDATE_MANIFEST_URL.to_string());
            sources.push(DEFAULT_UPDATE_MIRROR_URL.to_string());
        }
    }
    if let Ok(mirrors) = std::env::var("LS_UPDATE_MIRROR_URLS") {
        for item in mirrors.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if !sources.iter().any(|existing| existing == item) {
                sources.push(item.to_string());
            }
        }
    }
    sources
}

/// LS-011 更新检查核心：顺序尝试主源与国内镜像，403/429/5xx/超时自动回退下一源；
/// 当配置了 `pubkey` 时拉取伴生 `.minisig` 并执行真实 Ed25519/Blake2b-512 验签。
pub(crate) fn check_update_from_sources(
    current: &str,
    sources: &[String],
    pubkey: Option<&str>,
    allow_http: bool,
    allowed_hosts_csv: &str,
) -> Value {
    let mut result = json!({
        "enabled": !sources.is_empty(),
        "current": current,
        "update_available": false,
        "latest": null,
        "url": null,
        "sha256": null,
        "notes": null,
        "published_at": null,
        "channel": null,
        "mirrors": [],
        "source_url": null,
        "used_mirror": false,
        "rate_limited": false,
        "attempts": [],
        "signature_verified": false,
        "signature_status": if pubkey.is_some_and(|k| !k.trim().is_empty()) { "missing" } else { "unverified_no_pubkey" },
        "hint": "",
        "error": "",
    });
    if sources.is_empty() {
        return result;
    }
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(std::time::Duration::from_secs(6)))
        .http_status_as_error(false)
        .max_redirects(3)
        .build()
        .into();

    let mut attempts: Vec<Value> = Vec::new();
    let mut rate_limited = false;
    let mut last_error = String::new();
    let pubkey_clean = pubkey.map(str::trim).filter(|k| !k.is_empty());

    for (idx, raw_url) in sources.iter().enumerate() {
        let valid_url = match valid_update_source_url(raw_url, allow_http) {
            Ok(u) => u,
            Err(err) => {
                last_error = err.clone();
                attempts.push(json!({"url": raw_url, "ok": false, "error": err}));
                continue;
            }
        };
        let mut resp = match agent.get(&valid_url).call() {
            Ok(r) => r,
            Err(e) => {
                let err = format!("清单拉取失败: {e}");
                last_error = err.clone();
                attempts.push(json!({"url": valid_url, "ok": false, "error": err}));
                continue;
            }
        };
        let status = resp.status().as_u16();
        if status == 403 || status == 429 {
            rate_limited = true;
            let err = format!("上游触发限流（HTTP {status}）");
            last_error = err.clone();
            attempts.push(json!({"url": valid_url, "ok": false, "status": status, "error": err}));
            continue;
        }
        if !(200..300).contains(&status) {
            let err = format!("更新源返回 HTTP {status}");
            last_error = err.clone();
            attempts.push(json!({"url": valid_url, "ok": false, "status": status, "error": err}));
            continue;
        }
        let body_bytes = match resp
            .body_mut()
            .with_config()
            .limit(2 * 1024 * 1024)
            .read_to_vec()
        {
            Ok(b) => b,
            Err(e) => {
                let err = format!("清单读取失败（或体积超 2 MiB）: {e}");
                last_error = err.clone();
                attempts
                    .push(json!({"url": valid_url, "ok": false, "status": status, "error": err}));
                continue;
            }
        };
        let data: Value = match serde_json::from_slice(&body_bytes) {
            Ok(v) => v,
            Err(_) => {
                let err = "清单非有效 JSON".to_string();
                last_error = err.clone();
                attempts
                    .push(json!({"url": valid_url, "ok": false, "status": status, "error": err}));
                continue;
            }
        };

        // LS-011：若已配置公钥，拉取伴生 .minisig 并做真实 Ed25519/Blake2b-512 验签
        let mut sig_verified = false;
        let mut sig_status = "unverified_no_pubkey";
        if let Some(pk) = pubkey_clean {
            let sig_url = format!("{valid_url}.minisig");
            match agent.get(&sig_url).call() {
                Ok(mut sig_resp) if sig_resp.status().is_success() => {
                    match sig_resp
                        .body_mut()
                        .with_config()
                        .limit(16 * 1024)
                        .read_to_string()
                    {
                        Ok(sig_text) => {
                            match crate::minisig::verify_minisig(pk, &sig_text, &body_bytes) {
                                Ok(_) => {
                                    sig_verified = true;
                                    sig_status = "verified";
                                }
                                Err(err) => {
                                    sig_status = "invalid";
                                    last_error = format!("更新清单 minisig 验签失败：{err}");
                                    attempts.push(json!({"url": valid_url, "ok": false, "status": status, "error": last_error}));
                                    result["attempts"] = json!(attempts);
                                    result["rate_limited"] = json!(rate_limited);
                                    result["source_url"] = json!(valid_url);
                                    result["used_mirror"] = json!(idx > 0);
                                    result["signature_verified"] = json!(false);
                                    result["signature_status"] = json!(sig_status);
                                    result["error"] = json!(last_error);
                                    result["hint"] = json!("更新清单签名校验未通过（可能已被篡改），已拒绝采信，请勿安装来源不明的安装包");
                                    return result;
                                }
                            }
                        }
                        Err(e) => {
                            let err = format!("读取 .minisig 签名文件失败: {e}");
                            last_error = err.clone();
                            attempts.push(json!({"url": valid_url, "ok": false, "status": status, "error": err}));
                            continue;
                        }
                    }
                }
                Ok(sig_resp) => {
                    let err = format!(
                        "缺少伴生 .minisig 签名文件（HTTP {}）",
                        sig_resp.status().as_u16()
                    );
                    last_error = err.clone();
                    attempts.push(
                        json!({"url": valid_url, "ok": false, "status": status, "error": err}),
                    );
                    continue;
                }
                Err(e) => {
                    let err = format!("拉取 .minisig 签名文件失败: {e}");
                    last_error = err.clone();
                    attempts.push(
                        json!({"url": valid_url, "ok": false, "status": status, "error": err}),
                    );
                    continue;
                }
            }
        }

        attempts.push(json!({"url": valid_url, "ok": true, "status": status}));
        result["latest"] = data.get("version").cloned().unwrap_or(Value::Null);
        if let Some(l) = data.get("version").and_then(|v| v.as_str()) {
            result["update_available"] = json!(version_gt(l, current));
        }
        let platform = data
            .get("platforms")
            .and_then(|p| p.get("windows-x64-setup").or_else(|| p.get("windows-x64")));
        let dl_url = platform
            .and_then(|p| p.get("url"))
            .and_then(Value::as_str)
            .or_else(|| data.get("url").and_then(Value::as_str));
        let sha256 = platform
            .and_then(|p| p.get("sha256"))
            .and_then(Value::as_str)
            .or_else(|| data.get("sha256").and_then(Value::as_str));
        let notes = data
            .get("notes")
            .and_then(Value::as_str)
            .or_else(|| data.get("notes_url").and_then(Value::as_str));
        result["sha256"] = sha256.map_or(Value::Null, |s| json!(s));
        result["notes"] = notes.map_or(Value::Null, |s| json!(s));
        for k in ["published_at", "channel"] {
            result[k] = data
                .get(k)
                .and_then(Value::as_str)
                .map_or(Value::Null, |s| json!(s));
        }
        let mut effective_hosts = if allowed_hosts_csv.trim().is_empty() {
            DEFAULT_UPDATE_URL_HOSTS.to_string()
        } else {
            allowed_hosts_csv.to_string()
        };
        if let Ok(parsed_src) = ::url::Url::parse(&valid_url) {
            if let Some(h) = parsed_src.host_str() {
                effective_hosts.push(',');
                effective_hosts.push_str(h);
            }
        }
        if let Some(u) = dl_url {
            if url_allowed(u, &effective_hosts, allow_http) {
                result["url"] = json!(u);
            }
        }
        if let Some(mirrors_arr) = data.get("mirrors").and_then(Value::as_array) {
            let clean_mirrors: Vec<Value> = mirrors_arr
                .iter()
                .filter_map(Value::as_str)
                .filter(|m| valid_update_source_url(m, allow_http).is_ok())
                .map(|m| json!(m))
                .collect();
            result["mirrors"] = Value::Array(clean_mirrors);
        }
        result["source_url"] = json!(valid_url);
        result["used_mirror"] = json!(idx > 0);
        result["rate_limited"] = json!(rate_limited);
        result["attempts"] = json!(attempts);
        result["signature_verified"] = json!(sig_verified);
        result["signature_status"] = json!(sig_status);
        result["hint"] = json!(if idx > 0 {
            "主更新源访问受限，已自动通过备用镜像源完成检查"
        } else if sig_verified {
            "已通过 Ed25519 minisig 签名校验"
        } else {
            ""
        });
        return result;
    }

    result["attempts"] = json!(attempts);
    result["rate_limited"] = json!(rate_limited);
    result["error"] = json!(last_error);
    result["hint"] = json!(if rate_limited {
        "检测到 GitHub 更新源 403/429 限流，建议配置 LS_UPDATE_MIRROR_URLS 国内镜像源或稍后重试"
    } else {
        "更新源暂时不可达，请检查网络或配置 LS_UPDATE_MIRROR_URLS 国内镜像源"
    });
    result
}

static UPDATE_CACHE: std::sync::Mutex<Option<(std::time::Instant, Value)>> =
    std::sync::Mutex::new(None);

pub(crate) async fn update_check_status(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let sources = build_update_sources(st.testing);
    let current = st.version.clone();
    if sources.is_empty() {
        return Json(check_update_from_sources(&current, &[], None, false, "")).into_response();
    }
    let refresh = q.get("refresh").map(|v| v == "1").unwrap_or(false);
    if !refresh {
        if let Ok(g) = UPDATE_CACHE.lock() {
            if let Some((ts, cached)) = g.as_ref() {
                if ts.elapsed() < std::time::Duration::from_secs(3600) {
                    return Json(cached.clone()).into_response();
                }
            }
        }
    }
    let allow_http = std::env::var("LS_UPDATE_ALLOW_HTTP")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let pubkey = std::env::var("LS_UPDATE_PUBKEY")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let hosts = std::env::var("LS_UPDATE_URL_HOSTS").unwrap_or_default();
    let result = tokio::task::spawn_blocking(move || {
        check_update_from_sources(&current, &sources, pubkey.as_deref(), allow_http, &hosts)
    })
    .await
    .unwrap_or_else(|_| {
        json!({
            "enabled": true,
            "current": st.version,
            "update_available": false,
            "error": "更新检查任务异常",
            "hint": "请稍后重试",
        })
    });
    if result["error"].as_str().unwrap_or("").is_empty() {
        if let Ok(mut g) = UPDATE_CACHE.lock() {
            *g = Some((std::time::Instant::now(), result.clone()));
        }
    }
    Json(result).into_response()
}

pub(crate) async fn logs_tail(
    State(st): State<Shared>,
    Query(q): Query<std::collections::HashMap<String, String>>,
) -> Response {
    let limit: usize = q
        .get("limit")
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
        .clamp(1, 2000);
    let (log_name, lines) = tokio::task::spawn_blocking(move || {
        crate::logger::read_tail(std::path::Path::new(&st.data_dir), limit)
    })
    .await
    .unwrap_or_default();
    let lines: Vec<_> = lines.iter().map(|line| redact_line(line)).collect();
    Json(json!({"lines": lines, "file": format!("logs/{log_name}"),
                "note": if lines.is_empty() { "暂无落盘日志（GUI 启动后写 data/logs/server-*.log）" } else { "" }}))
        .into_response()
}

/// 行内脱敏：键含敏感词时值打码。
fn redact_line(line: &str) -> String {
    let sensitive = ["token", "key", "secret", "password", "webhook"];
    let lower = line.to_ascii_lowercase();
    if sensitive.iter().any(|w| lower.contains(w)) {
        // 键=值 形态：保留键，值打码
        match line.split_once('=') {
            Some((k, _)) => format!("{k}=***"),
            None => {
                if lower.contains("bearer ") {
                    format!("{} ***", &line[..lower.find("bearer").unwrap_or(0) + 6])
                } else {
                    line.to_string()
                }
            }
        }
    } else {
        line.to_string()
    }
}

pub(crate) async fn ppe_status(State(st): State<Shared>) -> Response {
    with_read_store(&st, |s| {
        let selection = crate::worker::resolve_ppe_model(s);
        let model_path = selection.path;
        let installed = model_path.is_some();
        let enabled = selection.enabled;
        let source = selection.source;
        let warning = selection.warning;
        let (size_bytes, sha256) = model_path
            .as_deref()
            .and_then(cached_file_sha256)
            .unwrap_or((-1, String::new()));
        let classes = model_path
            .as_deref()
            .map(ls_analyzer::ppe::load_class_names)
            .unwrap_or_default();
        let (loaded, failed) = st.workers.ppe_runtime_counts();
        let active = installed && enabled && (loaded > 0 || failed == 0);
        let warning = if enabled && failed > 0 {
            Some(format!("{failed} 路来源加载 PPE 模型失败，使用人员检测"))
        } else {
            warning
        };
        let coat_confirm_enabled = s
            .setting_get("ppe.coat_confirm_enabled")
            .ok()
            .flatten()
            .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"));
        let coat_confirmation = coat_confirm_enabled
            && model_path
                .as_ref()
                .is_some_and(|path| crate::worker::bundled_ppe_model(std::path::Path::new(path)));
        let (violation_conf, wearing_conf) = crate::worker::ppe_thresholds(s, coat_confirmation);
        Ok(Json(json!({
            "installed": installed,
            "enabled": enabled,
            "violation_conf": violation_conf,
            "wearing_conf": wearing_conf,
            "coat_confirmation": coat_confirmation,
            "close_mask_available": crate::worker::close_mask_assets().is_some(),
            "close_mask_enabled": crate::worker::close_mask_enabled(s),
            "output_format": s.setting_get("ppe.output_format")?.unwrap_or_else(|| "auto".into()),
            "source": source,
            "bundled": selection.bundled,
            "mode": if active { "ppe" } else { "person_only" },
            "active": active,
            "loaded_sources": loaded,
            "failed_sources": failed,
            "classes": classes,
            "warning": warning,
            "license_confirmed_required": !installed,
            "license_notice": if selection.bundled {
                "实验服模型已随安装包提供（权重由 Roboflow 训练数据集派生，数据集许可 CC BY 4.0，署名见 NOTICE）。已默认启用，可随时关闭或替换。"
            } else {
                "实验服模型权重由 Roboflow 训练数据集派生，具体许可仍待确认（Q-08）。下载即表示你已阅读并接受该数据集的用途限制。"
            },
            "sha256": sha256,
            "size_bytes": size_bytes,
            "model_path": model_path.as_ref().map(|p| {
                // P2-6：只回显文件名（不泄露目录布局）
                std::path::Path::new(p).file_name().map(|f| f.to_string_lossy().into_owned())
            }),
            "note": if !installed {
                "安装包未内置实验服模型；可上传自定义 ONNX 或更新到随包版本"
            } else if enabled && failed > 0 {
                "部分来源 PPE 加载失败，请查看诊断日志"
            } else if active && loaded == 0 {
                "已配置实验服模型，分析来源启动时加载"
            } else if enabled {
                "实验服模型已启用"
            } else {
                "实验服检测已关闭（仅人员检测）"
            },
        }))
        .into_response())
    })
}

/// PUT /api/models/ppe/config——启停实验服检测及可调置信度阈值 {enabled?, violation_conf?, wearing_conf?}；运行中相机软重启。
pub(crate) async fn ppe_config(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let enabled = body.get("enabled").and_then(|v| v.as_bool());
    let close_mask = body.get("close_mask_enabled").and_then(Value::as_bool);
    if body.get("close_mask_enabled").is_some() && close_mask.is_none() {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "close_mask_enabled 必须是布尔值",
        )
        .into_response();
    }
    if close_mask == Some(true) && crate::worker::close_mask_assets().is_none() {
        return detail_err(
            StatusCode::CONFLICT,
            "当前安装缺少随包的近景口罩模型，请更新安装包",
        )
        .into_response();
    }
    let v_conf = body.get("violation_conf").and_then(|v| v.as_f64());
    let w_conf = body.get("wearing_conf").and_then(|v| v.as_f64());
    let parsed_output_format = match body.get("output_format") {
        None => None,
        Some(value) => {
            let Some(value) = value.as_str() else {
                return detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "output_format 必须是字符串",
                )
                .into_response();
            };
            match ls_infer::yolo::OutputFormat::parse(value) {
                Ok(fmt_opt) => Some((value.to_string(), fmt_opt)),
                Err(err) => {
                    return detail_err(StatusCode::UNPROCESSABLE_ENTITY, &err).into_response()
                }
            }
        }
    };
    if enabled.is_none()
        && close_mask.is_none()
        && v_conf.is_none()
        && w_conf.is_none()
        && parsed_output_format.is_none()
    {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "至少提供 enabled / close_mask_enabled / violation_conf / wearing_conf / output_format 之一",
        )
        .into_response();
    }
    if let Some(v) = v_conf {
        if !(0.05..=0.95).contains(&v) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "violation_conf 必须在 0.05~0.95 之间",
            )
            .into_response();
        }
    }
    if let Some(v) = w_conf {
        if !(0.05..=0.95).contains(&v) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "wearing_conf 必须在 0.05~0.95 之间",
            )
            .into_response();
        }
    }
    let st2 = st.clone();
    tokio::task::spawn_blocking(move || {
        let _swap = PPE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, fmt_opt)) = &parsed_output_format {
            let active_path_use_gpu = st2.pool.with_read(|s| {
                let sel = crate::worker::resolve_ppe_model(s);
                let dev = st2.compute.resolve_device(
                    s,
                    "model_validate:ppe_config",
                    "PPE 输出格式校验",
                    "model_validate",
                );
                Ok((sel.path, dev))
            });
            let (active_path, dev_res) = match active_path_use_gpu {
                Ok(v) => v,
                Err(_) => return server_err(),
            };
            let use_gpu = match dev_res {
                Ok(d) => d.use_gpu(),
                Err(reason) => {
                    return crate::compute::gpu_paused_error("model_validate:ppe_config", &reason);
                }
            };
            if let Some(path) = active_path {
                let _inflight_cpu = (!use_gpu).then(|| st2.compute.enter_inflight_cpu());
                if !use_gpu && !st2.compute.allow_cpu_for("model_validate:ppe_config") {
                    return crate::compute::gpu_paused_error(
                        "model_validate:ppe_config",
                        "PPE 输出格式校验受限 CPU 授权已撤销，已暂停校验",
                    );
                }
                if let Err(err) = validate_onnx_candidate(&path, "ppe", *fmt_opt, use_gpu) {
                    if use_gpu && !crate::compute::is_model_format_or_contract_error(&err) {
                        st2.compute.mark_paused(
                            "model_validate:ppe_config",
                            "PPE 输出格式校验",
                            "model_validate",
                            &err,
                            None,
                        );
                        return crate::compute::gpu_paused_error("model_validate:ppe_config", &err);
                    }
                    return detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        &format!("输出格式与当前 PPE 模型不兼容（已保留原配置）：{err}"),
                    )
                    .into_response();
                }
            }
        }
        let output_format = parsed_output_format.map(|(raw, _)| raw);
        let saved = st2.pool.with_write(|s| {
            let violation = v_conf.map(|v| format!("{v:.2}"));
            let wearing = w_conf.map(|v| format!("{v:.2}"));
            let mut writes = Vec::new();
            if let Some(en) = enabled {
                writes.push(("ppe.enabled", if en { "1" } else { "0" }));
            }
            if let Some(en) = close_mask {
                writes.push(("ppe.close_mask_enabled", if en { "1" } else { "0" }));
            }
            if let Some(v) = violation.as_deref() {
                writes.push(("ppe.violation_conf", v));
            }
            if let Some(v) = wearing.as_deref() {
                writes.push(("ppe.wearing_conf", v));
            }
            if let Some(format) = output_format.as_deref() {
                writes.push(("ppe.output_format", format));
            }
            s.settings_set(&writes)?;
            let cur_en = s
                .setting_get("ppe.enabled")
                .ok()
                .flatten()
                .map(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"))
                .unwrap_or(true);
            let cm_en = crate::worker::close_mask_enabled(s);
            Ok((cur_en, cm_en))
        });
        let (cur_en, cm_en) = match saved {
            Ok(v) => v,
            Err(_) => return server_err(),
        };
        let restarted = crate::worker::restart_all_running_unlocked(&st2);
        Json(json!({"ok": true, "enabled": cur_en, "close_mask_enabled": cm_en, "restarted": restarted})).into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// 按 (path, len, mtime_ns) 缓存大文件 SHA256，避免 `/api/models/ppe/status` 轮询反复整文件读盘。
fn cached_file_sha256(path: &std::path::Path) -> Option<(i64, String)> {
    type CacheEntry = (String, u64, u128, String);
    static CACHE: std::sync::Mutex<Option<CacheEntry>> = std::sync::Mutex::new(None);
    let md = std::fs::metadata(path).ok()?;
    let len = md.len();
    let mtime_ns = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let key = path.to_string_lossy().into_owned();
    if let Ok(g) = CACHE.lock() {
        if let Some((k, l, m, h)) = g.as_ref() {
            if k == &key && *l == len && *m == mtime_ns {
                return Some((len as i64, h.clone()));
            }
        }
    }
    let bytes = std::fs::read(path).ok()?;
    let hash = sha256_hex(&bytes);
    if let Ok(mut g) = CACHE.lock() {
        *g = Some((key, len, mtime_ns, hash.clone()));
    }
    Some((len as i64, hash))
}

/// POST /api/models/ppe/upload——上传自定义实验服 ONNX（multipart 字段 file，可选 classes、output_format）。
/// LS-002 原子槽位替换：写 `<data_dir>/models/slots/ppe-<uuid>/model.{onnx,classes.txt}` → 校验契约/必需标签/1 帧解码 →
/// 单事务切指针并重启，旧模型零原地覆写；失败删槽位保留现役。
pub(crate) async fn ppe_upload(
    State(st): State<Shared>,
    mut mp: axum::extract::Multipart,
) -> Response {
    const MAX: usize = 200 * 1024 * 1024;
    let mut data: Option<Vec<u8>> = None;
    let mut classes_raw: Option<String> = None;
    let mut output_format_raw: Option<String> = None;
    let mut filename = String::new();
    loop {
        match mp.next_field().await {
            Ok(Some(mut field)) => {
                let name = field.name().unwrap_or("").to_string();
                if name == "classes" {
                    if let Ok(b) = field.bytes().await {
                        if b.len() <= 256 * 1024 {
                            if let Ok(s) = String::from_utf8(b.to_vec()) {
                                if !s.trim().is_empty() {
                                    classes_raw = Some(s);
                                }
                            }
                        }
                    }
                    continue;
                }
                if name == "output_format" {
                    if let Ok(b) = field.bytes().await {
                        if b.len() <= 1024 {
                            if let Ok(s) = String::from_utf8(b.to_vec()) {
                                let trimmed = s.trim();
                                if !trimmed.is_empty() {
                                    output_format_raw = Some(trimmed.to_string());
                                }
                            }
                        }
                    }
                    continue;
                }
                if name != "file" {
                    continue;
                }
                filename = field.file_name().unwrap_or("").to_string();
                let mut buf = Vec::new();
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if buf.len().saturating_add(chunk.len()) > MAX {
                                return detail_err(
                                    StatusCode::PAYLOAD_TOO_LARGE,
                                    "模型文件超过 200MB",
                                )
                                .into_response();
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(e) => {
                            return detail_err(
                                StatusCode::BAD_REQUEST,
                                &format!("读取上传内容失败: {e}"),
                            )
                            .into_response();
                        }
                    }
                }
                data = Some(buf);
            }
            Ok(None) => break,
            Err(e) => {
                return detail_err(StatusCode::BAD_REQUEST, &format!("解析上传失败: {e}"))
                    .into_response()
            }
        }
    }
    let Some(bytes) = data.filter(|d| !d.is_empty()) else {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "缺少 file 字段或文件为空")
            .into_response();
    };
    let parsed_output_format = match output_format_raw.as_deref() {
        None => None,
        Some(raw) => match ls_infer::yolo::OutputFormat::parse(raw) {
            Ok(opt) => opt,
            Err(err) => return detail_err(StatusCode::UNPROCESSABLE_ENTITY, &err).into_response(),
        },
    };
    if !filename.is_empty() && !filename.to_ascii_lowercase().ends_with(".onnx") {
        crate::logger::warn(&format!("[ppe] 上传文件扩展名非 .onnx: {filename}"));
    }
    let st2 = st.clone();
    tokio::task::spawn_blocking(move || {
        let _swap = PPE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let models_root = std::path::Path::new(&st2.data_dir).join("models");
        let slots_root = models_root.join("slots");
        let slot_dir = slots_root.join(format!("ppe-{}", crate::util::uuid_like()));
        if let Err(e) = std::fs::create_dir_all(&slot_dir) {
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("创建模型槽位目录失败: {e}"),
            )
            .into_response();
        }
        let slot_onnx = slot_dir.join("model.onnx");
        let slot_cls = slot_dir.join("model.classes.txt");
        if let Err(e) = std::fs::write(&slot_onnx, &bytes) {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("写入槽位模型失败: {e}"),
            )
            .into_response();
        }
        let Ok(store) = ls_store::Store::open(&st2.db_path) else {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return server_err();
        };
        let active_cls = store
            .setting_get("ppe_model")
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())
            .map(|p| std::path::PathBuf::from(p).with_extension("classes.txt"))
            .filter(|p| p.is_file());
        let cls_res = if let Some(ref txt) = classes_raw {
            std::fs::write(&slot_cls, txt)
        } else if let Some(prev_cls) = active_cls {
            std::fs::copy(prev_cls, &slot_cls).map(|_| ())
        } else {
            let bundled_cls =
                crate::deploy::default_install_root().join("models/yolo11n_ppe.classes.txt");
            let repo_cls = std::path::PathBuf::from("models/yolo11n_ppe.classes.txt");
            if bundled_cls.is_file() {
                std::fs::copy(bundled_cls, &slot_cls).map(|_| ())
            } else if repo_cls.is_file() {
                std::fs::copy(repo_cls, &slot_cls).map(|_| ())
            } else {
                Ok(())
            }
        };
        if let Err(e) = cls_res {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("写入模型类名表失败（已保留现有模型）: {e}"),
            )
            .into_response();
        }
        let dev = match st2.compute.resolve_device(
            &store,
            "model_validate:ppe_upload",
            "PPE 模型上传校验",
            "model_validate",
        ) {
            Ok(d) => d,
            Err(reason) => {
                let _ = std::fs::remove_dir_all(&slot_dir);
                return crate::compute::gpu_paused_error("model_validate:ppe_upload", &reason);
            }
        };
        drop(store);
        let use_gpu = dev.use_gpu();
        let _inflight_cpu = (!use_gpu).then(|| st2.compute.enter_inflight_cpu());
        if !use_gpu && !st2.compute.allow_cpu_for("model_validate:ppe_upload") {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return crate::compute::gpu_paused_error(
                "model_validate:ppe_upload",
                "PPE 模型上传校验受限 CPU 授权已撤销，已暂停校验",
            );
        }
        let validation =
            match validate_onnx_candidate(&slot_onnx, "ppe", parsed_output_format, use_gpu) {
                Ok(v) => v,
                Err(err) => {
                    let _ = std::fs::remove_dir_all(&slot_dir);
                    if use_gpu && !crate::compute::is_model_format_or_contract_error(&err) {
                        let reason = format!(
                            "GPU 不可用或 PPE 上传校验初始化失败（未自动切换 CPU）：{err}"
                        );
                        st2.compute.mark_paused(
                            "model_validate:ppe_upload",
                            "PPE 模型上传校验",
                            "model_validate",
                            &reason,
                            None,
                        );
                        return crate::compute::gpu_paused_error(
                            "model_validate:ppe_upload",
                            &reason,
                        );
                    }
                    return detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        &format!("候选模型校验失败（已保留现有可用模型）：{err}"),
                    )
                    .into_response();
                }
            };
        drop(_inflight_cpu);
        let loaded_classes = ls_analyzer::ppe::load_class_names(&slot_onnx);
        let env_override = std::env::var("LS_PPE_MODEL")
            .ok()
            .is_some_and(|v| !v.trim().is_empty());
        let warning: Option<&str> = if env_override {
            Some("已保存并校验通过，但当前设置了 LS_PPE_MODEL 环境变量，需移除该环境变量后自定义模型才会生效")
        } else {
            None
        };
        let fmt_str = parsed_output_format
            .map(ls_infer::yolo::OutputFormat::as_str)
            .unwrap_or("auto");
        let slot_onnx_str = crate::util::strip_windows_verbatim(&slot_onnx);
        if let Err(e) = st2.pool.with_write(|s| {
            s.settings_set(&[
                ("ppe_model", slot_onnx_str.as_str()),
                ("ppe.enabled", "1"),
                ("ppe.output_format", fmt_str),
            ])
        }) {
            let _ = std::fs::remove_dir_all(&slot_dir);
            return detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &format!("切换模型配置失败（已保留现有模型）: {e}"),
            )
            .into_response();
        }
        let restarted = crate::worker::restart_all_running_unlocked(&st2);
        prune_old_model_slots(&slots_root, "ppe-", &slot_dir);
        Json(json!({
            "ok": true,
            "validated": true,
            "validation": validation,
            "enabled": true,
            "size_bytes": bytes.len(),
            "restarted": restarted,
            "classes": loaded_classes,
            "warning": warning,
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// LS-109/LS-002 统一模型校验核心：加载 ONNX（尊重 GPU 门控）、核对必需类表及输入张量并跑 1 帧合成解码。
pub(crate) fn validate_onnx_candidate(
    path: &std::path::Path,
    role: &str,
    output_format: Option<ls_infer::yolo::OutputFormat>,
    use_gpu: bool,
) -> Result<Value, String> {
    if role == "ppe" {
        let classes = ls_analyzer::ppe::load_class_names(path);
        if classes.is_empty() {
            return Err("PPE 模型缺少配套 .classes.txt 类名表".into());
        }
        if !ls_analyzer::ppe::PpeConfig::default().supports_labels(&classes) {
            return Err(
                "PPE 类名表缺少必需的实验服违规/穿戴类别（如 no lab coat / lab coat）".into(),
            );
        }
        let specs: Vec<_> = (0..classes.len()).map(|index| (index, 0.25, 0.0)).collect();
        let mut model = ls_infer::yolo::YoloModel::load(path, 640, 0.25, 0.5, 0.0, None, use_gpu)?;
        model.use_output_format(output_format);
        let dummy = vec![114u8; 640 * 360 * 3];
        let _ = model.detect_classes(&dummy, 640, 360, &specs)?;
        return Ok(json!({
            "role": role,
            "format": "ONNX",
            "output_format": model.output_format().as_str(),
            "input": model.input_dimensions(),
            "classes": classes.len(),
        }));
    }
    let mut model = ls_infer::yolo::YoloModel::load(path, 640, 0.4, 0.5, 0.0, None, use_gpu)?;
    model.use_output_format(output_format);
    let dummy = vec![114u8; 640 * 360 * 3];
    let _ = model.detect(&dummy, 640, 360)?;
    Ok(json!({
        "role": role,
        "format": "ONNX",
        "output_format": model.output_format().as_str(),
        "input": model.input_dimensions(),
    }))
}

/// POST /api/models/ppe/reset——恢复随包模型（清除自定义路径）并启用。
pub(crate) async fn ppe_reset(State(st): State<Shared>) -> Response {
    tokio::task::spawn_blocking(move || {
        let _swap = PPE_SWAP_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if st
            .pool
            .with_write(|s| {
                s.settings_set(&[
                    ("ppe_model", ""),
                    ("ppe.enabled", "1"),
                    ("ppe.output_format", "auto"),
                ])
            })
            .is_err()
        {
            return server_err();
        }
        let restarted = crate::worker::restart_all_running_unlocked(&st);
        Json(json!({"ok": true, "enabled": true, "restarted": restarted})).into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// GET /api/discovery/subnets——先返回本机可用私有网段列表，由用户确认目标网段后再扫描。
pub(crate) async fn discovery_subnets() -> Response {
    tokio::task::spawn_blocking(|| {
        Json(json!({
            "subnets": discovery::local_subnets(),
            "lan": discovery::lan_addresses(),
        }))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// POST /api/discovery/scan——按用户指定的目标网段（最大 /24）精准扫描 RTSP/ONVIF 相机。
pub(crate) async fn discovery_scan(Json(body): Json<Value>) -> Response {
    let subnet = body
        .get("subnet")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let timeout = body
        .get("timeout")
        .and_then(|v| v.as_f64())
        .map(|v| v.clamp(1.0, 5.0) as u64)
        .unwrap_or(2);
    if subnet.is_empty() {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "请先指定要扫描的目标网段（例如 192.168.1.0/24）",
        )
        .into_response();
    }
    tokio::task::spawn_blocking(move || match discovery::scan_subnet(&subnet, timeout) {
        Ok(devices) => {
            let hint = if devices.is_empty() {
                "指定网段未发现设备：请确认摄像头与主机网段一致、已开启 RTSP(554) 或 ONVIF(80/8000)，或手输 RTSP 地址"
            } else {
                ""
            };
            Json(json!({
                "subnet": subnet,
                "devices": devices,
                "lan": discovery::lan_addresses(),
                "error": hint,
            }))
            .into_response()
        }
        Err(msg) => detail_err(StatusCode::UNPROCESSABLE_ENTITY, &msg).into_response(),
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) async fn discovery_probe(
    State(_st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    let host = body
        .get("host")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if host.is_empty() {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "host 必填").into_response();
    }
    let port = body.get("port").and_then(|v| v.as_i64()).unwrap_or(554);
    if !(1..=65535).contains(&port) {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "port 必须在 1-65535").into_response();
    }
    let username = body
        .get("username")
        .and_then(|v| v.as_str())
        .map(String::from);
    let password = body
        .get("password")
        .and_then(|v| v.as_str())
        .map(String::from);
    tokio::task::spawn_blocking(move || {
        Json(discovery::probe_host(
            &host,
            port as u16,
            username.as_deref(),
            password.as_deref(),
        ))
        .into_response()
    })
    .await
    .unwrap_or_else(|_| server_err())
}

pub(crate) async fn shutdown_server(State(st): State<Shared>) -> Response {
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        crate::graceful_shutdown(&st, "网页停止服务");
    });
    Json(json!({"ok": true, "message": "服务将在 300ms 内退出"})).into_response()
}

#[cfg(test)]
mod ls011_tests {
    use super::*;
    use crate::tests::helpers::{req, seed_schema, test_state_cfg_dir};
    use http_body_util::BodyExt;
    use ring::rand::SystemRandom;
    use ring::signature::Ed25519KeyPair;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    fn spawn_stub_http(
        routes: Vec<(String, u16, String)>,
    ) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let expected = routes.len();
        let handle = std::thread::spawn(move || {
            for _ in 0..expected {
                let Ok((mut stream, _)) = listener.accept() else {
                    break;
                };
                let mut buf = [0u8; 2048];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req_text = String::from_utf8_lossy(&buf[..n]);
                let path = req_text
                    .lines()
                    .next()
                    .and_then(|l| l.split_whitespace().nth(1))
                    .unwrap_or("/");
                let (code, body) = routes
                    .iter()
                    .find(|(p, _, _)| p == path)
                    .map(|(_, c, b)| (*c, b.as_str()))
                    .unwrap_or((404, "not found"));
                let resp = format!(
                    "HTTP/1.1 {code} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        (format!("http://{addr}"), handle)
    }

    #[test]
    fn update_check_falls_back_on_403_and_verifies_minisig() {
        let rng = SystemRandom::new();
        let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref()).unwrap();
        let manifest_body = json!({
            "version": "1.2.0",
            "channel": "stable",
            "published_at": "2026-12-17T10:00:00",
            "platforms": {
                "windows-x64-setup": {
                    "url": "https://github.com/windyxyz/LabSentinel/releases/download/v1.2.0/LabSentinel-setup-1.2.0.exe",
                    "sha256": "abcd1234"
                }
            },
            "mirrors": ["https://mirror.example.org/latest.json"]
        })
        .to_string();
        let (pub_txt, sig_txt) = crate::minisig::sign_for_test(
            &kp,
            [1, 2, 3, 4, 5, 6, 7, 8],
            manifest_body.as_bytes(),
            "file:latest.json",
            true,
        );
        let (base, handle) = spawn_stub_http(vec![
            ("/primary/latest.json".into(), 403, "rate limited".into()),
            ("/mirror/latest.json".into(), 200, manifest_body.clone()),
            ("/mirror/latest.json.minisig".into(), 200, sig_txt),
        ]);
        let sources = vec![
            format!("{base}/primary/latest.json"),
            format!("{base}/mirror/latest.json"),
        ];
        let res = check_update_from_sources("0.9.6", &sources, Some(&pub_txt), true, "");
        handle.join().unwrap();
        assert_eq!(res["update_available"], true);
        assert_eq!(res["latest"], "1.2.0");
        assert_eq!(res["used_mirror"], true);
        assert_eq!(res["rate_limited"], true);
        assert_eq!(res["signature_verified"], true);
        assert_eq!(res["signature_status"], "verified");
        assert_eq!(res["attempts"].as_array().unwrap().len(), 2);

        // 篡改正文必被拒绝（update_available=false, signature_status="invalid"）
        let tampered = manifest_body.replace("1.2.0", "9.9.9");
        let (_, good_sig) = crate::minisig::sign_for_test(
            &kp,
            [1, 2, 3, 4, 5, 6, 7, 8],
            manifest_body.as_bytes(),
            "file:latest.json",
            true,
        );
        let (base2, handle2) = spawn_stub_http(vec![
            ("/latest.json".into(), 200, tampered),
            ("/latest.json.minisig".into(), 200, good_sig),
        ]);
        let bad_res = check_update_from_sources(
            "0.9.6",
            &[format!("{base2}/latest.json")],
            Some(&pub_txt),
            true,
            "",
        );
        handle2.join().unwrap();
        assert_eq!(bad_res["update_available"], false);
        assert_eq!(bad_res["signature_verified"], false);
        assert_eq!(bad_res["signature_status"], "invalid");
    }

    #[tokio::test]
    async fn diagnostics_bundle_includes_gpu_compute_failed_deliveries_and_redacted_crash_log() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("diag_ls011.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let cid = store
            .add_camera_full("cam-diag", "unused.mp4", "file", "")
            .unwrap();
        let eid = store
            .add_event(&ls_store::NewEvent {
                ts: "2026-12-17T10:00:00",
                camera_id: cid,
                type_: "enter_no_ppe",
                level: 2,
                track_id: 1,
                detail: "test",
                snapshot: None,
            })
            .unwrap();
        let did = store.add_delivery(eid, "dingtalk").unwrap();
        store
            .update_delivery(
                did,
                "failed",
                2,
                Some("webhook failed https://user:topsecret@oapi.dingtalk.com/robot/send?token=abc123"),
            )
            .unwrap();
        let logs_dir = dir.path().join("logs");
        std::fs::create_dir_all(&logs_dir).unwrap();
        crate::logger::write_crash_record(
            &logs_dir,
            "main",
            "src/main.rs:99",
            "panic rtsp://admin:pass999@10.0.0.2/live",
        )
        .unwrap();

        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);
        let resp = req(&app, "GET", "/api/diagnostics/bundle.zip", None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();

        let mut sys_txt = String::new();
        archive
            .by_name("system.json")
            .unwrap()
            .read_to_string(&mut sys_txt)
            .unwrap();
        let sys_json: Value = serde_json::from_str(&sys_txt).unwrap();
        assert!(sys_json.get("gpu_adapters").is_some());
        assert!(sys_json.get("inference_devices").is_some());
        assert!(sys_json.get("compute").is_some());
        assert!(sys_json.get("hardware_validation").is_some());
        assert!(sys_json.get("slow_inference").is_some());
        assert!(sys_json.get("performance").is_some());

        let mut fail_txt = String::new();
        archive
            .by_name("failed_deliveries.redacted.json")
            .unwrap()
            .read_to_string(&mut fail_txt)
            .unwrap();
        assert!(fail_txt.contains("dingtalk"));
        assert!(!fail_txt.contains("topsecret"));
        assert!(!fail_txt.contains("abc123"));

        let mut crash_txt = String::new();
        archive
            .by_name("logs/crash.log")
            .unwrap()
            .read_to_string(&mut crash_txt)
            .unwrap();
        assert!(crash_txt.contains("[PANIC]"));
        assert!(!crash_txt.contains("pass999"));
    }
}
