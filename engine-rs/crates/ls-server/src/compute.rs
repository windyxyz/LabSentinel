use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use ls_ingest::GlobalCpuCap;
use serde::Serialize;
use serde_json::{json, Value};

const CPU_CAP_KEY: &str = "runtime.cpu_cap_percent";

#[derive(Clone, Debug)]
pub(crate) struct CapUpdateError {
    pub detail: String,
    pub revoked_tasks: Vec<String>,
}

/// 跟踪正在执行的非 worker CPU 推理任务（如 `semantic`/`local_face`/`model_validate`），
/// 确保两段撤销在全部在途 CPU 推理退出后才解除系统级 CPU 硬上限。
pub(crate) struct InflightCpuGuard(Arc<(Mutex<usize>, Condvar)>);

impl Drop for InflightCpuGuard {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        if let Ok(mut count) = lock.lock() {
            *count = count.saturating_sub(1);
            if *count == 0 {
                cv.notify_all();
            }
        }
    }
}

/// 统一执行算力目标：`Gpu` 或已获授权且受全局 CPU 上限约束的 `CappedCpu`。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExecDevice {
    Gpu,
    CappedCpu,
}

impl ExecDevice {
    pub fn use_gpu(self) -> bool {
        matches!(self, Self::Gpu)
    }
}

pub(crate) fn gpu_paused_error(task_id: &str, reason: &str) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    (
        StatusCode::CONFLICT,
        axum::Json(json!({
            "detail": reason,
            "code": "gpu_paused",
            "task_id": task_id,
        })),
    )
        .into_response()
}

pub(crate) fn is_model_format_or_contract_error(err: &str) -> bool {
    [
        "读取模型失败",
        "模型文件不存在",
        "文件不存在",
        "找不到模型",
        "找不到指定的文件",
        "os error 2",
        "No such file",
        "Protobuf parsing",
        "INVALID_PROTOBUF",
        "INVALID_GRAPH",
        "Unsupported model IR",
        "Load model from",
        "类名",
        "classes.txt",
        "输出格式",
        "不支持的输出",
        "不支持的输入",
        "模型输出",
        "缺少必需标签",
        "维度",
        "形状",
        "tensor",
        "模型无效",
        "模型路径",
        "SHA256",
    ]
    .iter()
    .any(|kw| err.contains(kw))
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct PausedTask {
    pub task_id: String,
    pub label: String,
    pub kind: String,
    pub reason: String,
    pub paused_at: String,
    pub progress_note: Option<String>,
}

#[derive(Clone, Debug)]
struct CpuFallbackSession {
    granted_tasks: HashSet<String>,
    cap_percent: u32,
    started_at: String,
}

struct Inner {
    session: Option<CpuFallbackSession>,
    paused_tasks: BTreeMap<String, PausedTask>,
    cap: GlobalCpuCap,
    preferred_cap_percent: u32,
    #[cfg(test)]
    force_cap_error: Option<String>,
}

impl Inner {
    fn new(preferred_cap_percent: u32) -> Self {
        Self {
            session: None,
            paused_tasks: BTreeMap::new(),
            cap: GlobalCpuCap::new(),
            preferred_cap_percent: preferred_cap_percent
                .clamp(GlobalCpuCap::MIN_PERCENT, GlobalCpuCap::MAX_PERCENT),
            #[cfg(test)]
            force_cap_error: None,
        }
    }

    fn apply_os_cap(&mut self, percent: u32) -> Result<u32, String> {
        #[cfg(test)]
        if let Some(err) = self.force_cap_error.clone() {
            return Err(err);
        }
        self.cap.apply(percent)
    }

    fn clear_os_cap(&mut self) {
        self.cap.clear();
    }
}

/// LS-109 统一算力调度状态（GPU 优先 + 无 GPU 默认暂停 + 当次临时知情同意 + 整机 CPU 硬上限）。
///
/// 不变量：
/// - `session` 仅存在进程内存中，服务重启后自动清空，永不沿用旧同意；
/// - 停止单任务时立即从 `granted_tasks` 移除，若无降级任务则释放 `GlobalCpuCap`；
/// - `GlobalCpuCap` 失败时禁止启动或继续任何 CPU 推理，任务保持 `paused_tasks`。
pub(crate) struct ComputeRuntime {
    inner: Mutex<Inner>,
    inflight_cpu: Arc<(Mutex<usize>, Condvar)>,
}

impl Default for ComputeRuntime {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner::new(GlobalCpuCap::DEFAULT_PERCENT)),
            inflight_cpu: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }
}

impl ComputeRuntime {
    pub fn load_preference(pool: &ls_store::StorePool) -> Self {
        let cap = pool
            .with_read(|s| Ok(read_preferred_cap(s)))
            .unwrap_or(GlobalCpuCap::DEFAULT_PERCENT);
        Self {
            inner: Mutex::new(Inner::new(cap)),
            inflight_cpu: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    pub fn enter_inflight_cpu(&self) -> InflightCpuGuard {
        let (lock, _) = &*self.inflight_cpu;
        if let Ok(mut count) = lock.lock() {
            *count = count.saturating_add(1);
        }
        InflightCpuGuard(Arc::clone(&self.inflight_cpu))
    }

    pub fn wait_inflight_cpu_idle(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.inflight_cpu;
        let Ok(mut count) = lock.lock() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while *count > 0 {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, wait_res) = cv
                .wait_timeout(count, rem)
                .unwrap_or_else(|e| e.into_inner());
            count = guard;
            if wait_res.timed_out() && *count > 0 {
                return false;
            }
        }
        true
    }

    #[cfg(all(test, windows))]
    pub fn preferred_cap_percent(&self) -> u32 {
        self.inner
            .lock()
            .map(|g| g.preferred_cap_percent)
            .unwrap_or(GlobalCpuCap::DEFAULT_PERCENT)
    }

    pub fn mark_paused(
        &self,
        task_id: impl Into<String>,
        label: impl Into<String>,
        kind: impl Into<String>,
        reason: impl Into<String>,
        progress_note: Option<String>,
    ) {
        if let Ok(mut g) = self.inner.lock() {
            let task_id = task_id.into();
            g.paused_tasks.insert(
                task_id.clone(),
                PausedTask {
                    task_id,
                    label: label.into(),
                    kind: kind.into(),
                    reason: reason.into(),
                    paused_at: crate::util::iso_now(),
                    progress_note,
                },
            );
        }
    }

    pub fn clear_paused(&self, task_id: &str) {
        if let Ok(mut g) = self.inner.lock() {
            g.paused_tasks.remove(task_id);
        }
    }

    pub fn allow_cpu_for(&self, task_id: &str) -> bool {
        let Ok(g) = self.inner.lock() else {
            return false;
        };
        g.cap.is_active()
            && g.session
                .as_ref()
                .is_some_and(|s| s.granted_tasks.contains(task_id))
    }

    #[cfg(all(test, windows))]
    pub fn is_os_cap_active(&self) -> bool {
        self.inner.lock().is_ok_and(|g| g.cap.is_active())
    }

    /// 唯一设备准入判定：先检查当次已授权的受限 CPU 会话；否则拒绝静默 CPU 回退，并在 GPU 被禁用时记入 `paused_tasks`。
    pub fn resolve_device(
        &self,
        store: &ls_store::Store,
        task_id: &str,
        label: &str,
        kind: &str,
    ) -> Result<ExecDevice, String> {
        if self.allow_cpu_for(task_id) {
            return Ok(ExecDevice::CappedCpu);
        }
        if let Some(reason) = crate::detect::legacy_cpu_blocked(store) {
            self.mark_paused(task_id, label, kind, reason.clone(), None);
            return Err(reason);
        }
        if store.setting_get("infer.use_gpu").ok().flatten().as_deref() == Some("0") {
            let reason = "已设置禁用 GPU（infer.use_gpu=0）；未取得本次受限 CPU 确认前已暂停推理"
                .to_string();
            self.mark_paused(task_id, label, kind, reason.clone(), None);
            return Err(reason);
        }
        Ok(ExecDevice::Gpu)
    }

    pub fn approve_cpu(&self, task_ids: &[String], cap_percent: u32) -> Result<Value, String> {
        let cleaned: Vec<String> = task_ids
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if cleaned.is_empty() {
            return Err("至少选择一个已暂停任务以启用受限 CPU 兜底".into());
        }
        let mut g = self
            .inner
            .lock()
            .map_err(|_| "算力状态锁不可用，请重试".to_string())?;
        let applied = g.apply_os_cap(cap_percent)?;
        let now = crate::util::iso_now();
        let mut granted = g
            .session
            .take()
            .map(|s| s.granted_tasks)
            .unwrap_or_default();
        for id in &cleaned {
            granted.insert(id.clone());
            g.paused_tasks.remove(id);
        }
        g.preferred_cap_percent = applied;
        g.session = Some(CpuFallbackSession {
            granted_tasks: granted.clone(),
            cap_percent: applied,
            started_at: now,
        });
        let mut granted_list: Vec<String> = granted.into_iter().collect();
        granted_list.sort();
        Ok(json!({
            "active": true,
            "cap_percent": applied,
            "granted_tasks": granted_list,
        }))
    }

    pub fn update_cpu_cap(&self, cap_percent: u32) -> Result<u32, CapUpdateError> {
        let mut g = self.inner.lock().map_err(|_| CapUpdateError {
            detail: "算力状态锁不可用，请重试".to_string(),
            revoked_tasks: Vec::new(),
        })?;
        if !(GlobalCpuCap::MIN_PERCENT..=GlobalCpuCap::MAX_PERCENT).contains(&cap_percent) {
            return Err(CapUpdateError {
                detail: format!(
                    "全局 CPU 占用上限须在 {}% 至 {}% 之间",
                    GlobalCpuCap::MIN_PERCENT,
                    GlobalCpuCap::MAX_PERCENT
                ),
                revoked_tasks: Vec::new(),
            });
        }
        if g.session.is_some() {
            match g.apply_os_cap(cap_percent) {
                Ok(applied) => {
                    if let Some(session) = g.session.as_mut() {
                        session.cap_percent = applied;
                    }
                    g.preferred_cap_percent = applied;
                    return Ok(applied);
                }
                Err(err) => {
                    // LS-000：不提前 clear_os_cap()；在锁内原子摘除全部授权并返回受影响任务列表，
                    // 由调用方先停稳全部工作线程、子进程与在途 CPU 推理后再 finish_clear_cap_if_idle()。
                    let mut revoked_tasks = Vec::new();
                    if let Some(session) = g.session.take() {
                        for task_id in session.granted_tasks {
                            revoked_tasks.push(task_id.clone());
                            g.paused_tasks.insert(
                                task_id.clone(),
                                PausedTask {
                                    task_id,
                                    label: "受限 CPU 任务".into(),
                                    kind: "cpu_fallback".into(),
                                    reason: format!("全局 CPU 上限执行失败，已重新暂停: {err}"),
                                    paused_at: crate::util::iso_now(),
                                    progress_note: None,
                                },
                            );
                        }
                    }
                    revoked_tasks.sort();
                    return Err(CapUpdateError {
                        detail: err,
                        revoked_tasks,
                    });
                }
            }
        }
        g.preferred_cap_percent = cap_percent;
        Ok(cap_percent)
    }

    /// 第一阶段撤销（单任务）：立即摘除该任务的 CPU 授权以阻止继续运行，返回其此前是否持有 CPU 授权；
    /// 调用方须先停掉对应线程/子进程，再调用 `finish_clear_cap_if_idle()`。
    pub fn begin_revoke_task(&self, task_id: &str) -> bool {
        let Ok(mut g) = self.inner.lock() else {
            return false;
        };
        let mut had = false;
        if let Some(session) = g.session.as_mut() {
            had = session.granted_tasks.remove(task_id);
            if session.granted_tasks.is_empty() {
                g.session = None;
            }
        }
        had
    }

    /// 第一阶段撤销（全部任务）：摘除全部降级授权并清空暂停列表，返回须先停止的任务 ID；
    /// 须在停止并等待任务退出后再调用 `finish_clear_cap_if_idle()`。
    pub fn begin_revoke_all(&self) -> Vec<String> {
        let Ok(mut g) = self.inner.lock() else {
            return Vec::new();
        };
        let mut revoked: Vec<String> = g
            .session
            .take()
            .map(|s| s.granted_tasks.into_iter().collect())
            .unwrap_or_default();
        revoked.sort();
        g.paused_tasks.clear();
        revoked
    }

    /// 第二阶段撤销：仅当已无任何活跃 CPU 授权会话时，才解除操作系统级 CPU 硬上限。
    pub fn finish_clear_cap_if_idle(&self) {
        if let Ok(mut g) = self.inner.lock() {
            if g.session.is_none() {
                g.clear_os_cap();
            }
        }
    }

    pub fn paused_tasks(&self) -> Vec<PausedTask> {
        self.inner
            .lock()
            .map(|g| g.paused_tasks.values().cloned().collect())
            .unwrap_or_default()
    }

    pub fn attach_child(&self, child: &std::process::Child) -> bool {
        self.inner
            .lock()
            .map(|g| g.cap.attach_child(child))
            .unwrap_or(false)
    }

    pub fn attach_child_guard(&self, guard: &ls_ingest::child_guard::ChildGuard) -> bool {
        guard.raw_child().is_some_and(|c| self.attach_child(c))
    }

    pub fn platform_matrix() -> Value {
        json!([
            {
                "id": "windows_amd",
                "platform": "Windows · AMD GPU",
                "status": if cfg!(windows) { "verified" } else { "unverified" },
                "note": "AMD Radeon 880M 实机已完成 Vulkan 与 DirectML 定向验证；其他新型号按实测补充"
            },
            {
                "id": "windows_intel",
                "platform": "Windows · Intel GPU",
                "status": "unverified",
                "note": "未在 Intel 独显/核显实机验收，仅枚举硬件资格，不承诺自动最优"
            },
            {
                "id": "windows_nvidia",
                "platform": "Windows · NVIDIA GPU",
                "status": "unverified",
                "note": "未在 NVIDIA 实机验收，须独立验证驱动、推理接口与并发"
            },
            {
                "id": "macos_apple_silicon",
                "platform": "macOS · Apple Silicon M 系列",
                "status": "planned_unverified",
                "note": "已列入原生 arm64 计划但尚未在真实 M 系列机器验收，暂未标为已支持"
            }
        ])
    }

    pub fn status(&self, adapters: &[crate::gpu_enum::Adapter]) -> Value {
        let gpu_available = adapters.iter().any(|a| a.eligible);
        let Ok(mut g) = self.inner.lock() else {
            return json!({"gpu_available": gpu_available});
        };
        let measured_cpu_percent = if g.cap.is_active() {
            g.cap.measure_cpu_percent()
        } else {
            None
        };
        let paused: Vec<_> = g.paused_tasks.values().cloned().collect();
        let (active, cap_percent, started_at, mut granted_tasks) = match &g.session {
            Some(s) => (
                true,
                Some(s.cap_percent),
                Some(s.started_at.clone()),
                s.granted_tasks.iter().cloned().collect::<Vec<_>>(),
            ),
            None => (false, None, None, Vec::new()),
        };
        granted_tasks.sort();
        json!({
            "gpu_available": gpu_available,
            "platform_matrix": Self::platform_matrix(),
            "paused_tasks": paused,
            "cpu_fallback": {
                "active": active,
                "cap_enforced": g.cap.is_active(),
                "cap_percent": cap_percent,
                "preferred_cap_percent": g.preferred_cap_percent,
                "measured_cpu_percent": measured_cpu_percent,
                "started_at": started_at,
                "granted_tasks": granted_tasks,
                "min_percent": GlobalCpuCap::MIN_PERCENT,
                "max_percent": GlobalCpuCap::MAX_PERCENT,
                "ephemeral": true
            }
        })
    }

    #[cfg(test)]
    pub(crate) fn set_force_cap_error_for_test(&self, err: Option<&str>) {
        if let Ok(mut g) = self.inner.lock() {
            g.force_cap_error = err.map(String::from);
        }
    }
}

pub(crate) fn read_preferred_cap(store: &ls_store::Store) -> u32 {
    store
        .setting_get(CPU_CAP_KEY)
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(GlobalCpuCap::DEFAULT_PERCENT)
        .clamp(GlobalCpuCap::MIN_PERCENT, GlobalCpuCap::MAX_PERCENT)
}

pub(crate) fn save_preferred_cap(store: &ls_store::Store, percent: u32) -> rusqlite::Result<()> {
    store
        .setting_set(
            CPU_CAP_KEY,
            &percent
                .clamp(GlobalCpuCap::MIN_PERCENT, GlobalCpuCap::MAX_PERCENT)
                .to_string(),
        )
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::*;
    use crate::tests::helpers::{body_json, req, seed_schema, test_state_cfg_dir};
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use serde_json::json;
    use std::path::Path;
    use tower::ServiceExt;

    fn write_minimal_gguf(path: &Path, projector: bool) {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"GGUF");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(&1u64.to_le_bytes()); // tensor_count = 1
        if projector {
            bytes.extend_from_slice(&0u64.to_le_bytes()); // kv_count = 0
        } else {
            bytes.extend_from_slice(&1u64.to_le_bytes()); // kv_count = 1
            let key = b"general.file_type";
            bytes.extend_from_slice(&(key.len() as u64).to_le_bytes());
            bytes.extend_from_slice(key);
            bytes.extend_from_slice(&4u32.to_le_bytes()); // UINT32
            bytes.extend_from_slice(&7u32.to_le_bytes()); // Q8_0
        }
        std::fs::write(path, bytes).unwrap();
    }

    #[tokio::test]
    async fn rejects_bare_cpu_backend_and_preserves_setting() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("compute.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        for payload in [
            json!({"runtime": {"backend": "cpu"}}),
            json!({"runtime": {"ep": "cpu"}}),
        ] {
            let resp = req(&app, "PUT", "/api/detect/config", Some(payload)).await;
            assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        }

        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        assert_ne!(crate::detect::runtime_backend(&store), "cpu");
    }

    #[tokio::test]
    async fn local_vlm_gpu_layers_zero_returns_409_gpu_paused_without_consent() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("vlm.db");
        seed_schema(&db);
        let vlm_dir = dir.path().join("models").join("local-vlm");
        std::fs::create_dir_all(&vlm_dir).unwrap();
        write_minimal_gguf(&vlm_dir.join("qwen-vl.gguf"), false);
        write_minimal_gguf(&vlm_dir.join("mmproj-f16.gguf"), true);

        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st.clone());

        let resp = req(
            &app,
            "POST",
            "/api/detect/local-vlm/start",
            Some(json!({
                "model": "qwen-vl.gguf",
                "projector": "mmproj-f16.gguf",
                "gpu_layers": 0
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        let body = body_json(resp).await;
        assert_eq!(body["code"], "gpu_paused");
        assert_eq!(body["task_id"], "local_vlm");
        assert!(!st.compute.allow_cpu_for("local_vlm"));
        assert!(st
            .compute
            .paused_tasks()
            .iter()
            .any(|t| t.task_id == "local_vlm"));
    }

    #[tokio::test]
    async fn cpu_consent_fails_and_keeps_paused_when_os_cap_fails() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cap_fail.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        st.compute.mark_paused(
            "camera:1",
            "入口相机",
            "camera",
            "Vulkan/DML 初始化失败",
            None,
        );
        st.compute
            .set_force_cap_error_for_test(Some("simulated job object failure"));
        let app = crate::build_router(st.clone());

        let resp = req(
            &app,
            "POST",
            "/api/detect/runtime/cpu-consent",
            Some(json!({"task_ids": ["camera:1"], "cap_percent": 50})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(!st.compute.allow_cpu_for("camera:1"));
        assert!(st
            .compute
            .paused_tasks()
            .iter()
            .any(|t| t.task_id == "camera:1"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn cpu_consent_cap_update_failure_revokes_and_retry_or_restart_clears() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cap_life.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        st.compute
            .mark_paused("camera:1", "相机1", "camera", "无可用 GPU", None);
        st.compute
            .mark_paused("local_vlm", "本地离线多模态", "local_vlm", "显存不足", None);
        let app = crate::build_router(st.clone());

        // 1. Grant consent ONLY to camera:1
        let consent = req(
            &app,
            "POST",
            "/api/detect/runtime/cpu-consent",
            Some(json!({"task_ids": ["camera:1"], "cap_percent": 50})),
        )
        .await;
        assert_eq!(consent.status(), StatusCode::OK);
        let body = body_json(consent).await;
        assert_eq!(body["compute"]["cpu_fallback"]["active"], true);
        assert_eq!(body["compute"]["cpu_fallback"]["cap_enforced"], true);
        assert_eq!(body["compute"]["cpu_fallback"]["cap_percent"], 50);
        assert!(st.compute.allow_cpu_for("camera:1"));
        assert!(!st.compute.allow_cpu_for("local_vlm"));

        // 2. Adjust cap live to 35%
        let upd = req(
            &app,
            "PUT",
            "/api/detect/runtime/cpu-cap",
            Some(json!({"cap_percent": 35})),
        )
        .await;
        assert_eq!(upd.status(), StatusCode::OK);
        let upd_body = body_json(upd).await;
        assert_eq!(upd_body["cap_percent"], 35);
        assert_eq!(upd_body["compute"]["cpu_fallback"]["cap_percent"], 35);

        // 3. Simulated live cap failure immediately revokes consent & re-pauses
        st.compute
            .set_force_cap_error_for_test(Some("os cap rejected"));
        let fail_upd = req(
            &app,
            "PUT",
            "/api/detect/runtime/cpu-cap",
            Some(json!({"cap_percent": 40})),
        )
        .await;
        assert_eq!(fail_upd.status(), StatusCode::CONFLICT);
        assert!(!st.compute.allow_cpu_for("camera:1"));
        assert_eq!(
            st.compute.status(&[])["cpu_fallback"]["cap_enforced"],
            json!(false)
        );
        assert!(st
            .compute
            .paused_tasks()
            .iter()
            .any(|t| t.task_id == "camera:1"));

        // 4. Re-approve and clear via retry-gpu
        st.compute.set_force_cap_error_for_test(None);
        let re_consent = req(
            &app,
            "POST",
            "/api/detect/runtime/cpu-consent",
            Some(json!({"task_ids": ["camera:1"], "cap_percent": 35})),
        )
        .await;
        assert_eq!(re_consent.status(), StatusCode::OK);
        assert!(st.compute.allow_cpu_for("camera:1"));

        let retry = req(
            &app,
            "POST",
            "/api/detect/runtime/retry-gpu",
            Some(json!({})),
        )
        .await;
        assert_eq!(retry.status(), StatusCode::OK);
        let retry_body = body_json(retry).await;
        assert_eq!(retry_body["compute"]["cpu_fallback"]["active"], false);
        assert_eq!(retry_body["compute"]["cpu_fallback"]["cap_enforced"], false);
        assert_eq!(
            retry_body["compute"]["cpu_fallback"]["granted_tasks"],
            json!([])
        );

        // 5. Simulated process restart remembers preferred cap (35) but NEVER keeps consent active
        let restarted = ComputeRuntime::load_preference(&st.pool);
        assert_eq!(restarted.preferred_cap_percent(), 35);
        assert!(!restarted.allow_cpu_for("camera:1"));
        assert_eq!(
            restarted.status(&[])["cpu_fallback"]["active"],
            json!(false)
        );
    }

    #[tokio::test]
    async fn pipeline_order_validation_rejects_invalid_and_preserves_previous() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("pipe.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        // Save valid fixed-topology config (no open_vocab; single-source ppe.enabled + ppe.coat_confirm_enabled)
        let valid = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({
                "pipeline": {
                    "steps": [
                        {"id": "person_detect", "enabled": true},
                        {"id": "ppe_local", "enabled": true},
                        {"id": "coat_confirm", "enabled": false},
                        {"id": "vlm_review", "enabled": false}
                    ]
                }
            })),
        )
        .await;
        assert_eq!(valid.status(), StatusCode::OK);

        // Invalid: out-of-order steps rejected (fixed topological DAG)
        let bad_order = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({
                "pipeline": {
                    "steps": [
                        {"id": "ppe_local", "enabled": true},
                        {"id": "person_detect", "enabled": true},
                        {"id": "coat_confirm", "enabled": false},
                        {"id": "vlm_review", "enabled": false}
                    ]
                }
            })),
        )
        .await;
        assert_eq!(bad_order.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Invalid: retired/fake open_vocab rejected
        let bad_ov = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({
                "pipeline": {
                    "steps": [
                        {"id": "person_detect", "enabled": true},
                        {"id": "ppe_local", "enabled": true},
                        {"id": "open_vocab", "enabled": true},
                        {"id": "vlm_review", "enabled": false}
                    ]
                }
            })),
        )
        .await;
        assert_eq!(bad_ov.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Invalid: vlm_review enabled while mode is local
        let bad_vlm = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({
                "pipeline": {
                    "steps": [
                        {"id": "person_detect", "enabled": true},
                        {"id": "ppe_local", "enabled": true},
                        {"id": "coat_confirm", "enabled": false},
                        {"id": "vlm_review", "enabled": true}
                    ]
                }
            })),
        )
        .await;
        assert_eq!(bad_vlm.status(), StatusCode::UNPROCESSABLE_ENTITY);

        // Previous valid config remains intact
        let get = req(&app, "GET", "/api/detect/config", None).await;
        let cfg = body_json(get).await;
        assert_eq!(cfg["pipeline"]["steps"][0]["id"], "person_detect");
        assert_eq!(cfg["pipeline"]["steps"][1]["id"], "ppe_local");
        assert_eq!(cfg["pipeline"]["steps"][1]["enabled"], true);
        assert_eq!(cfg["pipeline"]["steps"][2]["id"], "coat_confirm");
        assert_eq!(cfg["pipeline"]["steps"][2]["enabled"], false);
        assert_eq!(cfg["pipeline"]["tracker_mode"], "bytetrack");
    }

    #[tokio::test]
    async fn invalid_ppe_onnx_upload_returns_422_and_preserves_existing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("upload.db");
        seed_schema(&db);
        let models_dir = dir.path().join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let existing_path = models_dir.join("ppe-custom.onnx");
        let sentinel = b"VALID_EXISTING_MODEL_SENTINEL";
        std::fs::write(&existing_path, sentinel).unwrap();
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store
            .setting_set("ppe_model", existing_path.to_str().unwrap())
            .unwrap();

        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        let boundary = "----LSBOUNDARY123";
        let mut mp = Vec::new();
        mp.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"bad.onnx\"\r\nContent-Type: application/octet-stream\r\n\r\n"
            )
            .as_bytes(),
        );
        mp.extend_from_slice(b"not-a-valid-onnx-protobuf-binary");
        mp.extend_from_slice(
            format!(
                "\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"classes\"\r\n\r\nperson\nno_coat\n\r\n--{boundary}--\r\n"
            )
            .as_bytes(),
        );
        let request = Request::builder()
            .method("POST")
            .uri("/api/models/ppe/upload")
            .header("host", "127.0.0.1")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(mp))
            .unwrap();
        let resp = app.oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);

        assert_eq!(std::fs::read(&existing_path).unwrap(), sentinel);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(
            store.setting_get("ppe_model").unwrap().as_deref(),
            existing_path.to_str()
        );
    }

    #[tokio::test]
    async fn all_inference_entrypoints_pause_without_consent_when_gpu_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls000_gates.db");
        seed_schema(&db);
        let models_dir = dir.path().join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let fake_person = models_dir.join("cand.onnx");
        std::fs::write(&fake_person, b"not-onnx").unwrap();
        let fake_ppe = models_dir.join("ppe-cand.onnx");
        std::fs::write(&fake_ppe, b"not-onnx").unwrap();

        let sem_dir = models_dir.join("semantic");
        std::fs::create_dir_all(&sem_dir).unwrap();
        for f in [
            "tokenizer.json",
            "text_model_quantized.onnx",
            "vision_model_quantized.onnx",
        ] {
            std::fs::write(sem_dir.join(f), b"stub").unwrap();
        }

        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.setting_set("runtime.ep", "cpu").unwrap();
        store
            .setting_set("ppe_model", fake_ppe.to_str().unwrap())
            .unwrap();
        store.setting_set("semantic.enabled", "1").unwrap();

        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st.clone());
        let r_face_cfg = req(
            &app,
            "PUT",
            "/api/face/config",
            Some(json!({"mode": "local"})),
        )
        .await;
        assert_eq!(r_face_cfg.status(), StatusCode::OK);

        // 1. PUT /api/models/active -> 409 gpu_paused (does NOT reach ONNX load)
        let r_active = req(
            &app,
            "PUT",
            "/api/models/active",
            Some(json!({"path": fake_person.to_string_lossy()})),
        )
        .await;
        assert_eq!(r_active.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(r_active).await["code"], "gpu_paused");

        // 2. POST /api/models/ppe/upload -> 409 gpu_paused
        let boundary = "----LS000UPLOAD";
        let mut mp = Vec::new();
        mp.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"cand.onnx\"\r\nContent-Type: application/octet-stream\r\n\r\nnot-onnx\r\n--{boundary}--\r\n"
            )
            .as_bytes(),
        );
        let r_upload = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/models/ppe/upload")
                    .header("host", "127.0.0.1")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(mp))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_upload.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(r_upload).await["code"], "gpu_paused");

        // 3. POST /api/models/ppe/benchmark -> 409 gpu_paused
        let r_bench = req(
            &app,
            "POST",
            "/api/models/ppe/benchmark",
            Some(json!({"candidate_path": fake_ppe.to_string_lossy()})),
        )
        .await;
        assert_eq!(r_bench.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(r_bench).await["code"], "gpu_paused");

        // 4. POST /api/face/recognize -> 409 gpu_paused
        let img = image::RgbImage::from_pixel(16, 16, image::Rgb([120, 120, 120]));
        let mut jpg = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(
                &mut std::io::Cursor::new(&mut jpg),
                image::ImageFormat::Jpeg,
            )
            .unwrap();
        let f_boundary = "----LS000FACE";
        let mut f_body = Vec::new();
        f_body.extend_from_slice(
            format!(
                "--{f_boundary}\r\nContent-Disposition: form-data; name=\"consent\"\r\n\r\ntrue\r\n--{f_boundary}\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"f.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n"
            )
            .as_bytes(),
        );
        f_body.extend_from_slice(&jpg);
        f_body.extend_from_slice(format!("\r\n--{f_boundary}--\r\n").as_bytes());
        let r_face = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/face/recognize")
                    .header("host", "127.0.0.1")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={f_boundary}"),
                    )
                    .body(Body::from(f_body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(r_face.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(r_face).await["code"], "gpu_paused");

        // 5. Semantic search text encoding -> SearchError::GpuPaused
        let s_read = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let sem_res = crate::semantic::search_events(
            &st,
            &s_read,
            &crate::semantic::ExploreQuery {
                q: Some("no coat".into()),
                similar_to: None,
                limit: Some(5),
            },
            None,
            None,
        );
        assert!(matches!(
            sem_res,
            Err(crate::semantic::SearchError::GpuPaused(_))
        ));

        // 6. Verify old `||` inversion bug on ppe_upload is fixed:
        //    once consented -> resolve_device MUST return ExecDevice::CappedCpu (use_gpu == false), not Gpu!
        #[cfg(windows)]
        {
            st.compute
                .approve_cpu(&["model_validate:ppe_upload".into()], 40)
                .unwrap();
            let dev = st
                .compute
                .resolve_device(
                    &s_read,
                    "model_validate:ppe_upload",
                    "PPE 上传校验",
                    "model_validate",
                )
                .unwrap();
            assert_eq!(dev, ExecDevice::CappedCpu);
            assert!(!dev.use_gpu());
        }
        #[cfg(not(windows))]
        {
            assert!(st
                .compute
                .approve_cpu(&["model_validate:ppe_upload".into()], 40)
                .is_err());
        }
    }

    #[cfg(windows)]
    #[test]
    fn two_phase_revoke_keeps_os_cap_until_finish_after_worker_stop() {
        let rt = ComputeRuntime::default();
        rt.mark_paused("camera:1", "相机1", "camera", "无可用 GPU", None);
        rt.mark_paused("local_vlm", "本地多模态", "local_vlm", "显存不足", None);
        rt.approve_cpu(&["camera:1".into(), "local_vlm".into()], 45)
            .unwrap();
        assert!(rt.is_os_cap_active());
        assert!(rt.allow_cpu_for("camera:1"));

        // Inject OS cap update failure -> revokes session & marks paused,
        // returning revoked_tasks atomically, while OS Job cap remains ACTIVE until
        // caller stops tasks & calls finish_clear_cap_if_idle().
        rt.set_force_cap_error_for_test(Some("simulated update fail"));
        let err = rt.update_cpu_cap(30).unwrap_err();
        assert_eq!(err.revoked_tasks, vec!["camera:1", "local_vlm"]);
        assert!(!rt.allow_cpu_for("camera:1"));
        assert!(
            rt.is_os_cap_active(),
            "OS cap must stay active while tasks are being stopped"
        );
        // Verify inflight CPU guard blocks wait_inflight_cpu_idle until dropped
        let guard = rt.enter_inflight_cpu();
        assert!(!rt.wait_inflight_cpu_idle(Duration::from_millis(20)));
        drop(guard);
        assert!(rt.wait_inflight_cpu_idle(Duration::from_millis(200)));
        rt.finish_clear_cap_if_idle();
        assert!(
            !rt.is_os_cap_active(),
            "OS cap cleared only after finish_clear_cap_if_idle"
        );

        // begin_revoke_all also keeps OS cap active until finish_clear_cap_if_idle
        rt.set_force_cap_error_for_test(None);
        rt.approve_cpu(&["camera:1".into()], 40).unwrap();
        let revoked = rt.begin_revoke_all();
        assert_eq!(revoked, vec!["camera:1".to_string()]);
        assert!(!rt.allow_cpu_for("camera:1"));
        assert!(rt.is_os_cap_active());
        rt.finish_clear_cap_if_idle();
        assert!(!rt.is_os_cap_active());
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn runtime_cpu_cap_failure_waits_for_inflight_cpu_before_clearing_os_cap() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("cap_inflight.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        st.compute.approve_cpu(&["semantic".into()], 45).unwrap();
        let guard = st.compute.enter_inflight_cpu();
        st.compute
            .set_force_cap_error_for_test(Some("simulated job fail"));
        let app = crate::build_router(st.clone());
        let st_check = st.clone();
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(120)).await;
            assert!(
                st_check.compute.is_os_cap_active(),
                "OS cap must remain active while inflight CPU task is running"
            );
            drop(guard);
        });
        let resp = req(
            &app,
            "PUT",
            "/api/detect/runtime/cpu-cap",
            Some(json!({"cap_percent": 30})),
        )
        .await;
        release.await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert!(
            !st.compute.is_os_cap_active(),
            "OS cap must clear only after inflight CPU task finishes"
        );
    }

    #[tokio::test]
    async fn ls002_ppe_upload_rejects_missing_required_labels_and_cleans_slot() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls002_labels.db");
        seed_schema(&db);
        let models_dir = dir.path().join("models");
        std::fs::create_dir_all(&models_dir).unwrap();
        let existing_path = models_dir.join("active-ppe.onnx");
        std::fs::write(&existing_path, b"ACTIVE_SENTINEL").unwrap();
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store
            .setting_set("ppe_model", existing_path.to_str().unwrap())
            .unwrap();
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        let boundary = "----LS002LABELS";
        let mut mp = Vec::new();
        mp.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"classes\"\r\n\r\nperson\ncar\n\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"ppe.onnx\"\r\nContent-Type: application/octet-stream\r\n\r\nFAKE_ONNX\r\n--{boundary}--\r\n"
            )
            .as_bytes(),
        );
        let resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/models/ppe/upload")
                    .header("host", "127.0.0.1")
                    .header(
                        "content-type",
                        format!("multipart/form-data; boundary={boundary}"),
                    )
                    .body(Body::from(mp))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let slots_dir = models_dir.join("slots");
        if slots_dir.is_dir() {
            assert_eq!(std::fs::read_dir(&slots_dir).unwrap().count(), 0);
        }
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(
            store.setting_get("ppe_model").unwrap().as_deref(),
            existing_path.to_str()
        );
    }

    #[tokio::test]
    async fn ls002_models_active_rejects_unc_and_outside_whitelist() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls002_whitelist.db");
        seed_schema(&db);
        let outside = dir.path().join("outside.onnx");
        std::fs::write(&outside, b"bad").unwrap();
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.setting_set("model.active", "keep-prev.onnx").unwrap();
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        let r_unc = req(
            &app,
            "PUT",
            "/api/models/active",
            Some(json!({"path": "\\\\evil\\share\\m.onnx"})),
        )
        .await;
        assert_eq!(r_unc.status(), StatusCode::FORBIDDEN);

        let r_out = req(
            &app,
            "PUT",
            "/api/models/active",
            Some(json!({"path": outside.to_string_lossy()})),
        )
        .await;
        assert_eq!(r_out.status(), StatusCode::FORBIDDEN);

        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(
            store.setting_get("model.active").unwrap().as_deref(),
            Some("keep-prev.onnx")
        );
    }

    #[tokio::test]
    async fn ls002_ppe_config_rejects_invalid_output_format_without_mutating_db() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls002_fmt.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.setting_set("ppe.output_format", "auto").unwrap();
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let app = crate::build_router(st);

        let resp = req(
            &app,
            "PUT",
            "/api/models/ppe/config",
            Some(json!({"output_format": "bogus_format"})),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        assert_eq!(
            store.setting_get("ppe.output_format").unwrap().as_deref(),
            Some("auto")
        );
    }

    #[test]
    fn directml_and_vulkan_ort_load_errors_are_not_misclassified_as_model_contract_errors() {
        // DirectML / Vulkan GPU 初始化失败（含 ORT/onnxruntime 包装前缀）绝不能误判为模型格式/契约错误
        assert!(!super::is_model_format_or_contract_error(
            "ORT 加载模型失败: onnxruntime DmlExecutionProvider failed to initialize adapter 0"
        ));
        assert!(!super::is_model_format_or_contract_error(
            "Vulkan 初始化失败: 找不到可用物理设备；ORT 加载模型失败: failed to register DmlExecutionProvider"
        ));
        assert!(!super::is_model_format_or_contract_error(
            "ORT 加载模型失败: DirectML device lost on models/yolo11n.onnx"
        ));

        // 真实的文件缺失、损坏 protobuf 与契约错误必须命中 true
        assert!(super::is_model_format_or_contract_error(
            "读取模型失败: 系统找不到指定的文件。 (os error 2)"
        ));
        assert!(super::is_model_format_or_contract_error(
            "ORT 加载模型失败: Protobuf parsing failed"
        ));
        assert!(super::is_model_format_or_contract_error(
            "ORT 加载模型失败: INVALID_GRAPH: Unsupported model IR version"
        ));
        assert!(super::is_model_format_or_contract_error(
            "模型输出形状不符合预期，请检查输出格式"
        ));
        assert!(super::is_model_format_or_contract_error(
            "PPE 模型缺少必需标签（classes.txt）"
        ));
    }
}
