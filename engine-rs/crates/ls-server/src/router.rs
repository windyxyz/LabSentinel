//! 统一精简路由注册表（LS-105：1 接口 → 1 实现，彻底清理死接口、旧兼容接口、重型认证与声光/插件）。

use crate::*;
use axum::routing::patch;

pub fn dump_routes() -> serde_json::Value {
    let mut routes = Vec::new();
    for (method, path) in ROUTE_INVENTORY {
        routes.push(serde_json::json!({"method": method, "path": path}));
    }
    serde_json::json!({ "routes": routes })
}

pub const ROUTE_INVENTORY: &[(&str, &str)] = &[
    // ---- 健康、系统与极简远程访问 ----
    ("GET", "/api/health/live"),
    ("GET", "/api/health/ready"),
    ("GET", "/api/system"),
    ("GET", "/api/go2rtc/status"),
    ("PUT", "/api/go2rtc/config"),
    ("GET", "/api/system/network"),
    ("PUT", "/api/system/network"),
    ("POST", "/api/system/restart"),
    ("POST", "/api/system/shutdown"),
    ("GET", "/api/system/autostart"),
    ("PUT", "/api/system/autostart"),
    ("GET", "/api/metrics"),
    ("GET", "/api/v1/meta"),
    ("GET", "/api/mqtt/status"),
    ("GET", "/api/update/check"),
    ("GET", "/api/logs"),
    ("GET", "/api/diagnostics/bundle.zip"),
    ("GET", "/api/fs/list"),
    ("GET", "/api/setup/status"),
    // ---- 极简移动端远程访问（保留完整查看、AI 对话与控制） ----
    ("GET", "/api/remote/config"),
    ("PUT", "/api/remote/config"),
    ("POST", "/api/remote/rotate"),
    ("GET", "/api/remote/auth"),
    ("POST", "/api/remote/login"),
    ("POST", "/api/remote/logout"),
    // ---- 相机、发现（定网段）与遥测 ----
    ("GET", "/api/cameras"),
    ("POST", "/api/cameras"),
    ("DELETE", "/api/cameras/:id"),
    ("GET", "/api/cameras/:id/status"),
    ("PUT", "/api/cameras/:id/group"),
    ("PUT", "/api/cameras/:id/analyzer"),
    ("PUT", "/api/cameras/:id/analysis-source"),
    ("POST", "/api/cameras/:id/start"),
    ("POST", "/api/cameras/:id/stop"),
    ("GET", "/api/cameras/:id/webrtc"),
    ("GET", "/api/cameras/:cid/snapshot"),
    ("POST", "/api/cameras/:cid/copy-config"),
    ("POST", "/api/cameras/bulk"),
    ("GET", "/api/cameras/usb-devices"),
    ("GET", "/api/discovery/subnets"),
    ("POST", "/api/discovery/scan"),
    ("POST", "/api/discovery/probe"),
    ("POST", "/api/telemetry/thermal"),
    // ---- 区域、空间抑制、规则与预设 ----
    ("GET", "/api/zones"),
    ("POST", "/api/zones"),
    ("PUT", "/api/zones/:zid"),
    ("DELETE", "/api/zones/:zid"),
    ("GET", "/api/cameras/:cid/spatial"),
    ("GET", "/api/cameras/:cid/lab-rules"),
    ("PUT", "/api/cameras/:cid/lab-rules"),
    ("POST", "/api/cameras/:cid/masks"),
    ("DELETE", "/api/cameras/:cid/masks/:id"),
    ("POST", "/api/events/:eid/remember-spot"),
    ("DELETE", "/api/cameras/:cid/fp-spots/:id"),
    ("GET", "/api/review/suppressions"),
    ("GET", "/api/review/suppressions/:id/snapshot"),
    ("POST", "/api/review/suppressions/:id/sample"),
    ("GET", "/api/rules"),
    ("POST", "/api/rules"),
    ("PUT", "/api/rules/:rid"),
    ("PATCH", "/api/rules/:rid/enabled"),
    ("DELETE", "/api/rules/:rid"),
    ("GET", "/api/rule-templates"),
    ("POST", "/api/rule-templates"),
    ("PUT", "/api/rule-templates/:tid"),
    ("DELETE", "/api/rule-templates/:tid"),
    ("POST", "/api/rule-templates/:tid/apply"),
    ("GET", "/api/scene-packs"),
    ("POST", "/api/scene-packs/preview"),
    ("POST", "/api/scene-packs/apply"),
    ("GET", "/api/calendar"),
    ("POST", "/api/calendar"),
    ("DELETE", "/api/calendar/:d"),
    // ---- 事件、证据、语义检索与导出 ----
    ("GET", "/api/events"),
    ("POST", "/api/events/:id/status"),
    ("POST", "/api/events/bulk-status"),
    ("GET", "/api/events/:id/notes"),
    ("POST", "/api/events/:id/notes"),
    ("GET", "/api/events/timeline"),
    ("GET", "/api/events/:eid/snapshot"),
    ("GET", "/api/events/:eid/overlay"),
    ("GET", "/api/events/:eid/explain"),
    ("GET", "/api/events/:eid/video"),
    ("GET", "/api/events/:eid/thumb"),
    ("GET", "/api/events/:eid/evidence.zip"),
    ("GET", "/api/events/explore"),
    ("GET", "/api/events/explore/settings"),
    ("PUT", "/api/events/explore/settings"),
    ("GET", "/api/export/audit-pack.zip"),
    ("GET", "/api/export/events.csv"),
    ("GET", "/api/export/stats.csv"),
    // ---- 统计与定时报告 ----
    ("GET", "/api/stats/summary"),
    ("GET", "/api/stats/daily"),
    ("GET", "/api/stats/compliance"),
    ("GET", "/api/stats/weekly"),
    ("GET", "/api/stats/hourly"),
    ("GET", "/api/stats/hotspots"),
    ("GET", "/api/stats/quality"),
    ("GET", "/api/reports/schedule"),
    ("PUT", "/api/reports/schedule"),
    ("POST", "/api/reports/send-now"),
    ("GET", "/api/audit"),
    // ---- 告警中心（已彻底移除物理声光执行器） ----
    ("GET", "/api/alerts/status"),
    ("GET", "/api/alerts/config"),
    ("PUT", "/api/alerts/config"),
    ("POST", "/api/alerts/config/reset"),
    ("GET", "/api/alerts/push-policy"),
    ("PUT", "/api/alerts/push-policy"),
    ("POST", "/api/alert-test"),
    ("GET", "/api/alert-template"),
    ("PUT", "/api/alert-template"),
    ("POST", "/api/alert-template/preview"),
    ("GET", "/api/alert-deliveries"),
    ("POST", "/api/alert-deliveries/:did/retry"),
    ("GET", "/api/alert-silences"),
    ("POST", "/api/alert-silences"),
    ("DELETE", "/api/alert-silences/:sid"),
    ("GET", "/api/escalation/status"),
    // ---- 检测、模型与 AI 助手（全量保留并统一） ----
    ("GET", "/api/detect/config"),
    ("PUT", "/api/detect/config"),
    ("POST", "/api/detect/runtime/cpu-consent"),
    ("PUT", "/api/detect/runtime/cpu-cap"),
    ("POST", "/api/detect/runtime/retry-gpu"),
    ("POST", "/api/detect/test"),
    ("GET", "/api/detect/profiles"),
    ("POST", "/api/detect/profiles"),
    ("POST", "/api/detect/profiles/:id/activate"),
    ("DELETE", "/api/detect/profiles/:id"),
    ("POST", "/api/detect/models"),
    ("GET", "/api/detect/local-vlm"),
    ("POST", "/api/detect/local-vlm/start"),
    ("POST", "/api/detect/local-vlm/stop"),
    ("GET", "/api/models/local"),
    ("PUT", "/api/models/active"),
    ("GET", "/api/models/ppe/status"),
    ("PUT", "/api/models/ppe/config"),
    ("POST", "/api/models/ppe/upload"),
    ("POST", "/api/models/ppe/reset"),
    ("POST", "/api/models/ppe/benchmark"),
    ("GET", "/api/assistant/sessions"),
    ("POST", "/api/assistant/sessions"),
    ("GET", "/api/assistant/sessions/:id"),
    ("POST", "/api/assistant/sessions/:id/messages"),
    ("GET", "/api/assistant/reports"),
    ("POST", "/api/assistant/reports"),
    ("PATCH", "/api/assistant/reports/:id"),
    ("GET", "/api/assistant/reports/:id/export.md"),
    ("GET", "/api/assistant/roles"),
    ("PUT", "/api/assistant/roles"),
    ("POST", "/api/assistant/roles/embeddings/test"),
    // ---- 人脸识别与统一人员库（已砍旧 /api/face/persons* 与 /api/face/status） ----
    ("GET", "/api/face/config"),
    ("PUT", "/api/face/config"),
    ("POST", "/api/face/models/local/install"),
    ("POST", "/api/face/models/:id/test"),
    ("PUT", "/api/face/cameras/:id"),
    ("POST", "/api/face/recognize"),
    ("GET", "/api/face/library"),
    ("POST", "/api/face/library"),
    ("DELETE", "/api/face/library"),
    ("DELETE", "/api/face/library/:id"),
    ("GET", "/api/face/events/:id"),
    // ---- 文件夹巡检 & 网页标注池 ----
    ("GET", "/api/folder-images"),
    ("GET", "/api/folder-images/summary"),
    ("POST", "/api/folders/:cid/scan"),
    ("GET", "/api/folder-images/export.csv"),
    ("GET", "/api/folder-images/:iid/file"),
    ("GET", "/api/folder-images/:iid/thumb"),
    ("POST", "/api/dataset/samples/from-event/:eid"),
    ("POST", "/api/dataset/samples/from-folder/:iid"),
    ("POST", "/api/dataset/samples/capture/:cid"),
    ("GET", "/api/dataset/samples"),
    ("GET", "/api/dataset/samples/:id/image"),
    ("PUT", "/api/dataset/samples/:id"),
    ("DELETE", "/api/dataset/samples/:id"),
    ("GET", "/api/dataset/export.zip"),
    // ---- 配置、唯一存储清理与备份 ----
    ("GET", "/api/config/export"),
    ("GET", "/api/config/validate"),
    ("POST", "/api/config/import"),
    ("GET", "/api/storage"),
    ("POST", "/api/storage/preview"),
    ("POST", "/api/storage/cleanup"),
    ("POST", "/api/storage/compact"),
    ("PUT", "/api/storage/policy"),
    ("GET", "/api/backups/status"),
    ("POST", "/api/backups/run"),
    // ---- MCP ----
    ("GET", "/api/mcp/config"),
    ("PUT", "/api/mcp/config"),
    ("GET", "/api/mcp/tokens"),
    ("POST", "/api/mcp/tokens"),
    ("DELETE", "/api/mcp/tokens/:id"),
    ("POST", "/api/mcp/receipts/verify"),
    ("POST", "/mcp"),
    ("GET", "/mcp"),
    ("DELETE", "/mcp"),
    // ---- WebSocket ----
    ("GET", "/ws/events"),
    ("GET", "/ws/detections/:cid"),
    ("GET", "/ws/webrtc/:cid"),
];

pub fn build_router(state: Shared) -> Router {
    let api = Router::new()
        .route("/health/live", get(health_live))
        .route("/health/ready", get(health_ready))
        .route("/system", get(system))
        .route("/go2rtc/status", get(go2rtc_status))
        .route("/go2rtc/config", put(go2rtc_configure))
        .route(
            "/reports/schedule",
            get(reports_schedule_get).put(reports_schedule_put),
        )
        .route("/reports/send-now", post(reports_send_now))
        .route("/system/network", get(network_get).put(network_put))
        .route("/system/restart", post(system_restart))
        .route("/system/shutdown", post(shutdown_server))
        .route("/system/autostart", get(autostart_get).put(autostart_put))
        // 极简移动端远程访问
        .route(
            "/remote/config",
            get(remote_access::remote_config_get).put(remote_access::remote_config_put),
        )
        .route("/remote/rotate", post(remote_access::remote_rotate))
        .route("/remote/auth", get(remote_access::remote_auth_redirect))
        .route("/remote/login", post(remote_access::remote_login))
        .route("/remote/logout", post(remote_access::remote_logout))
        // 标注池（保留为独立按需工具页）
        .route("/dataset/samples/from-event/:eid", post(samples_from_event))
        .route(
            "/dataset/samples/from-folder/:iid",
            post(samples_from_folder),
        )
        .route("/dataset/samples/capture/:cid", post(samples_capture))
        .route("/dataset/samples", get(samples_list))
        .route(
            "/dataset/samples/:id",
            put(sample_update).delete(sample_delete),
        )
        .route("/dataset/samples/:id/image", get(sample_image))
        .route("/dataset/export.zip", get(dataset_export))
        .route("/diagnostics/bundle.zip", get(diagnostics_bundle))
        // 事件与语义检索
        .route("/events", get(events))
        .route("/events/:id/status", post(set_status))
        .route("/events/:id/notes", get(event_notes).post(add_event_note))
        .route("/events/bulk-status", post(bulk_event_status))
        .route("/events/timeline", get(events_timeline))
        .route("/events/:eid/snapshot", get(event_snapshot))
        .route("/events/:eid/overlay", get(event_overlay))
        .route("/events/:eid/explain", get(event_explain))
        .route("/events/:eid/video", get(event_video))
        .route("/events/:eid/thumb", get(event_thumb))
        .route("/events/:eid/evidence.zip", get(event_evidence_zip))
        .route("/events/explore", get(semantic::explore))
        .route(
            "/events/explore/settings",
            get(semantic::status).put(semantic::configure),
        )
        // 相机与定网段发现
        .route("/cameras", get(cameras).post(add_camera))
        .route("/cameras/:id", delete(delete_camera))
        .route("/cameras/:id/status", get(camera_status))
        .route("/cameras/:id/group", put(set_camera_group))
        .route("/cameras/:id/analyzer", put(set_camera_analyzer))
        .route("/cameras/:id/analysis-source", put(set_analysis_source))
        .route("/cameras/:id/start", post(start_camera))
        .route("/cameras/:id/stop", post(stop_camera))
        .route("/cameras/:id/webrtc", get(camera_webrtc))
        .route("/cameras/:cid/snapshot", get(camera_snapshot))
        .route("/cameras/:cid/copy-config", post(copy_camera_config))
        .route("/cameras/bulk", post(cameras_bulk))
        .route("/cameras/usb-devices", get(usb_devices))
        .route("/discovery/subnets", get(discovery_subnets))
        .route("/discovery/scan", post(discovery_scan))
        .route("/discovery/probe", post(discovery_probe))
        .route("/telemetry/thermal", post(thermal_sample))
        // 区域与规则
        .route("/zones", get(zones_list).post(add_zone))
        .route("/zones/:zid", delete(delete_zone).put(update_zone))
        .route("/cameras/:cid/spatial", get(spatial_settings))
        .route(
            "/cameras/:cid/lab-rules",
            get(camera_lab_rules).put(save_camera_lab_rules),
        )
        .route("/cameras/:cid/masks", post(create_camera_mask))
        .route("/cameras/:cid/masks/:id", delete(remove_camera_mask))
        .route("/events/:eid/remember-spot", post(remember_event_spot))
        .route(
            "/cameras/:cid/fp-spots/:id",
            delete(remove_false_positive_spot),
        )
        .route("/review/suppressions", get(suppressions_list))
        .route("/review/suppressions/:id/snapshot", get(suppression_image))
        .route(
            "/review/suppressions/:id/sample",
            post(samples_from_suppression),
        )
        .route("/rules", get(rules_list).post(add_rule))
        .route("/rules/:rid", delete(delete_rule).put(update_rule_grace))
        .route("/rules/:rid/enabled", patch(update_rule_enabled))
        .route("/rule-templates", get(templates_list).post(add_template))
        .route(
            "/rule-templates/:tid",
            put(update_template).delete(delete_template),
        )
        .route("/rule-templates/:tid/apply", post(apply_rule_template))
        .route("/scene-packs", get(scene_packs))
        .route("/scene-packs/preview", post(scene_preview))
        .route("/scene-packs/apply", post(scene_apply))
        // 统计、审计与导出
        .route("/stats/summary", get(stats_summary))
        .route("/stats/daily", get(stats_daily))
        .route("/stats/compliance", get(stats_compliance))
        .route("/stats/weekly", get(stats_weekly))
        .route("/stats/hourly", get(stats_hourly))
        .route("/stats/hotspots", get(stats_hotspots))
        .route("/stats/quality", get(stats_quality))
        .route("/audit", get(audit_list))
        .route("/export/events.csv", get(export_events_csv))
        .route("/export/stats.csv", get(export_stats_csv))
        .route("/export/audit-pack.zip", get(export_audit_pack))
        // 存储与备份（唯一入口）
        .route("/storage", get(storage::usage))
        .route("/storage/preview", post(storage::preview))
        .route("/storage/cleanup", post(storage::cleanup))
        .route("/storage/compact", post(storage::compact))
        .route("/storage/policy", put(storage::set_policy))
        .route("/backups/status", get(backups_status))
        .route("/backups/run", post(backups_run))
        // 告警中心
        .route("/alerts/status", get(alerts_status))
        .route(
            "/alerts/config",
            get(alerts_config_get).put(alerts_config_put),
        )
        .route("/alerts/config/reset", post(alerts_config_reset))
        .route(
            "/alerts/push-policy",
            get(push_policy_get).put(push_policy_put),
        )
        .route("/alert-test", post(alert_test))
        .route(
            "/alert-template",
            get(alert_template_get).put(alert_template_put),
        )
        .route("/alert-template/preview", post(alert_template_preview))
        .route("/alert-deliveries", get(deliveries_list))
        .route("/alert-deliveries/:did/retry", post(retry_delivery))
        .route("/alert-silences", get(silences_list).post(add_silence))
        .route("/alert-silences/:sid", delete(delete_silence))
        .route("/escalation/status", get(escalation_status))
        .route("/calendar", get(calendar_list).post(set_calendar))
        .route("/calendar/:d", delete(delete_calendar))
        // 检测、模型与 AI 助手
        .route(
            "/detect/config",
            get(detect_config_get).put(detect_config_put),
        )
        .route(
            "/detect/runtime/cpu-consent",
            post(detect::runtime_cpu_consent),
        )
        .route("/detect/runtime/cpu-cap", put(detect::runtime_cpu_cap))
        .route("/detect/runtime/retry-gpu", post(detect::runtime_retry_gpu))
        .route("/detect/test", post(detect_test))
        .route(
            "/detect/profiles",
            get(detect_profiles_get).post(detect_profile_upsert),
        )
        .route(
            "/detect/profiles/:id/activate",
            post(detect_profile_activate),
        )
        .route("/detect/profiles/:id", delete(detect_profile_delete))
        .route("/detect/models", post(detect_models))
        .route("/detect/local-vlm", get(local_vlm::local_vlm_status))
        .route("/detect/local-vlm/start", post(local_vlm::local_vlm_start))
        .route("/detect/local-vlm/stop", post(local_vlm::local_vlm_stop))
        .route("/models/local", get(models_local))
        .route("/models/active", put(models_active))
        .route("/models/ppe/status", get(ppe_status))
        .route("/models/ppe/config", put(ppe_config))
        .route(
            "/models/ppe/upload",
            post(ppe_upload).layer(axum::extract::DefaultBodyLimit::max(205 * 1024 * 1024)),
        )
        .route("/models/ppe/reset", post(ppe_reset))
        .route("/models/ppe/benchmark", post(ppe_benchmark))
        .route(
            "/assistant/sessions",
            get(ai_sessions).post(ai_open_session),
        )
        .route("/assistant/sessions/:id", get(ai_session))
        .route("/assistant/sessions/:id/messages", post(ai_ask))
        .route(
            "/assistant/reports",
            get(ai_reports).post(ai_generate_report),
        )
        .route("/assistant/reports/:id", patch(ai_archive_report))
        .route("/assistant/reports/:id/export.md", get(ai_report_markdown))
        .route("/assistant/roles", get(ai_roles).put(ai_save_roles))
        .route("/assistant/roles/embeddings/test", post(ai_test_embeddings))
        // 人脸与统一人员库
        .route("/face/config", get(face_config).put(face_update_config))
        .route("/face/models/local/install", post(face_install_local))
        .route("/face/models/:id/test", post(face_test_api))
        .route("/face/cameras/:id", put(face_set_camera))
        .route(
            "/face/recognize",
            post(face_recognize).layer(axum::extract::DefaultBodyLimit::max(6 * 1024 * 1024)),
        )
        .route(
            "/face/library",
            get(face_library)
                .post(face_register)
                .delete(face_clear_all)
                .layer(axum::extract::DefaultBodyLimit::max(26 * 1024 * 1024)),
        )
        .route("/face/library/:id", delete(face_remove_from_library))
        .route("/face/events/:id", get(face_event_match))
        // 文件夹巡检
        .route("/folder-images", get(folder_images_list))
        .route("/folder-images/summary", get(folder_images_summary))
        .route("/folders/:cid/scan", post(folder_scan))
        .route("/folder-images/export.csv", get(folder_images_csv))
        .route("/folder-images/:iid/file", get(folder_image_file))
        .route("/folder-images/:iid/thumb", get(folder_image_thumb))
        // 配置与运维
        .route("/config/export", get(config_export))
        .route("/config/validate", get(config_validate))
        .route("/config/import", post(config_import))
        .route("/metrics", get(metrics))
        .route("/v1/meta", get(api_v1_meta))
        .route("/mqtt/status", get(mqtt_status))
        .route("/update/check", get(update_check_status))
        .route("/logs", get(logs_tail))
        .route("/fs/list", get(fs_list))
        .route("/setup/status", get(setup_status))
        // MCP 管理
        .route(
            "/mcp/config",
            get(crate::mcp::config).put(crate::mcp::update_config),
        )
        .route(
            "/mcp/tokens",
            get(crate::mcp::tokens).post(crate::mcp::issue_token),
        )
        .route("/mcp/tokens/:id", delete(crate::mcp::revoke_token))
        .route("/mcp/receipts/verify", post(crate::mcp::verify_receipt))
        .fallback(|| async {
            (
                axum::http::StatusCode::NOT_FOUND,
                axum::Json(serde_json::json!({"detail": "API route not found"})),
            )
        })
        .with_state(state.clone());

    let ws = Router::new()
        .route("/ws/events", get(ws_events))
        .route("/ws/webrtc/:cid", get(ws_webrtc))
        .route("/ws/detections/:cid", get(ws_detections))
        .with_state(state.clone());

    let mut app = Router::new().nest("/api", api).merge(ws).route(
        crate::mcp::ENDPOINT,
        post(crate::mcp::handle)
            .get(crate::mcp::no_stream)
            .delete(crate::mcp::no_stream),
    );
    if !state.web_dist.is_empty() {
        let index = std::path::Path::new(&state.web_dist).join("index.html");
        app = app.fallback_service(
            get_service(ServeDir::new(&state.web_dist).fallback(ServeFile::new(index)))
                .layer(axum::middleware::from_fn(static_cache_policy)),
        );
    }
    app.layer(axum::middleware::from_fn_with_state(
        state.clone(),
        guard_middleware,
    ))
    .with_state(state)
}
