//! RA1（ADR-0011）：进程内分析 worker 的事件落地层（RA1.2 首切）。
//!
//! 事件契约 1:1 对齐 Python `sidecar_events.py` 桥：
//! - 去重窗口 4096（evidence_key|behavior|track_id，流重连重放保护）；
//! - 截图 `ev_{cid}_{ts}_{seq}.jpg` 落 data/snapshots，绝对路径入 DB（与桥同口径，
//!   serve_event_media 的 `data_dir.join` 对绝对路径整体替换，两种都可播）；
//! - `add_event` → `event_json` 广播到 `events_tx`（WS；无订阅者时静默丢弃）；
//! - 事件触发录像：原编码有界缓存，无法使用时回退到事件帧序列，保存后回填录像。
//!
//! 告警首发由数据库投递队列交给 `ls-jobs`，MQTT 继续使用即时事件总线。

use axum::body::Bytes;
use ls_store::AlertDispatchKind;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::handlers::events::event_json;

mod cascade;
mod episodes;
mod fall;
mod lab;
mod provenance;
mod recording;
mod tamper;
mod visual_scan;
use crate::performance::{FrameTiming, PerformanceWindow};
use crate::state::Shared;
use cascade::{
    finish_cascade_events, group_events, keep_geometry_local, submit_cascade_review, CascadeReview,
};
use recording::{spawn_finalize, spawn_finalize_at};

/// 事件去重窗口容量（Python sidecar_events.SEEEN_MAX 同值）。
const DEDUP_MAX: usize = 4096;

static SNAP_SEQ: AtomicU64 = AtomicU64::new(0);
static PREVIEW_SEQ: AtomicU64 = AtomicU64::new(0);

/// worker 文件系统布局（data_dir 相对约定；测试可注入隔离目录）。
#[derive(Debug, Clone)]
pub struct SinkPaths {
    pub snapshots: PathBuf,
    pub videos: PathBuf,
}

impl SinkPaths {
    pub fn from_data_dir(root: &str) -> Self {
        let root = PathBuf::from(root);
        Self {
            snapshots: root.join("snapshots"),
            videos: root.join("videos"),
        }
    }
}

struct Dedup {
    seen: HashSet<String>,
    order: VecDeque<String>,
}

/// RA1.2 事件落地（同步接口——管线运行在 spawn_blocking 线程，与 Python 桥的
/// 线程模型一致；SQLite 每次调用独立 open，与 handlers 同模式）。
pub struct EventSink {
    st: Shared,
    paths: SinkPaths,
    dedup: Mutex<Dedup>,
    legacy_review: bool,
    provenance: Mutex<Option<(String, String)>>,
}

struct SavedSnapshot {
    path: String,
    sha256: String,
}

fn detection_overlay(
    width: u32,
    height: u32,
    bbox: Option<[f32; 4]>,
    zone: Option<&ls_analyzer::pipeline::ZoneSpec>,
    visual: Option<serde_json::Value>,
) -> Option<String> {
    (bbox.is_some() || zone.is_some()).then(|| {
        serde_json::json!({
            "width": width, "height": height, "box": bbox, "zone": zone.map(|zone| &zone.points),
            "zone_policy": zone.map(|zone| serde_json::json!({
                "id": zone.id, "name": zone.name, "spatial": zone.spatial,
            })),
            "visual": visual,
        })
        .to_string()
    })
}

impl EventSink {
    pub fn new(st: Shared) -> Self {
        Self {
            paths: SinkPaths::from_data_dir(&st.data_dir),
            st,
            legacy_review: true,
            provenance: Mutex::default(),
            dedup: Mutex::new(Dedup {
                seen: HashSet::new(),
                order: VecDeque::new(),
            }),
        }
    }

    fn use_cascade(mut self, cascade: bool) -> Self {
        self.legacy_review = !cascade;
        self
    }

    #[cfg(test)]
    fn with_paths(st: Shared, paths: SinkPaths) -> Self {
        Self {
            st,
            paths,
            legacy_review: true,
            provenance: Mutex::default(),
            dedup: Mutex::new(Dedup {
                seen: HashSet::new(),
                order: VecDeque::new(),
            }),
        }
    }

    fn dedup_key(cand: &ls_analyzer::pipeline::Candidate) -> String {
        format!("{}|{}|{}", cand.evidence_key, cand.behavior, cand.track_id)
    }

    /// D1 = A：全链路统一直存单次编码 JPEG（彻底消灭 JPEG -> 解码 -> 无损 WebP 5~10x 膨胀与二次转码）。
    fn save_snapshot(&self, camera: i64, ts: &str, jpeg: &[u8]) -> Result<SavedSnapshot, String> {
        use sha2::{Digest, Sha256};
        if jpeg.is_empty() {
            return Err("事件截图为空".into());
        }
        let seq = SNAP_SEQ.fetch_add(1, Ordering::Relaxed);
        let name = format!(
            "ev_{camera}_{}_{}{:04}.jpg",
            ts.replace([':', '-', '.'], ""),
            std::process::id(),
            seq
        );
        let path = self.paths.snapshots.join(name);
        crate::storage::write_evidence_jpeg(&self.st, &path, jpeg)
            .map_err(|reason| format!("截图未保存: {reason}"))?;
        Ok(SavedSnapshot {
            path: path.to_string_lossy().into_owned(),
            sha256: format!("{:x}", Sha256::digest(jpeg)),
        })
    }

    /// 候选 → 截图 → 入库 → WS 广播。返回 `Ok(Some(eid))`=已落地（供 finalize
    /// 关联），`Ok(None)`=去重命中（Python 桥静默丢弃同口径）。
    pub fn record(
        &self,
        cand: &ls_analyzer::pipeline::Candidate,
        snapshot_jpeg: Option<&[u8]>,
    ) -> Result<Option<i64>, String> {
        self.record_ext(cand, snapshot_jpeg, true)
    }

    /// 普通检查和恢复日志可以只入库。需要等待 VLM 的规则事件由 `record_located` 登记。
    pub fn record_ext(
        &self,
        cand: &ls_analyzer::pipeline::Candidate,
        snapshot_jpeg: Option<&[u8]>,
        dispatch: bool,
    ) -> Result<Option<i64>, String> {
        self.record_located(
            cand,
            snapshot_jpeg,
            dispatch.then_some(AlertDispatchKind::Initial),
            None,
            None,
            None,
        )
    }

    fn record_located(
        &self,
        cand: &ls_analyzer::pipeline::Candidate,
        snapshot_jpeg: Option<&[u8]>,
        dispatch: Option<AlertDispatchKind>,
        bbox: Option<[f32; 4]>,
        overlay: Option<&str>,
        episode_id: Option<i64>,
    ) -> Result<Option<i64>, String> {
        let st = &self.st;
        let store = ls_store::Store::open(&st.db_path).map_err(|e| e.to_string())?;
        let key = Self::dedup_key(cand);
        {
            let mut d = self.dedup.lock().map_err(|_| "dedup poison")?;
            if d.seen.contains(&key) {
                return Ok(None);
            }
            d.seen.insert(key.clone());
            d.order.push_back(key.clone());
            if d.order.len() > DEDUP_MAX {
                if let Some(old) = d.order.pop_front() {
                    d.seen.remove(&old);
                }
            }
        }
        let snapshot = snapshot_jpeg.and_then(|jpeg| {
            self.save_snapshot(cand.camera_id, &cand.ts_iso, jpeg)
                .map_err(|error| {
                    crate::logger::warn(&format!("[ls-worker] cam-{} {error}", cand.camera_id));
                })
                .ok()
        });
        let path = snapshot.as_ref().map(|image| image.path.as_str());
        let ev = ls_store::NewEvent {
            camera_id: cand.camera_id,
            type_: &cand.behavior,
            level: cand.level,
            track_id: cand.track_id,
            detail: &cand.detail,
            snapshot: path,
            ts: &cand.ts_iso,
        };
        let evidence = ls_store::EventEvidence {
            bbox: bbox
                .filter(|_| snapshot.is_some() && crate::spatial::spatial_rule(&cand.behavior)),
            detections_json: overlay.filter(|_| snapshot.is_some()),
            snapshot_sha256: snapshot.as_ref().map(|image| image.sha256.as_str()),
            episode_id,
        };
        let provenance = self.provenance.lock().ok().and_then(|value| value.clone());
        let eid = store
            .add_event_with_outbox(
                &ev,
                evidence,
                provenance
                    .as_ref()
                    .map(|(hash, settings)| (hash.as_str(), settings.as_str())),
                dispatch,
            )
            .map_err(|error| {
                if let Some(path) = path {
                    let _ = std::fs::remove_file(path);
                }
                if let Ok(mut dedup) = self.dedup.lock() {
                    dedup.seen.remove(&key);
                    dedup.order.retain(|reserved| reserved != &key);
                }
                error.to_string()
            })?;
        // WS 广播：行口径与 /api/events 完全一致（绝对路径不外泄）
        // 只出 has_snapshot/has_video 布尔，与 Python 桥 pop(snapshot/video) 等价）
        if let Ok(Some(row)) = store.event_by_id(eid) {
            let _ = st.events_tx.send(event_json(&row).to_string());
        }
        if dispatch == Some(AlertDispatchKind::Initial) {
            self.publish_committed_mqtt(&store, eid, cand, snapshot.is_some());
        }
        Ok(Some(eid))
    }

    // 渠道通知由 Jobs 消费已提交的 outbox。MQTT 保留原有即时总线语义。
    pub(crate) fn publish_committed_mqtt(
        &self,
        store: &ls_store::Store,
        eid: i64,
        cand: &ls_analyzer::pipeline::Candidate,
        has_snapshot: bool,
    ) {
        // RA2-S2：MQTT 总线发布（独立于静默/渠道过滤——Python alerts.dispatch
        // 入口同位；连接失败不阻塞事件链）。zones 契约数组：候选不带区域名，空数组。
        if let Some(bus) = &self.st.mqtt {
            let cam_name = store
                .camera(cand.camera_id)
                .ok()
                .flatten()
                .map(|camera| camera.name);
            let api_base = std::env::var("LS_MQTT_API_BASE").unwrap_or_else(|_| {
                format!(
                    "http://127.0.0.1:{}",
                    std::env::var("LS_PORT").unwrap_or_else(|_| "8000".into())
                )
            });
            let fields = ls_dispatch::mqtt::EventFields {
                id: eid,
                ts: &cand.ts_iso,
                camera_id: cand.camera_id,
                camera_name: cam_name.as_deref(),
                type_: &cand.behavior,
                level: cand.level,
                track_id: cand.track_id,
                detail: &cand.detail,
                zones: &[],
                has_snapshot,
                api_base: &api_base,
            };
            let _ = bus.publish_event(&fields);
        }
    }
}

fn review_dispatch(dispatch_now: bool) -> AlertDispatchKind {
    if dispatch_now {
        AlertDispatchKind::Initial
    } else {
        AlertDispatchKind::AwaitReview
    }
}

// ---------------------------------------------------------------------------
// RA1.2：worker 生命周期（start/stop_camera 真实现，摘 503）
//
// 行为契约对齐 Python CameraWorker/CameraManager：
// - ffmpeg 取流失败/断流 → 退避重连（序列 1/5/30/60s，存活 >5s 重置计数），
//   超过 max_restarts → cameras.status='error'（given_up）并退出线程；
// - 文件非循环源播完 → status='stopped' 自然退出；
// - 帧循环内：先喂证据环（与 Python `_feed_recordings` 先于 `_analyze` 同序）、
//   检测 → 管线 → 候选经 EventSink 落地 + 存证收尾线程回填 video。
// 与 Python 的已知粒度差异（RA1.2 接受，台账记录）：Python 是「worker 线程
// 退出 + Manager 外层重启」两级，Rust 侧合并为单线程内重启策略（外部可观测
// 行为一致：反复失败 → 退避 → 最终 error）。
// ---------------------------------------------------------------------------

/// Python CameraManager 重启退避序列（秒）。
const RESTART_BACKOFFS: [u64; 4] = [1, 5, 30, 60];
/// 连续收到画面达到该时间后结束断流事件，并重置重连计数。
const RESTART_ALIVE_RESET_S: u64 = 5;
const OUTAGE_DEBOUNCE: Duration = Duration::from_secs(5);
const COMPLIANCE_SAMPLE_INTERVAL: Duration = Duration::from_secs(10);
/// 默认重启上限（Python Manager.MAX_RESTARTS 同量级）。
const DEFAULT_MAX_RESTARTS: u32 = 4;

/// 每路 worker 句柄（注册表持有；stop/ffmpeg 供 stop 路径强杀）。
pub struct WorkerHandle {
    pub stop: Arc<AtomicBool>,
    pub ffmpeg: ls_ingest::ChildSlot,
    /// 最新抽帧 JPEG（camera_snapshot 用；evidence stride 命中时更新）
    pub latest_jpeg: Mutex<Option<Snapshot>>,
    /// RA1.3：folder worker 立即扫描唤醒（POST /folders/{cid}/scan）
    pub wake: Arc<AtomicBool>,
    /// LS-050：Motion Gate 统计（跳过帧数 / 总帧数），供 /api/system 读取
    pub motion_skipped: Arc<AtomicU64>,
    pub motion_total: Arc<AtomicU64>,
    pub(crate) performance: Mutex<PerformanceWindow>,
    ppe_loaded: OnceLock<bool>,
    person_device: OnceLock<ls_infer::yolo::InferenceDevice>,
    ppe_device: OnceLock<ls_infer::yolo::InferenceDevice>,
    tracker_active: OnceLock<&'static str>,
    pub(crate) applied_policy_revision: AtomicU64,
    image_health: std::sync::atomic::AtomicU8,
    exit_state: (Mutex<bool>, std::sync::Condvar),
}

impl WorkerHandle {
    fn mark_exited(&self) {
        if let Ok(mut done) = self.exit_state.0.lock() {
            *done = true;
            self.exit_state.1.notify_all();
        }
    }

    pub(crate) fn wait_exited(&self, timeout: Duration) -> bool {
        let Ok(mut done) = self.exit_state.0.lock() else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        while !*done {
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return false;
            };
            let (guard, wait_res) = self
                .exit_state
                .1
                .wait_timeout(done, rem)
                .unwrap_or_else(|e| e.into_inner());
            done = guard;
            if wait_res.timed_out() && !*done {
                return false;
            }
        }
        true
    }
}

struct WorkerExitGuard(Arc<WorkerHandle>);

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        self.0.mark_exited();
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub jpeg: axum::body::Bytes,
    pub captured_at_ms: u128,
    pub sequence: u64,
}

/// 全局 worker 注册表（AppState.workers）。
#[derive(Default)]
pub struct Workers {
    map: Mutex<HashMap<i64, Arc<WorkerHandle>>>,
    worker_slots: OnceLock<Arc<tokio::sync::Semaphore>>,
    pub(crate) policy_revision: AtomicU64,
    review_windows: cascade::ReviewWindows,
    recording_memory: ls_ingest::recording::BufferBudget,
    recording_slots: OnceLock<Arc<tokio::sync::Semaphore>>,
}

static NEXT_REVIEW_SOURCE: AtomicU64 = AtomicU64::new(1);
const MAX_ANALYSIS_WORKERS: usize = 32;
pub(crate) const ANALYSIS_CAPACITY_REACHED: &str =
    "检测并发已满（32 路，正在停止的任务也占用名额），稍后再启动";

impl Workers {
    pub(crate) fn is_idle(&self) -> bool {
        self.map.lock().is_ok_and(|map| {
            map.is_empty()
                && self
                    .worker_slots
                    .get()
                    .is_none_or(|slots| slots.available_permits() == MAX_ANALYSIS_WORKERS)
        })
    }

    pub(crate) fn image_health(&self, camera: i64) -> Option<&'static str> {
        let handle = self.get(camera)?;
        Some(tamper::ImageHealth::label(
            handle.image_health.load(Ordering::Relaxed),
        ))
    }

    pub(crate) fn notify_policy_changed(&self) -> u64 {
        let revision = self.policy_revision.fetch_add(1, Ordering::AcqRel) + 1;
        if let Ok(map) = self.map.lock() {
            for worker in map.values() {
                worker.wake.store(true, Ordering::Release);
            }
        }
        revision
    }

    pub(crate) fn ppe_runtime_counts(&self) -> (usize, usize) {
        self.map.lock().map_or((0, 0), |map| {
            map.values()
                .filter_map(|worker| worker.ppe_loaded.get())
                .fold((0, 0), |(loaded, failed), ready| {
                    (loaded + usize::from(*ready), failed + usize::from(!ready))
                })
        })
    }

    pub(crate) fn inference_devices(&self) -> Vec<serde_json::Value> {
        let adapters = crate::gpu_enum::adapters();
        let dml_device_name = crate::gpu_enum::directml_adapter_name(
            &adapters,
            ls_infer::ort_session::directml_adapter(),
        );
        let Ok(map) = self.map.lock() else {
            return Vec::new();
        };
        let mut workers: Vec<_> = map.iter().collect();
        workers.sort_unstable_by_key(|(id, _)| **id);
        let role_detail = |dev: Option<&ls_infer::yolo::InferenceDevice>| {
            dev.map(|d| {
                let lbl = d.label();
                let (interface, format, device) = if lbl.contains("Vulkan") {
                    ("Vulkan", "ncnn", lbl.to_string())
                } else if lbl.contains("DirectML") {
                    (
                        "DirectML",
                        "ONNX",
                        dml_device_name.clone().unwrap_or_else(|| lbl.to_string()),
                    )
                } else {
                    ("CPU", "ONNX", lbl.to_string())
                };
                serde_json::json!({
                    "label": lbl,
                    "interface": interface,
                    "format": format,
                    "device": device,
                })
            })
        };
        workers
            .into_iter()
            .map(|(id, worker)| {
                let p_dev = worker.person_device.get();
                let ppe_dev = worker.ppe_device.get();
                serde_json::json!({
                    "camera_id": id,
                    "person": p_dev.map(ls_infer::yolo::InferenceDevice::label),
                    "ppe": ppe_dev.map(ls_infer::yolo::InferenceDevice::label),
                    "person_detail": role_detail(p_dev),
                    "ppe_detail": role_detail(ppe_dev),
                    "tracker": worker.tracker_active.get().copied(),
                })
            })
            .collect()
    }

    pub fn get(&self, cid: i64) -> Option<Arc<WorkerHandle>> {
        self.map.lock().ok()?.get(&cid).cloned()
    }

    /// LS-050：所有运行中相机的 Motion Gate 汇总统计（总帧/跳过帧）。
    pub fn motion_stats(&self) -> (u64, u64) {
        let Ok(map) = self.map.lock() else {
            return (0, 0);
        };
        map.values().fold((0u64, 0u64), |(t, s), h| {
            (
                t + h.motion_total.load(Ordering::Relaxed),
                s + h.motion_skipped.load(Ordering::Relaxed),
            )
        })
    }

    pub(crate) fn performance_summary(&self) -> Vec<serde_json::Value> {
        let Ok(map) = self.map.lock() else {
            return Vec::new();
        };
        let mut entries: Vec<_> = map
            .iter()
            .map(|(&id, handle)| (id, Arc::clone(handle)))
            .collect();
        drop(map);
        entries.sort_unstable_by_key(|(id, _)| *id);
        entries
            .into_iter()
            .filter_map(|(id, handle)| {
                let samples = handle.performance.lock().ok()?.clone();
                if samples.frames() == 0 {
                    return None;
                }
                let mut summary = samples.summary();
                summary["camera_id"] = serde_json::json!(id);
                Some(summary)
            })
            .collect()
    }

    /// LS-012：汇总运行中相机的持续慢推理显式健康告警（仅观测告警，绝不静默切换 CPU）。
    pub(crate) fn slow_inference_status(&self) -> serde_json::Value {
        let threshold_ms = crate::performance::slow_inference_threshold_ms();
        let entries: Vec<_> = match self.map.lock() {
            Ok(map) => map
                .iter()
                .map(|(&id, handle)| (id, Arc::clone(handle)))
                .collect(),
            Err(_) => Vec::new(),
        };
        let mut affected = Vec::new();
        for (id, handle) in entries {
            if let Ok(perf) = handle.performance.lock() {
                if let Some(mut health) = perf.slow_health(threshold_ms) {
                    health["camera_id"] = serde_json::json!(id);
                    affected.push(health);
                }
            }
        }
        affected.sort_unstable_by_key(|item| item["camera_id"].as_i64().unwrap_or(0));
        let active = !affected.is_empty();
        let message = if active {
            format!(
                "{} 路来源持续单帧推理超过 {:.0}ms（仅显式健康告警，不会自动切换 CPU；请检查显卡负载或导出诊断包）",
                affected.len(),
                threshold_ms
            )
        } else {
            String::new()
        };
        serde_json::json!({
            "active": active,
            "threshold_ms": threshold_ms,
            "consecutive_frames": crate::performance::SLOW_INFERENCE_CONSECUTIVE_THRESHOLD,
            "affected_cameras": affected,
            "message": message,
        })
    }

    fn insert(
        &self,
        cid: i64,
        handle: Arc<WorkerHandle>,
    ) -> Result<tokio::sync::OwnedSemaphorePermit, &'static str> {
        let mut map = self.map.lock().map_err(|_| "检测任务注册表不可用")?;
        let std::collections::hash_map::Entry::Vacant(entry) = map.entry(cid) else {
            return Err("已在运行");
        };
        let permit = Arc::clone(
            self.worker_slots
                .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_ANALYSIS_WORKERS))),
        )
        .try_acquire_owned()
        .map_err(|_| ANALYSIS_CAPACITY_REACHED)?;
        entry.insert(handle);
        Ok(permit)
    }

    fn with_current<T>(
        &self,
        cid: i64,
        handle: &Arc<WorkerHandle>,
        action: impl FnOnce() -> T,
    ) -> Option<T> {
        let map = self.map.lock().ok()?;
        Arc::ptr_eq(map.get(&cid)?, handle).then(action)
    }

    fn remove_and_stop(
        &self,
        store: Option<&ls_store::Store>,
        cid: i64,
        expected: Option<&Arc<WorkerHandle>>,
        status: &str,
    ) -> Option<Arc<WorkerHandle>> {
        let mut map = self.map.lock().ok()?;
        let handle = map.get(&cid)?;
        if expected.is_some_and(|expected| !Arc::ptr_eq(handle, expected)) {
            return None;
        }
        handle.stop.store(true, Ordering::SeqCst);
        if let Some(store) = store {
            let _ = store.set_camera_status(cid, status);
        }
        let h = map.remove(&cid)?;
        drop(map);
        ls_ingest::Ingest::kill_slot(&h.ffmpeg);
        Some(h)
    }
}

/// 单路 worker 配置（RA1.2：从 DB 组装，不再读进程 env——make_detector 已参数化）。
pub struct WorkerConfig {
    pub camera_id: i64,
    pub spec: ls_analyzer::pipeline::CameraSpec,
    policy: CameraPolicy,
    /// cameras.analyzer 列原值（python/rust/vlm）——RA5 模型模块化：
    /// "vlm" = 该路强制走外部联网模型判定
    pub analyzer: String,
    pub detector: ls_analyzer::detector::DetectorConfig,
    cv_backend: String,
    vulkan_adapter: ls_infer::yolo::VulkanAdapter,
    /// RA2-S1：PPE 级联配置（None = 未配置模型/关闭 → 仅人员检测）
    pub ppe: Option<ls_analyzer::ppe::PpeConfig>,
    pub ppe_config_error: Option<String>,
    pub evidence_fps: f64,
    pub max_restarts: u32,
    pub analysis_source: String,
    pub analysis_shared: bool,
}

fn env_f64(key: &str, default: f64) -> f64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .filter(|v: &f64| *v > 0.0)
        .unwrap_or(default)
}

/// zones.polygon JSON（`[[x,y],…]`）→ 顶点；解析失败/点数 <3 返回 None（管线同滤）。
fn parse_polygon(polygon_json: &str) -> Option<Vec<(i64, i64)>> {
    let raw: Vec<Vec<i64>> = serde_json::from_str(polygon_json).ok()?;
    Some(
        raw.into_iter()
            .filter_map(|p| p.first().zip(p.get(1)).map(|(x, y)| (*x, *y)))
            .collect(),
    )
}

#[derive(Clone)]
pub(crate) struct CameraPolicy {
    zones: Vec<ls_analyzer::pipeline::ZoneSpec>,
    pub(crate) rules: Vec<ls_analyzer::pipeline::RuleSpec>,
    pub(crate) calendar: HashMap<String, String>,
    spatial: crate::spatial::SpatialPolicy,
    rule_grace: HashMap<i64, ls_analyzer::episode::GraceWindow>,
    lab: ls_core::lab::LabRules,
}

pub(crate) fn read_camera_policy(s: &ls_store::Store, cid: i64) -> Result<CameraPolicy, String> {
    let tx = s
        .conn()
        .unchecked_transaction()
        .map_err(|error| error.to_string())?;
    let zones = s
        .zones_spatial(Some(cid))
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter_map(|zone| {
            parse_polygon(&zone.polygon).map(|points| ls_analyzer::pipeline::ZoneSpec {
                id: zone.id,
                camera_id: cid,
                name: zone.name,
                points,
                spatial: zone.spatial,
            })
        })
        .filter(|z| z.points.len() >= 3)
        .collect();
    let mut rules: Vec<_> = s
        .rules_all()
        .map_err(|e| e.to_string())?
        .into_iter()
        .filter(|r| r.1 == cid && r.9 != 0)
        .map(|r| ls_analyzer::pipeline::RuleSpec {
            id: r.0,
            camera_id: r.1,
            zone_id: r.2.unwrap_or(0),
            behavior: r.3,
            level: r.4,
            cooldown_s: r.5,
            time_start: r.6.unwrap_or_default(),
            time_end: r.7.unwrap_or_default(),
            // RA1.1 起 rules_all 携带 days_of_week（CSV "1,2,3,4,5,6,7"）；
            // RuleSpec.weekdays 口径 = "1-5" 或 "1,2,3"，空=全部；
            // RA4.2 起 holiday_only 随行读出（节假日限定规则生效）
            weekdays: r.10.unwrap_or_default(),
            threshold: r.8,
            enabled: r.9 != 0,
            holiday_only: r.11,
        })
        .collect();
    let lab = s.lab_rules(cid).map_err(|error| error.to_string())?;
    rules.extend(
        lab.ppe_policies
            .iter()
            .map(|policy| ls_analyzer::pipeline::RuleSpec {
                id: policy.zone_id.map_or(i64::MIN, |zone| -zone),
                camera_id: cid,
                zone_id: policy.zone_id.unwrap_or_default(),
                behavior: "ppe_policy".into(),
                level: 2,
                cooldown_s: 0,
                time_start: String::new(),
                time_end: String::new(),
                weekdays: String::new(),
                threshold: 0,
                enabled: true,
                holiday_only: false,
            }),
    );
    let calendar = s
        .calendar_exceptions()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|c| (c.date, c.mode))
        .collect();
    let spatial = crate::spatial::SpatialPolicy::read(s, cid).map_err(|error| error.to_string())?;
    let rule_grace = s
        .camera_rule_grace(cid)
        .map_err(|error| error.to_string())?
        .into_iter()
        .map(|(id, seconds, ratio)| {
            (
                id,
                ls_analyzer::episode::GraceWindow {
                    seconds,
                    warning_percent: (ratio.clamp(0.01, 0.99) * 100.0).round() as u8,
                },
            )
        })
        .collect();
    tx.commit().map_err(|error| error.to_string())?;
    Ok(CameraPolicy {
        zones,
        rules,
        calendar,
        spatial,
        rule_grace,
        lab,
    })
}

fn changed_camera_policy(
    st: &Shared,
    store: &ls_store::Store,
    cid: i64,
    handle: &WorkerHandle,
) -> Option<(u64, CameraPolicy)> {
    let revision = st.workers.policy_revision.load(Ordering::Acquire);
    if handle.applied_policy_revision.load(Ordering::Relaxed) == revision {
        return None;
    }
    read_camera_policy(store, cid)
        .ok()
        .map(|policy| (revision, policy))
}

impl WorkerConfig {
    fn vulkan_cv(&self, data_dir: &str) -> Option<ls_infer::yolo::VulkanCv> {
        crate::detect::vulkan_requested(&self.cv_backend).then(|| ls_infer::yolo::VulkanCv {
            install_root: crate::deploy::default_install_root(),
            cache: Path::new(data_dir).join("runtime-cache/vulkan"),
            adapter: self.vulkan_adapter,
        })
    }

    /// 从 DB 组装（cameras/zones/rules/calendar）。全局量（analysis_fps/
    /// file_loop/evidence_fps）与 Python 侧同源：进程 env（LS_ANALYSIS_FPS 等，
    /// 默认 5.0/False/10.0）——DB app_settings 只承载 alert.*（渠道），口径一致。
    pub fn from_db(s: &ls_store::Store, cid: i64) -> Result<Option<WorkerConfig>, String> {
        let Some(c) = s.camera(cid).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let afps = env_f64("LS_ANALYSIS_FPS", 5.0) as f32;
        let file_loop = std::env::var("LS_FILE_LOOP")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false);
        let efps = env_f64("LS_EVIDENCE_FPS", 10.0);
        let policy = read_camera_policy(s, cid)?;
        // 模型路径：进程 env LS_MODEL_PATH（未设 = NullDetector，仅人员检测为空）。
        // RA2 接模型管理（assets.lock/网页端许可确认）后改从 settings 组装。
        let mut detector = ls_analyzer::detector::DetectorConfig::default();
        if let Some(confidence) = s
            .setting_get("detector.conf")
            .ok()
            .flatten()
            .and_then(|value| value.parse::<f32>().ok())
            .filter(|value| (0.05..=0.95).contains(value))
        {
            detector.conf = confidence;
        }
        // RA5（模型模块化）：app_settings 的 model.active 优先（/api/models/active
        // UI 切换写入）→ 回退 env LS_MODEL_PATH；都空 = NullDetector
        let model_active = s
            .setting_get("model.active")
            .ok()
            .flatten()
            .filter(|p| !p.is_empty());
        let model_env = std::env::var("LS_MODEL_PATH")
            .ok()
            .filter(|v| !v.trim().is_empty());
        // 0.3.0 修复：安装版快捷方式不经 LabSentinel.bat（无 env 注入）——发行包
        // 自带 models/yolo11n.onnx 时按安装根兜底，避免新装机器静默退化为 NullDetector。
        let bundled_model = {
            let p = crate::deploy::default_install_root().join("models/yolo11n.onnx");
            p.is_file().then(|| p.to_string_lossy().into_owned())
        };
        detector.model_path = model_active
            .or(model_env)
            .or(bundled_model)
            .map(PathBuf::from);
        let model_root = crate::deploy::default_install_root().join("models");
        detector.coco_context = detector
            .model_path
            .as_deref()
            .and_then(ls_analyzer::detector::anchor_model_file)
            .is_some_and(|active| {
                ["yolo11n.onnx", "yolo26n.onnx"].into_iter().any(|name| {
                    ls_analyzer::ppe::anchored_child(&model_root, name).as_ref() == Some(&active)
                })
            });
        let cv_backend = crate::detect::runtime_backend(s);
        detector.use_gpu = true;
        let coat_confirm_enabled = s
            .setting_get("ppe.coat_confirm_enabled")
            .ok()
            .flatten()
            .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"));
        let selection = resolve_ppe_model(s);
        let ppe_config_error = (selection.enabled && selection.path.is_none())
            .then_some(selection.warning)
            .flatten();
        let ppe = selection
            .path
            .filter(|_| selection.enabled)
            .map(|model_path| {
                let dir = crate::deploy::default_install_root().join("models");
                let stock = bundled_ppe_model(&model_path);
                let (violation_conf, wearing_conf) = ppe_thresholds(s, stock);
                ls_analyzer::ppe::PpeConfig {
                    model_path,
                    close_mask: close_mask_enabled(s).then(close_mask_assets).flatten(),
                    output_format: s.setting_get("ppe.output_format").ok().flatten().and_then(
                        |value| ls_infer::yolo::OutputFormat::parse(&value).ok().flatten(),
                    ),
                    use_gpu: detector.use_gpu,
                    violation_conf,
                    wearing_conf,
                    coat_confirmation: (stock && coat_confirm_enabled).then(|| {
                        ls_analyzer::ppe::anchored_child(
                            &dir,
                            ls_analyzer::ppe::COAT_CONFIRMATION_FILE,
                        )
                        .filter(|path| path.is_file())
                        .unwrap_or_default()
                    }),
                    ..Default::default()
                }
            });
        Ok(Some(WorkerConfig {
            camera_id: cid,
            analyzer: c.analyzer.clone(),
            spec: ls_analyzer::pipeline::CameraSpec {
                id: c.id,
                name: c.name,
                source: c.source,
                type_: c.type_,
                analysis_fps: afps,
                file_loop,
            },
            policy,
            detector,
            cv_backend,
            vulkan_adapter: crate::detect::runtime_vulkan_adapter(s),
            ppe,
            ppe_config_error,
            evidence_fps: efps,
            max_restarts: DEFAULT_MAX_RESTARTS,
            analysis_source: c.analysis_source,
            analysis_shared: c.analysis_shared,
        }))
    }
}

pub(crate) struct PpeModelSelection {
    pub path: Option<PathBuf>,
    pub source: &'static str,
    pub bundled: bool,
    pub enabled: bool,
    pub warning: Option<String>,
}

pub(crate) fn resolve_ppe_model(store: &ls_store::Store) -> PpeModelSelection {
    let bundled = crate::deploy::default_install_root().join("models/yolo11n_ppe.onnx");
    let custom = store
        .setting_get("ppe_model")
        .ok()
        .flatten()
        .filter(|path| !path.trim().is_empty());
    let env = std::env::var("LS_PPE_MODEL")
        .ok()
        .filter(|path| !path.trim().is_empty());
    let mut selection = PpeModelSelection {
        path: None,
        source: "none",
        bundled: bundled.is_file(),
        enabled: store
            .setting_get("ppe.enabled")
            .ok()
            .flatten()
            .is_none_or(|value| !matches!(value.trim(), "0" | "false" | "off" | "no")),
        warning: None,
    };
    let compatibility = ls_analyzer::ppe::PpeConfig::default();
    let validate = |candidate: &Path| {
        ls_analyzer::detector::anchor_model_file(candidate)
            .filter(|path| compatibility.supports_labels(&ls_analyzer::ppe::load_class_names(path)))
    };
    if let Some(env_path) = env.as_deref() {
        selection.source = "env";
        if let Some(path) = validate(Path::new(env_path.trim())) {
            selection.path = Some(path);
            if custom.is_some() {
                selection.warning =
                    Some("当前由环境变量 LS_PPE_MODEL 覆盖，网页上传的自定义模型暂未生效".into());
            }
        } else {
            selection.warning = Some(
                "环境变量 LS_PPE_MODEL 指定的 PPE 模型不可用或缺少匹配的类名表（已拒绝静默回退到随包权重）"
                    .into(),
            );
        }
    } else if let Some(custom_path) = custom.as_deref() {
        selection.source = "custom";
        if let Some(path) = validate(Path::new(custom_path.trim())) {
            selection.path = Some(path);
        } else {
            selection.warning = Some(
                "已配置的自定义 PPE 模型不可用或缺少匹配的类名表（已拒绝静默回退到随包权重）"
                    .into(),
            );
        }
    } else if selection.bundled {
        if let Some(path) = validate(&bundled) {
            selection.path = Some(path);
            selection.source = "bundled";
        } else {
            selection.warning = Some("随包 PPE 模型不可用或缺少匹配的类名表".into());
        }
    }
    selection
}

pub(crate) fn bundled_ppe_model(path: &Path) -> bool {
    let dir = crate::deploy::default_install_root().join("models");
    ls_analyzer::ppe::anchored_child(&dir, "yolo11n_ppe.onnx")
        .is_some_and(|bundled| path.canonicalize().is_ok_and(|active| active == bundled))
}

pub(crate) fn ppe_thresholds(store: &ls_store::Store, bundled: bool) -> (f32, f32) {
    let threshold = |key, env, default| {
        let parse = |v: String| v.trim().parse::<f32>().ok().filter(|v| v.is_finite());
        store
            .setting_get(key)
            .ok()
            .flatten()
            .and_then(parse)
            .or_else(|| std::env::var(env).ok().and_then(parse))
            .map(|v| v.clamp(0.05, 0.95))
            .unwrap_or(default)
    };
    let (violation, wearing) = if bundled { (0.50, 0.40) } else { (0.30, 0.20) };
    (
        threshold("ppe.violation_conf", "LS_PPE_CONF", violation),
        threshold("ppe.wearing_conf", "LS_PPE_WEARING_CONF", wearing),
    )
}

pub(crate) fn close_mask_enabled(store: &ls_store::Store) -> bool {
    store
        .setting_get("ppe.close_mask_enabled")
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
}

pub(crate) fn close_mask_assets() -> Option<ls_analyzer::ppe::CloseMaskAssets> {
    let dir = crate::deploy::default_install_root().join("models");
    ls_analyzer::ppe::CloseMaskAssets::from_dir(&dir)
}

/// 启动 worker（handler 入口）：组装配置 → 注册句柄 → 起分析线程。
/// folder 源走扫描登记线程（RA1.3），rtsp/file/usb 走 ffmpeg 帧循环。
pub fn start_worker(st: &Shared, cfg: WorkerConfig) -> Result<(), String> {
    start_worker_with_intent(st, cfg, || Ok(()))
}

pub(crate) fn start_worker_with_intent(
    st: &Shared,
    mut cfg: WorkerConfig,
    remember: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    let cid = cfg.camera_id;
    let task_id = format!("camera:{cid}");
    let cpu_consented = st.compute.allow_cpu_for(&task_id);
    cfg.detector.use_gpu = !cpu_consented;
    if let Some(ppe) = &mut cfg.ppe {
        ppe.use_gpu = !cpu_consented;
    }
    if cpu_consented {
        st.compute.clear_paused(&task_id);
    }
    let handle = Arc::new(WorkerHandle {
        stop: Arc::new(AtomicBool::new(false)),
        ffmpeg: Arc::new(Mutex::new(None)),
        latest_jpeg: Mutex::new(None),
        wake: Arc::new(AtomicBool::new(false)),
        motion_skipped: Arc::new(AtomicU64::new(0)),
        motion_total: Arc::new(AtomicU64::new(0)),
        performance: Mutex::new(PerformanceWindow::default()),
        ppe_loaded: OnceLock::new(),
        person_device: OnceLock::new(),
        ppe_device: OnceLock::new(),
        tracker_active: OnceLock::new(),
        applied_policy_revision: AtomicU64::new(u64::MAX),
        image_health: Default::default(),
        exit_state: (Mutex::new(false), std::sync::Condvar::new()),
    });
    let permit = st.workers.insert(cid, Arc::clone(&handle))?;
    if let Err(error) = remember() {
        handle.mark_exited();
        st.workers
            .remove_and_stop(None, cid, Some(&handle), "error");
        return Err(error);
    }
    if cfg.spec.type_ == "rtsp" {
        st.go2rtc.refresh();
    }
    let st2 = Arc::clone(st);
    let worker_handle = Arc::clone(&handle);
    let is_folder = cfg.spec.type_ == "folder";
    let name = if is_folder { "ls-folder" } else { "ls-worker" };
    let spawned = std::thread::Builder::new()
        .name(format!("{name}-{cid}"))
        .spawn(move || {
            // The registry entry can disappear before the decoder/model has exited.
            let _permit = permit;
            let _exit_guard = WorkerExitGuard(Arc::clone(&worker_handle));
            if is_folder {
                folder_loop(st2, cfg, worker_handle);
            } else {
                worker_loop(st2, cfg, worker_handle);
            }
        });
    match spawned {
        Ok(_) => Ok(()),
        Err(e) => {
            handle.mark_exited();
            let store = ls_store::Store::open(&st.db_path).ok();
            st.workers
                .remove_and_stop(store.as_ref(), cid, Some(&handle), "error");
            Err(format!("起 worker 线程失败: {e}"))
        }
    }
}

/// 停止 worker（幂等）：LS-000 严格两段次序——当该路处于受限 CPU 降级会话时，
/// 先撤销 CPU 授权、置停并等待工作线程退出，最后才解除全局 CPU 上限；
/// 普通 GPU 路保持非阻塞停止契约。返回 False = 该路本来就没在运行。
pub fn stop_worker(st: &Shared, cid: i64) -> bool {
    stop_worker_with_wait(st, cid, false)
}

pub(crate) fn stop_worker_with_wait(st: &Shared, cid: i64, force_wait_exit: bool) -> bool {
    let task_id = format!("camera:{cid}");
    let revoking_cpu = st.compute.begin_revoke_task(&task_id);
    st.compute.clear_paused(&task_id);
    let store = ls_store::Store::open(&st.db_path).ok();
    let stopped = st
        .workers
        .remove_and_stop(store.as_ref(), cid, None, "stopped");
    let had = stopped.is_some();
    if revoking_cpu || force_wait_exit {
        if let Some(h) = stopped {
            let _ = h.wait_exited(Duration::from_secs(5));
        }
    }
    st.compute.finish_clear_cap_if_idle();
    had
}

/// 批量停止指定相机并等待退出，但**不解除**操作系统级 CPU 上限：
/// 供 `runtime_cpu_cap` 失败与 `runtime_retry_gpu` 严格按两段撤销执行
/// （全部 worker + `local_vlm` + 在途 CPU 推理均停稳后，由调用方统一 `finish_clear_cap_if_idle()`）。
pub(crate) fn stop_workers_without_clearing_cap(
    st: &Shared,
    cids: &[i64],
    status: &str,
    force_wait_exit: bool,
) -> usize {
    let mut handles: Vec<(Arc<WorkerHandle>, bool)> = Vec::new();
    for &cid in cids {
        let task_id = format!("camera:{cid}");
        let revoking_cpu = st.compute.begin_revoke_task(&task_id);
        if let Some(h) = st.workers.remove_and_stop(None, cid, None, status) {
            handles.push((h, revoking_cpu || force_wait_exit));
        }
    }
    for (h, wait) in &handles {
        if *wait {
            let _ = h.wait_exited(Duration::from_secs(5));
        }
    }
    if !cids.is_empty() {
        let _ = st.pool.with_write(|store| {
            for &cid in cids {
                let _ = store.set_camera_status(cid, status);
            }
            Ok(())
        });
    }
    handles.len()
}

/// 无 DB 写锁软重启单路（在锁外执行 `stop_worker` 与 `wait_exited`，避免持 SQLite 写锁阻塞）。
pub(crate) fn restart_camera_unlocked(st: &Shared, cid: i64) -> bool {
    let was_running = st
        .pool
        .with_read(|store| {
            Ok(store.camera(cid)?.is_some_and(|c| {
                matches!(c.status.as_str(), "starting" | "running" | "reconnecting")
            }))
        })
        .unwrap_or(false);
    if !was_running {
        return false;
    }
    stop_worker(st, cid);
    let cfg = st
        .pool
        .with_read(|store| Ok(WorkerConfig::from_db(store, cid)))
        .ok();
    match cfg {
        Some(Ok(Some(cfg))) => match start_worker(st, cfg) {
            Ok(()) => true,
            Err(e) => {
                crate::logger::error(&format!("[ls-worker] cam-{cid} 软重启失败: {e}"));
                false
            }
        },
        _ => {
            crate::logger::error(&format!("[ls-worker] cam-{cid} 软重启配置载入失败"));
            let not_running = st
                .workers
                .map
                .lock()
                .is_ok_and(|map| !map.contains_key(&cid));
            if not_running {
                let _ = st.pool.with_write(|store| {
                    let _ = store.set_camera_status(cid, "error");
                    Ok(())
                });
            }
            false
        }
    }
}

pub(crate) fn restart_cameras_unlocked(st: &Shared, cids: &[i64]) -> usize {
    cids.iter()
        .filter(|&&cid| restart_camera_unlocked(st, cid))
        .count()
}

pub(crate) fn restart_all_running_unlocked(st: &Shared) -> usize {
    let ids: Vec<i64> = st
        .pool
        .with_read(|store| {
            Ok(store
                .cameras()?
                .into_iter()
                .filter(|c| matches!(c.status.as_str(), "starting" | "running" | "reconnecting"))
                .map(|c| c.id)
                .collect())
        })
        .unwrap_or_default();
    restart_cameras_unlocked(st, &ids)
}

pub(crate) fn restart_following_global_unlocked(st: &Shared) -> usize {
    let ids: Vec<i64> = st
        .pool
        .with_read(|store| {
            Ok(store
                .cameras()?
                .into_iter()
                .filter(|c| c.status == "running" && matches!(c.analyzer.as_str(), "default" | ""))
                .map(|c| c.id)
                .collect())
        })
        .unwrap_or_default();
    restart_cameras_unlocked(st, &ids)
}

/// UX2：软重启单路（运行中才重启；配置组载失败保持停止并写 error）。
/// 用于 analyzer/全局检测模式变更后的即时生效（对齐 Python 重启语义）。
pub fn restart_camera_if_running(st: &Shared, store: &ls_store::Store, cid: i64) -> bool {
    let was_running = store
        .camera(cid)
        .ok()
        .flatten()
        .map(|c| matches!(c.status.as_str(), "starting" | "running" | "reconnecting"))
        .unwrap_or(false);
    if !was_running {
        return false;
    }
    stop_worker(st, cid);
    match WorkerConfig::from_db(store, cid) {
        Ok(Some(cfg)) => match start_worker(st, cfg) {
            Ok(()) => true,
            Err(e) => {
                crate::logger::error(&format!("[ls-worker] cam-{cid} 软重启失败: {e}"));
                false
            }
        },
        _ => {
            crate::logger::error(&format!("[ls-worker] cam-{cid} 软重启配置载入失败"));
            if let Ok(map) = st.workers.map.lock() {
                if !map.contains_key(&cid) {
                    let _ = store.set_camera_status(cid, "error");
                }
            }
            false
        }
    }
}

/// UX4（2026-11-20）：优雅关停第一步——停掉全部运行中 worker（ffmpeg 子进程
/// 一并强杀解除阻塞读）。返回停掉的路数。
pub fn stop_all_workers(st: &Shared) -> usize {
    let ids: Vec<i64> = {
        let Ok(m) = st.workers.map.lock() else {
            return 0;
        };
        m.keys().copied().collect()
    };
    let store = ls_store::Store::open(&st.db_path).ok();
    let handles: Vec<(Arc<WorkerHandle>, bool)> = ids
        .into_iter()
        .filter_map(|cid| {
            let task_id = format!("camera:{cid}");
            let revoking_cpu = st.compute.begin_revoke_task(&task_id);
            st.compute.clear_paused(&task_id);
            st.workers
                .remove_and_stop(store.as_ref(), cid, None, "stopped")
                .map(|h| (h, revoking_cpu))
        })
        .collect();
    for (handle, revoking_cpu) in &handles {
        if *revoking_cpu {
            let _ = handle.wait_exited(Duration::from_secs(5));
        }
    }
    st.compute.finish_clear_cap_if_idle();
    handles.len()
}

/// 可中断睡眠（停止标志每 200ms 检查；True=完整睡完，False=被停止打断）。
fn sleep_interruptible(stop: &AtomicBool, d: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + d;
    while std::time::Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    !stop.load(Ordering::SeqCst)
}

fn restart_backoff(restarts: u32) -> std::time::Duration {
    std::time::Duration::from_secs(RESTART_BACKOFFS[(restarts - 1).min(3) as usize])
}

#[derive(Default)]
struct CameraReconnect {
    attempts: u32,
    failed_since: Option<Instant>,
    good_since: Option<Instant>,
}

impl CameraReconnect {
    fn reset_after_good_frames(&mut self, now: Instant) -> bool {
        let first = *self.good_since.get_or_insert(now);
        if now.saturating_duration_since(first) < Duration::from_secs(RESTART_ALIVE_RESET_S) {
            return false;
        }
        self.attempts = 0;
        self.failed_since = None;
        true
    }

    fn failed(&mut self, now: Instant, max: u32) -> (bool, bool) {
        self.good_since = None;
        self.attempts = self.attempts.saturating_add(1);
        let first = *self.failed_since.get_or_insert(now);
        let retry = self.attempts <= max;
        (
            retry,
            !retry || now.saturating_duration_since(first) >= OUTAGE_DEBOUNCE,
        )
    }
}

fn worker_detector(
    st: &Shared,
    store: &ls_store::Store,
    cfg: &WorkerConfig,
    handle: &Arc<WorkerHandle>,
) -> Option<Box<dyn ls_analyzer::pipeline::Detector>> {
    if st.testing && cfg.detector.model_path.is_none() {
        return Some(Box::new(ls_analyzer::pipeline::NullDetector));
    }
    let task_id = format!("camera:{}", cfg.camera_id);
    if cfg.detector.use_gpu {
        if let Some(reason) = crate::detect::legacy_cpu_blocked(store) {
            crate::logger::warn(&format!(
                "[ls-worker] cam-{} GPU 门控暂停: {reason}",
                cfg.camera_id
            ));
            if cfg.spec.type_ == "file" && !cfg.spec.file_loop {
                let _ = st.workers.with_current(cfg.camera_id, handle, || {
                    store.add_check_event(
                        cfg.camera_id,
                        "video_check",
                        &format!("视频检查失败（已暂停）：{reason}"),
                        &crate::util::iso_now(),
                        None,
                    )
                });
            }
            st.compute
                .mark_paused(&task_id, &cfg.spec.name, &cfg.spec.type_, &reason, None);
            let _ = st.events_tx.send(
                serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":reason})
                    .to_string(),
            );
            st.workers
                .remove_and_stop(Some(store), cfg.camera_id, Some(handle), "gpu_paused");
            return None;
        }
    }
    let vulkan = cfg.vulkan_cv(&st.data_dir);
    match ls_analyzer::detector::load_detector_cv(&cfg.detector, vulkan.as_ref()) {
        Ok(detector) => {
            if let Some(device) = detector.inference_device() {
                let label = device.label();
                if cfg.detector.use_gpu {
                    let engine = if label.contains("Vulkan") {
                        "Vulkan"
                    } else if label.contains("DirectML") {
                        "DirectML"
                    } else {
                        "GPU"
                    };
                    crate::detect::record_gpu_engine_validated(store, &st.version, engine);
                }
                let _ = handle.person_device.set(device);
            }
            st.compute.clear_paused(&task_id);
            Some(detector)
        }
        Err(error) => {
            crate::logger::error(&format!(
                "[ls-worker] cam-{} 人员模型加载失败: {error}",
                cfg.camera_id
            ));
            let next_status = if cfg.detector.use_gpu
                && !crate::compute::is_model_format_or_contract_error(&error)
            {
                let engine = if cfg.cv_backend == "vulkan" {
                    "Vulkan"
                } else {
                    "DirectML"
                };
                crate::detect::record_gpu_engine_failed(store, &st.version, engine, &error);
                st.compute.mark_paused(
                    &task_id,
                    &cfg.spec.name,
                    &cfg.spec.type_,
                    format!("GPU 不可用或人员模型初始化失败（未自动切换 CPU）：{error}"),
                    None,
                );
                let _ = st.events_tx.send(
                    serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":error})
                        .to_string(),
                );
                "gpu_paused"
            } else {
                "model_error"
            };
            if cfg.spec.type_ == "file" && !cfg.spec.file_loop {
                let msg = if next_status == "gpu_paused" {
                    "视频检查失败（GPU 不可用，已暂停）：人员模型无法在 GPU 上加载，请在设置中重试 GPU 或确认受限 CPU 兜底。"
                } else {
                    "视频检查失败。人员模型无法加载，请检查所选模型与诊断日志。"
                };
                let _ = st.workers.with_current(cfg.camera_id, handle, || {
                    store.add_check_event(
                        cfg.camera_id,
                        "video_check",
                        msg,
                        &crate::util::iso_now(),
                        None,
                    )
                });
            }
            st.workers
                .remove_and_stop(Some(store), cfg.camera_id, Some(handle), next_status);
            None
        }
    }
}

/// 数据面主循环运行在专用线程，事件经 EventSink 落库。
fn load_worker_ppe(
    st: &Shared,
    cfg: &WorkerConfig,
    handle: &WorkerHandle,
) -> Result<Option<Box<dyn ls_analyzer::pipeline::PpeRunner>>, String> {
    if let Some(err) = &cfg.ppe_config_error {
        let _ = handle.ppe_loaded.set(false);
        return Err(err.clone());
    }
    let Some(model) = cfg.ppe.as_ref() else {
        return Ok(None);
    };
    let vulkan = cfg.vulkan_cv(&st.data_dir);
    match ls_analyzer::ppe::make_ppe_runner_cv_checked(model, vulkan.as_ref()) {
        Ok(runner) => {
            let _ = handle.ppe_loaded.set(true);
            if let Some(device) = runner.inference_device() {
                let _ = handle.ppe_device.set(device);
            }
            Ok(Some(runner))
        }
        Err(err) => {
            let _ = handle.ppe_loaded.set(false);
            Err(err)
        }
    }
}

fn fail_ppe_init(
    st: &Shared,
    store: &ls_store::Store,
    cfg: &WorkerConfig,
    handle: &Arc<WorkerHandle>,
    error: &str,
) {
    crate::logger::error(&format!(
        "[ls-worker] cam-{} 已启用 PPE 但加载失败: {error}",
        cfg.camera_id
    ));
    let task_id = format!("camera:{}", cfg.camera_id);
    let next_status =
        if cfg.detector.use_gpu && !crate::compute::is_model_format_or_contract_error(error) {
            st.compute.mark_paused(
                &task_id,
                &cfg.spec.name,
                &cfg.spec.type_,
                format!("GPU 不可用或 PPE 模型初始化失败（未自动退化为仅人员检测）：{error}"),
                None,
            );
            let _ = st.events_tx.send(
                serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":error})
                    .to_string(),
            );
            "gpu_paused"
        } else {
            "model_error"
        };
    if cfg.spec.type_ == "file" && !cfg.spec.file_loop {
        let msg = if next_status == "gpu_paused" {
            format!("视频检查失败（GPU 不可用，已暂停）：已启用实验服/PPE 检测，但 PPE 模型初始化失败（{error}）。")
        } else {
            format!("视频检查失败：已启用实验服/PPE 检测，但 PPE 模型加载失败（{error}），未降级伪装为完成。")
        };
        let _ = st.workers.with_current(cfg.camera_id, handle, || {
            store.add_check_event(
                cfg.camera_id,
                "video_check",
                &msg,
                &crate::util::iso_now(),
                None,
            )
        });
    }
    st.workers
        .remove_and_stop(Some(store), cfg.camera_id, Some(handle), next_status);
}

fn worker_loop(st: Shared, cfg: WorkerConfig, handle: Arc<WorkerHandle>) {
    use ls_infer::ort_session::{set_thread_gpu_priority, GpuPriority};
    set_thread_gpu_priority(if cfg.spec.type_ == "file" {
        GpuPriority::Normal
    } else {
        GpuPriority::Live
    });
    let Ok(store) = ls_store::Store::open(&st.db_path) else {
        st.workers
            .remove_and_stop(None, cfg.camera_id, Some(&handle), "error");
        return;
    };
    let cid = cfg.camera_id;
    let set_status = |status| {
        st.workers
            .with_current(cid, &handle, || store.set_camera_status(cid, status))
    };
    if set_status("starting").is_none() {
        return;
    }
    let enter = env_f64("LS_ZONE_ENTER_FRAMES", 2.0) as u32;
    let exit = env_f64("LS_ZONE_EXIT_FRAMES", 3.0) as u32;
    let mut policy = cfg.policy.clone();
    let mut pipe = ls_analyzer::pipeline::CameraPipeline::new(
        cfg.spec.clone(),
        policy.zones.clone(),
        policy.rules.clone(),
        policy.calendar.clone(),
        enter,
        exit,
    );
    // LS-050：Motion Gate 运动预筛（空场景跳过 YOLO/PPE）；运行时从 app_settings 读取
    let mut motion_gate = ls_analyzer::motion::MotionGate::new(ls_analyzer::motion::MotionConfig {
        enabled: store
            .setting_get("perf.motion_gate_enabled")
            .ok()
            .flatten()
            .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
            .unwrap_or(false),
        threshold: store
            .setting_get("perf.motion_threshold")
            .ok()
            .flatten()
            .and_then(|v| v.trim().parse::<f32>().ok())
            .filter(|v| v.is_finite() && *v >= 0.0)
            .unwrap_or(ls_analyzer::motion::DEFAULT_MOTION_THRESHOLD),
        heartbeat_frames: ls_analyzer::motion::DEFAULT_HEARTBEAT_FRAMES,
    });
    policy.spatial.apply_motion_masks(&mut motion_gate);
    let mut stationary = crate::spatial::StationaryTracks::default();
    let mut stationary_only = false;
    let mut motion_cfg_stamp = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    let mut motion_recording_enabled = false;
    // LS-051：实时检测元数据广播节流（≤5Hz），慢客户端由 WS Lagged 丢弃
    let mut last_det_broadcast = std::time::Instant::now() - std::time::Duration::from_secs(3600);
    let mut last_face_sample: Option<std::time::Instant> = None;
    let mut next_face = 0usize;
    // UX2（2026-11-20）：检测模式解析——per-camera analyzer 覆盖全局策略
    // （default=跟随全局 / rust=仅本地 / vlm=仅 API / cascade=协作）。
    // 读取顺序 DB → env → 默认（DetectCfg::load）；api 模式沿用 RA5 抽样判定
    // 限流（默认 6 次/分钟/路）；cascade 模式走异步复核队列（见下方触发门）。
    let dcfg = crate::detect::DetectCfg::for_role(&store, Path::new(&st.data_dir), "verifier");
    let mode = crate::detect::effective_mode(&cfg.analyzer, &dcfg.mode);
    let continuous_ppe =
        mode != "api" || !dcfg.compliance_ok() || !policy.lab.ppe_policies.is_empty();
    // LS-001 / LS-003：仅当本路需要本地 PPE 推理时加载 PPE（`api` 模式不加载无用 PPE 模型）；
    // 若已启用 PPE 但加载失败，禁止静默降级后标完成。
    let ppe_runner = if continuous_ppe {
        match load_worker_ppe(&st, &cfg, &handle) {
            Ok(runner) => runner,
            Err(err) => {
                fail_ppe_init(&st, &store, &cfg, &handle, &err);
                return;
            }
        }
    } else {
        None
    };
    pipe.set_ppe(ppe_runner);
    let evidence = Arc::new(ls_analyzer::evidence::Evidence::with_budget(
        st.workers.recording_memory.clone(),
    ));
    let ingest_config = ls_ingest::IngestConfig {
        source: cfg.spec.source.clone(),
        analysis_fps: cfg.spec.analysis_fps,
        width: 1280,
        height: 720,
        file_loop: cfg.spec.file_loop,
        rtsp_transport_tcp: true,
    };
    let live_capture = matches!(cfg.spec.type_.as_str(), "rtsp" | "usb");
    let sink = EventSink::new(Arc::clone(&st)).use_cascade(mode != "local");
    pipe.set_continuous_ppe(continuous_ppe);
    let mut episodes = episodes::EpisodeRuntime::default();
    let mut geometry_rules = lab::GeometryRules::default();
    let mut image_monitor = tamper::ImageMonitor::default();
    let mut image_alarm = false;
    let mut fixed_rules = lab::FixedRules::default();
    let stream_started = std::time::Instant::now();
    let mut last_episode_check = None;
    let cascade_suppress = mode == "cascade" && dcfg.on_negative == "suppress";
    let mut vlm_cfg = dcfg.to_vlm_cfg();
    match mode.as_str() {
        // UX2：per-camera 覆盖（analyzer=vlm）在全局 mode=local 时也必须生效——
        // enabled 按 effective mode + 合规门算，不看全局 mode
        "api" => vlm_cfg.enabled = dcfg.compliance_ok(),
        _ => vlm_cfg.enabled = false, // cascade 走触发门 + 复核队列；local 零 API
    }
    let Some(mut detector) = worker_detector(&st, &store, &cfg, &handle) else {
        return;
    };
    let api_prompt = crate::vlm::monitor_prompt(&dcfg.effective_prompt());
    let provenance = provenance::Inputs::new(
        &cfg,
        &st.version,
        &mode,
        &api_prompt,
        handle.ppe_loaded.get() == Some(&true),
    );
    provenance.update(&sink, &policy);
    let mut api_window = visual_scan::Window::default();
    let mut api_counts = visual_scan::Counts::default();
    let scanner = visual_scan::Scanner {
        store: &store,
        sink: &sink,
        evidence: &evidence,
        detect: &dcfg,
        vision: &vlm_cfg,
        prompt: &api_prompt,
        camera: cid,
    };
    let vlm_interval = std::time::Duration::from_secs(
        (60f64 / env_f64("LS_VLM_MAX_PER_MIN", 6.0).max(0.1)).round() as u64,
    );
    // LS-043：用 Option<Instant> 替代 `Instant::now() - vlm_interval`，防 Windows 刚开机减法下溢 panic
    let mut last_vlm: Option<std::time::Instant> = None;
    let review_source = NEXT_REVIEW_SOURCE.fetch_add(1, Ordering::Relaxed);
    let mut reviewed_tracks = HashSet::new();
    let mut reconnect = CameraReconnect::default();
    let mut last_compliance_sample = None::<Instant>;
    let notify_connection = |online: bool| {
        let (behavior, level, detail) = if online {
            ("camera_recovered", 1, "已重新收到稳定画面")
        } else {
            (
                "camera_offline",
                2,
                "无法继续读取主码流或采集设备，请检查设备和网络",
            )
        };
        let ts = ls_core::time::local_now_iso();
        let new_event = ls_store::NewEvent {
            camera_id: cid,
            type_: behavior,
            level,
            track_id: 0,
            detail,
            snapshot: None,
            ts: &ts,
        };
        if let Some(Ok(Some(eid))) = st.workers.with_current(cid, &handle, || {
            store.record_camera_connection_event(online, &new_event)
        }) {
            if let Ok(Some(event)) = store.event_by_id(eid) {
                let _ = st.events_tx.send(event_json(&event).to_string());
            }
            let candidate = ls_analyzer::pipeline::Candidate {
                camera_id: cid,
                zone_id: None,
                behavior: behavior.into(),
                level,
                track_id: 0,
                detail: detail.into(),
                ts_iso: ts,
                evidence_key: String::new(),
            };
            sink.publish_committed_mqtt(&store, eid, &candidate, false);
        }
    };
    let after_failure = |state: &mut CameraReconnect, reason: &str| {
        let (retry, outage) = state.failed(Instant::now(), cfg.max_restarts);
        crate::logger::warn(&format!(
            "[ls-worker] cam-{cid} 重连第 {} 次: {reason}",
            state.attempts
        ));
        if live_capture && outage {
            notify_connection(false);
        }
        if retry {
            let _ = set_status("reconnecting");
        }
        retry
    };
    let mut live_index = 0;
    let mut use_main_stream = false;
    let ppe_required = continuous_ppe && (cfg.ppe.is_some() || cfg.ppe_config_error.is_some());
    let mut exit_status = "stopped";
    let video_file = cfg.spec.type_ == "file";
    let mut checked_frames = 0u64;
    let mut person_frames = 0u64;
    let mut failed_frames = 0u64;
    let mut ppe_failed_frames = 0u64;
    let mut ppe_executed_frames = 0u64;
    let mut pose_failed_frames = 0u64;
    let mut consecutive_failures = 0u32;
    let mut consecutive_ppe_failures = 0u32;
    let mut consecutive_pose_failures = 0u32;
    let mut alert_events = 0u64;
    'outer: loop {
        if handle.stop.load(Ordering::SeqCst) {
            break;
        }
        let (input, input_kind) = {
            let mut input = ingest_config.clone();
            let mut kind = "main";
            if !use_main_stream && cfg.spec.type_ == "rtsp" {
                if !cfg.analysis_source.is_empty() {
                    input.source.clone_from(&cfg.analysis_source);
                    kind = "substream";
                } else if cfg.analysis_shared {
                    if let Some(source) = st
                        .go2rtc
                        .local_analysis_source(cfg.camera_id, &input.source)
                    {
                        input.source = source;
                        kind = "relay";
                    }
                }
            }
            (input, kind)
        };
        let child = Arc::clone(&handle.ffmpeg);
        let session = if cfg.spec.type_ == "rtsp" {
            ls_ingest::capture::FrameReader::start_with_recording(
                input,
                child,
                true,
                st.workers.recording_memory.clone(),
            )
        } else {
            ls_ingest::capture::FrameReader::start(input, child, live_capture)
                .map(|reader| (reader, None))
        };
        let (mut reader, recorder) = match session {
            Ok(session) => session,
            Err(e) => {
                if let Ok(mut metrics) = handle.performance.lock() {
                    metrics.reconnect();
                }
                if input_kind != "main" {
                    use_main_stream = true;
                    continue;
                }
                if !after_failure(&mut reconnect, &format!("启动采集失败: {e}")) {
                    exit_status = "error";
                    break;
                }
                if !sleep_interruptible(&handle.stop, restart_backoff(reconnect.attempts)) {
                    break;
                }
                continue;
            }
        };
        evidence.flush();
        if recorder.is_none() {
            evidence.new_ring(cfg.spec.analysis_fps as f64, cfg.evidence_fps);
        }
        let mut last_preview_jpeg: Option<std::time::Instant> = None;
        let mut falls = fall::Falls::default();
        let mut motion_recording = recording::MotionRecording::default();
        let stream_index_base = live_index;
        let mut running_marked = false;
        let mut stable = false;
        let mut stream_ended = false;
        if let Ok(mut metrics) = handle.performance.lock() {
            metrics.input_kind = input_kind;
            metrics.capture_backend = "";
        }
        if reconnect.attempts > 0 {
            pipe.reset_tracking_session();
        }
        loop {
            if handle.stop.load(Ordering::SeqCst) {
                break 'outer;
            }
            let read_started = std::time::Instant::now();
            match reader.read() {
                Ok(Some(captured)) => {
                    let received = std::time::Instant::now();
                    if handle.stop.load(Ordering::SeqCst) {
                        break 'outer;
                    }
                    if let Some((revision, updated)) =
                        changed_camera_policy(&st, &store, cid, &handle)
                    {
                        pipe.replace_policy(&updated.zones, &updated.rules, &updated.calendar);
                        updated.spatial.apply_motion_masks(&mut motion_gate);
                        stationary = Default::default();
                        stationary_only = false;
                        if policy.lab.reference_lines != updated.lab.reference_lines {
                            geometry_rules = lab::GeometryRules::default();
                        }
                        if policy.lab.fixed_checks != updated.lab.fixed_checks {
                            fixed_rules = lab::FixedRules::default();
                        }
                        if policy.lab.ppe_policies != updated.lab.ppe_policies {
                            episodes.lab_policy_changed(
                                &store,
                                &sink,
                                cid,
                                &crate::util::iso_now(),
                            );
                        }
                        policy = updated;
                        provenance.update(&sink, &policy);
                        handle
                            .applied_policy_revision
                            .store(revision, Ordering::Release);
                    }
                    if !running_marked {
                        let status = if consecutive_failures >= 3
                            || consecutive_ppe_failures >= 3
                            || consecutive_pose_failures >= 1
                        {
                            "model_error"
                        } else {
                            "running"
                        };
                        if set_status(status).is_none() {
                            break 'outer;
                        }
                        if let Ok(mut metrics) = handle.performance.lock() {
                            metrics.capture_backend = "ffmpeg";
                        }
                        running_marked = true;
                    }
                    if !stable && reconnect.reset_after_good_frames(captured.arrived) {
                        stable = true;
                        if live_capture {
                            notify_connection(true);
                        }
                    }
                    let mut frame = captured.frame;
                    if live_capture {
                        frame.index = frame.index.saturating_add(stream_index_base);
                        live_index = frame.index;
                    }
                    // 先喂证据环：RTSP 原编码录制启用时仅按 ~1Hz 懒编码最新预览 JPEG，避免每帧重复压缩
                    let jpeg_start = std::time::Instant::now();
                    let mut ev_snapshot = if recorder.is_some() {
                        let due = last_preview_jpeg.is_none_or(|t| {
                            captured.arrived.saturating_duration_since(t)
                                >= std::time::Duration::from_secs(1)
                        });
                        if due {
                            last_preview_jpeg = Some(captured.arrived);
                            ls_analyzer::evidence::encode_jpeg_bgr(
                                &frame.data,
                                frame.width,
                                frame.height,
                            )
                            .ok()
                            .filter(|jpeg| !jpeg.is_empty())
                            .map(Bytes::from)
                        } else {
                            None
                        }
                    } else {
                        evidence.feed(frame.index, || {
                            ls_analyzer::evidence::encode_jpeg_bgr(
                                &frame.data,
                                frame.width,
                                frame.height,
                            )
                            .unwrap_or_default()
                        })
                    };
                    if let Some(j) = ev_snapshot.as_ref().filter(|jpeg| !jpeg.is_empty()) {
                        if let Ok(mut slot) = handle.latest_jpeg.lock() {
                            *slot = Some(Snapshot {
                                jpeg: j.clone(),
                                captured_at_ms: captured
                                    .timestamp
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis(),
                                sequence: PREVIEW_SEQ.fetch_add(1, Ordering::Relaxed),
                            });
                        }
                    }
                    let jpeg_elapsed = jpeg_start.elapsed();
                    // LS-050 Motion Gate：每秒刷新配置（网页开关/阈值即时生效）；
                    // 无活跃 track + 低帧差 + 心跳未到 → 跳过 YOLO/PPE 推理。
                    if motion_cfg_stamp.elapsed() >= std::time::Duration::from_secs(1) {
                        motion_cfg_stamp = std::time::Instant::now();
                        let enabled = crate::detect::motion_recording_enabled(&store);
                        if enabled != motion_recording_enabled {
                            motion_recording_enabled = enabled;
                            motion_recording = Default::default();
                        }
                        motion_gate.set_config(ls_analyzer::motion::MotionConfig {
                            enabled: store
                                .setting_get("perf.motion_gate_enabled")
                                .ok()
                                .flatten()
                                .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
                                .unwrap_or(false),
                            threshold: store
                                .setting_get("perf.motion_threshold")
                                .ok()
                                .flatten()
                                .and_then(|v| v.trim().parse::<f32>().ok())
                                .filter(|v| v.is_finite() && *v >= 0.0)
                                .unwrap_or(ls_analyzer::motion::DEFAULT_MOTION_THRESHOLD),
                            heartbeat_frames: ls_analyzer::motion::DEFAULT_HEARTBEAT_FRAMES,
                        });
                    }
                    let ts = ls_core::time::format_system_time_local_iso(captured.timestamp);
                    if live_capture
                        && motion_recording_enabled
                        && motion_recording.observe(
                            &frame,
                            captured.arrived,
                            motion_gate.config().threshold,
                        )
                    {
                        if ev_snapshot.as_ref().is_none_or(|j| j.is_empty()) {
                            ev_snapshot = ls_analyzer::evidence::encode_jpeg_bgr(
                                &frame.data,
                                frame.width,
                                frame.height,
                            )
                            .ok()
                            .filter(|j| !j.is_empty())
                            .map(Bytes::from);
                        }
                        let photo = ev_snapshot
                            .as_deref()
                            .and_then(|jpeg| sink.save_snapshot(cid, &ts, jpeg).ok());
                        match store.add_check_event_with_digest(
                            cid,
                            "motion_recording",
                            "画面发生明显运动，保留触发前后的片段。",
                            &ts,
                            photo.as_ref().map(|p| p.path.as_str()),
                            photo.as_ref().map(|p| p.sha256.as_str()),
                        ) {
                            Ok(id) => {
                                if let Ok(Some(event)) = store.event_by_id(id) {
                                    let _ = st.events_tx.send(event_json(&event).to_string());
                                }
                                spawn_finalize_at(
                                    &st,
                                    &evidence,
                                    id,
                                    recorder.as_ref(),
                                    captured.timestamp,
                                );
                            }
                            Err(error) => {
                                if let Some(photo) = photo {
                                    let _ = std::fs::remove_file(photo.path);
                                }
                                crate::logger::warn(&format!(
                                    "cam-{cid} 运动录像登记失败: {error}"
                                ));
                            }
                        }
                    }
                    if let Some(health) = live_capture
                        .then(|| image_monitor.observe(&frame, captured.arrived))
                        .flatten()
                    {
                        handle.image_health.store(health as u8, Ordering::Relaxed);
                        let abnormal = health.description();
                        let rule = policy
                            .rules
                            .iter()
                            .filter(|r| {
                                r.behavior == "camera_tamper"
                                    && ls_analyzer::pipeline::rule_active_at(
                                        r,
                                        &ts,
                                        &policy.calendar,
                                    )
                            })
                            .max_by_key(|r| r.level);
                        let outcome = if let (Some(detail), Some(rule), false) =
                            (abnormal, rule, image_alarm)
                        {
                            Some(("camera_tamper", rule.level, detail))
                        } else if abnormal.is_none() && image_alarm {
                            Some(("alert_resolved", 1, "机位画面已恢复稳定"))
                        } else {
                            None
                        };
                        if let Some((behavior, level, detail)) = outcome {
                            let cand = ls_analyzer::pipeline::Candidate {
                                camera_id: cid,
                                zone_id: None,
                                behavior: behavior.into(),
                                level,
                                track_id: 0,
                                detail: detail.into(),
                                ts_iso: ts.clone(),
                                evidence_key: format!("camera-health:{}", frame.index),
                            };
                            let jpeg = ev_snapshot.clone().or_else(|| {
                                ls_analyzer::evidence::encode_jpeg_bgr(
                                    &frame.data,
                                    frame.width,
                                    frame.height,
                                )
                                .ok()
                                .map(Bytes::from)
                            });
                            if let Ok(id) =
                                sink.record_ext(&cand, jpeg.as_deref(), abnormal.is_some())
                            {
                                image_alarm = abnormal.is_some();
                                if let Some(id) = id.filter(|_| image_alarm) {
                                    spawn_finalize_at(
                                        &st,
                                        &evidence,
                                        id,
                                        recorder.as_ref(),
                                        captured.timestamp,
                                    );
                                }
                            }
                        }
                    }
                    let watch_falls = mode != "api"
                        && policy.rules.iter().any(|rule| {
                            rule.behavior == "person_fall"
                                && ls_analyzer::pipeline::rule_active_at(
                                    rule,
                                    &ts,
                                    &policy.calendar,
                                )
                        });
                    let mut motion_skip = live_capture
                        && !watch_falls
                        && consecutive_failures == 0
                        && motion_gate.should_skip(
                            &frame.data,
                            frame.width,
                            frame.height,
                            pipe.active_track_count() > 0 && !stationary_only,
                        );
                    let audit_frame = crate::spatial::AuditFrame {
                        data_dir: &st.data_dir,
                        jpeg: ev_snapshot.as_deref(),
                        pixels: Some((&frame.data, frame.width, frame.height)),
                    };
                    if motion_skip && (stationary_only || motion_gate.masked_skip()) {
                        motion_skip = crate::spatial::audit(
                            &store,
                            cid,
                            if stationary_only {
                                "stationary"
                            } else {
                                "motion_mask"
                            },
                            0,
                            "person_inference",
                            &ts,
                            Some(&audit_frame),
                        );
                    }
                    handle.motion_total.fetch_add(1, Ordering::Relaxed);
                    if !cfg.detector.use_gpu && !st.compute.allow_cpu_for(&format!("camera:{cid}"))
                    {
                        exit_status = "gpu_paused";
                        break 'outer;
                    }
                    let detect_start = std::time::Instant::now();
                    let dets = if motion_skip {
                        handle.motion_skipped.fetch_add(1, Ordering::Relaxed);
                        Vec::new() // 跳过昂贵推理；管线空帧路径仍走（保留 exit 语义/心跳）
                    } else {
                        match detector.try_detect(&frame) {
                            Ok(dets) => {
                                if live_capture
                                    && consecutive_failures >= 3
                                    && consecutive_ppe_failures < 3
                                    && consecutive_pose_failures == 0
                                {
                                    let _ = set_status("running");
                                }
                                consecutive_failures = 0;
                                dets
                            }
                            Err(error) => {
                                failed_frames += u64::from(video_file);
                                consecutive_failures = consecutive_failures.saturating_add(1);
                                if consecutive_failures == 1 {
                                    crate::logger::error(&format!(
                                        "[ls-worker] cam-{cid} 人员推理失败: {error}"
                                    ));
                                }
                                ls_infer::yolo::take_inference_timings();
                                if cfg.detector.use_gpu && (video_file || consecutive_failures >= 3)
                                {
                                    let reason = format!(
                                        "运行中 GPU 推理失败（已暂停，未自动切换 CPU）：{error}"
                                    );
                                    st.compute.mark_paused(
                                        format!("camera:{cid}"),
                                        &cfg.spec.name,
                                        &cfg.spec.type_,
                                        &reason,
                                        Some(format!("已处理 {checked_frames} 帧")),
                                    );
                                    let _ = st.events_tx.send(
                                        serde_json::json!({"op":"gpu_paused","camera_id":cid,"reason":reason})
                                            .to_string(),
                                    );
                                    exit_status = "gpu_paused";
                                    break 'outer;
                                }
                                if live_capture && consecutive_failures == 3 {
                                    let _ = set_status("model_error");
                                }
                                continue;
                            }
                        }
                    };
                    let detection_elapsed = detect_start.elapsed();
                    if video_file {
                        checked_frames += 1;
                        person_frames += u64::from(!dets.is_empty());
                    }
                    let rules_start = std::time::Instant::now();
                    let episode_clock = if video_file {
                        std::time::Duration::from_secs_f64(
                            (checked_frames + failed_frames) as f64
                                / f64::from(cfg.spec.analysis_fps.max(1.0)),
                        )
                    } else {
                        captured.arrived.saturating_duration_since(stream_started)
                    };
                    let review_interval = if episodes.recovery_check_due() {
                        std::time::Duration::from_secs(1)
                    } else {
                        ls_analyzer::episode::REVIEW_INTERVAL
                    };
                    let recheck = continuous_ppe
                        && !motion_skip
                        && !dets.is_empty()
                        && last_episode_check.is_none_or(|previous| {
                            episode_clock.saturating_sub(previous) >= review_interval
                        })
                        && policy
                            .rules
                            .iter()
                            .any(|rule| episodes::episode_behavior(&rule.behavior));
                    let sample_ppe = live_capture
                        && mode != "api"
                        && !motion_skip
                        && last_compliance_sample.is_none_or(|last| {
                            captured.arrived.saturating_duration_since(last)
                                >= COMPLIANCE_SAMPLE_INTERVAL
                        });
                    let mut cands = if motion_skip && stationary_only {
                        // Keep existing tracks until an observed frame resumes analysis.
                        Vec::new()
                    } else {
                        let out = pipe.process_with_recheck(
                            &dets,
                            &ts,
                            Some((&frame.data, frame.width, frame.height)),
                            sample_ppe,
                            recheck,
                        );
                        let _ = handle.tracker_active.set(pipe.active_tracker());
                        if pipe.last_ppe_executed() {
                            ppe_executed_frames += 1;
                        }
                        if let Some(ppe_err) = pipe.last_ppe_error() {
                            ppe_failed_frames += 1;
                            consecutive_ppe_failures = consecutive_ppe_failures.saturating_add(1);
                            if consecutive_ppe_failures == 1 {
                                crate::logger::error(&format!(
                                    "[ls-worker] cam-{cid} PPE 推理失败: {ppe_err}"
                                ));
                            }
                            if cfg.detector.use_gpu && (video_file || consecutive_ppe_failures >= 3)
                            {
                                let reason = format!(
                                    "运行中 PPE GPU 推理失败（已暂停，未自动降级）：{ppe_err}"
                                );
                                st.compute.mark_paused(
                                    format!("camera:{cid}"),
                                    &cfg.spec.name,
                                    &cfg.spec.type_,
                                    &reason,
                                    Some(format!("已处理 {checked_frames} 帧")),
                                );
                                let _ = st.events_tx.send(
                                    serde_json::json!({"op":"gpu_paused","camera_id":cid,"reason":reason})
                                        .to_string(),
                                );
                                exit_status = "gpu_paused";
                                break 'outer;
                            }
                            if live_capture && consecutive_ppe_failures == 3 {
                                let _ = set_status("model_error");
                            }
                        } else if pipe.last_ppe_executed() {
                            if live_capture
                                && consecutive_ppe_failures >= 3
                                && consecutive_failures < 3
                                && consecutive_pose_failures == 0
                            {
                                let _ = set_status("running");
                            }
                            consecutive_ppe_failures = 0;
                        }
                        out
                    };
                    let dispatch_now = !cascade_suppress;
                    let episode_frame = episodes::EpisodeFrame {
                        camera_id: cid,
                        time: episode_clock,
                        timestamp: &ts,
                        frame: &frame,
                        jpeg: ev_snapshot.as_deref(),
                        dispatch: dispatch_now,
                    };
                    cands.extend(geometry_rules.observe(
                        &policy,
                        &pipe,
                        &episode_frame,
                        !motion_skip,
                    ));
                    if mode != "api" && !motion_skip {
                        let pose_out =
                            falls.observe(&policy, &pipe, &episode_frame, cfg.detector.use_gpu);
                        if pose_out.failed {
                            pose_failed_frames += 1;
                            consecutive_pose_failures = consecutive_pose_failures.saturating_add(1);
                            if let Some(reason) = pose_out.gpu_pause {
                                st.compute.mark_paused(
                                    format!("camera:{cid}"),
                                    &cfg.spec.name,
                                    &cfg.spec.type_,
                                    &reason,
                                    None,
                                );
                                let _ = st.events_tx.send(
                                    serde_json::json!({"op":"gpu_paused","camera_id":cid,"reason":reason})
                                        .to_string(),
                                );
                                exit_status = "gpu_paused";
                                break 'outer;
                            }
                            if live_capture && consecutive_pose_failures == 1 {
                                let _ = set_status("model_error");
                            }
                        } else if pose_out.executed {
                            if live_capture
                                && consecutive_pose_failures > 0
                                && consecutive_failures < 3
                                && consecutive_ppe_failures < 3
                            {
                                let _ = set_status("running");
                            }
                            consecutive_pose_failures = 0;
                        }
                        cands.extend(pose_out.events);
                    }
                    if mode != "local" {
                        fixed_rules.observe(&policy, &episode_frame, &dcfg, &sink, &evidence);
                    }
                    if continuous_ppe
                        && !motion_skip
                        && (recheck || !pipe.ppe_readings().is_empty())
                    {
                        last_episode_check = Some(episode_clock);
                    }
                    if live_capture && !motion_skip {
                        stationary_only = stationary.update(&policy.spatial, pipe.last_tracks());
                    }
                    let tracked_box = |id| {
                        pipe.last_tracks()
                            .iter()
                            .find(|track| track.id == id && !track.occluded)
                            .map(|track| track.bbox)
                    };
                    cands.retain(|cand| {
                        tracked_box(cand.track_id).is_none_or(|bbox| {
                            !policy.spatial.suppress_with_evidence(
                                &store,
                                cid,
                                &cand.behavior,
                                bbox,
                                &ts,
                                Some(&audit_frame),
                            )
                        })
                    });
                    if !motion_skip
                        && !dets.is_empty()
                        && last_face_sample.is_none_or(|t| {
                            captured.arrived.saturating_duration_since(t)
                                >= std::time::Duration::from_secs(4)
                        })
                    {
                        last_face_sample = Some(captured.arrived);
                        if crate::local_face::match_alert_enabled(&store, cfg.camera_id) {
                            let tracks: Vec<_> = pipe
                                .last_tracks()
                                .iter()
                                .filter(|track| !track.occluded)
                                .collect();
                            if !tracks.is_empty() {
                                let track = tracks[next_face % tracks.len()];
                                next_face = next_face.wrapping_add(1);
                                let jpeg = ev_snapshot.clone().unwrap_or_else(|| {
                                    ls_analyzer::evidence::encode_jpeg_bgr(
                                        &frame.data,
                                        frame.width,
                                        frame.height,
                                    )
                                    .unwrap_or_default()
                                    .into()
                                });
                                crate::local_face::identify_event(
                                    &st,
                                    &store,
                                    crate::local_face::MatchTarget::Alert(track.id),
                                    cfg.camera_id,
                                    track.bbox,
                                    &jpeg,
                                );
                            }
                        }
                    }
                    let rules_elapsed = rules_start.elapsed();
                    let analyzed = std::time::Instant::now();
                    let analysis_elapsed = analyzed - received;
                    let inference = ls_infer::yolo::take_inference_timings();
                    if live_capture && mode != "api" {
                        let due = last_compliance_sample.is_none_or(|last| {
                            captured.arrived.saturating_duration_since(last)
                                >= COMPLIANCE_SAMPLE_INTERVAL
                        });
                        if motion_skip && due {
                            if let Some(day) = ts.get(..10) {
                                // Motion Gate 空场正常巡检留痕：累计巡检帧计数而不写 unknown/violations
                                let _ = store.add_compliance_sample(cid, day, 0, 0, 0);
                            }
                            last_compliance_sample = Some(captured.arrived);
                        } else if sample_ppe
                            && inference.calls > 0
                            && pipe.last_ppe_error().is_none()
                        {
                            let sample = pipe.last_ppe_sample();
                            if let Some(day) = ts.get(..10) {
                                let _ = store.add_compliance_sample(
                                    cid,
                                    day,
                                    sample.compliant,
                                    sample.violations,
                                    sample.unknown,
                                );
                            }
                            last_compliance_sample = Some(captured.arrived);
                        }
                    }
                    // LS-051：≤5Hz 推送实时检测框元数据（tracks + zones）到 WS 订阅者
                    let broadcast_due =
                        last_det_broadcast.elapsed() >= std::time::Duration::from_millis(200);
                    if let Some(detections) = broadcast_due
                        .then(|| st.detections.subscribed(cfg.camera_id))
                        .flatten()
                    {
                        last_det_broadcast = std::time::Instant::now();
                        let tracks: Vec<serde_json::Value> = pipe
                            .last_tracks()
                            .iter()
                            .map(|track| {
                                let state = match track.ppe {
                                    ls_analyzer::pipeline::PpeStatus::NoPpe => "violation",
                                    ls_analyzer::pipeline::PpeStatus::Wearing => "compliant",
                                    ls_analyzer::pipeline::PpeStatus::Unknown => "pending",
                                };
                                serde_json::json!({
                                    "id": track.id,
                                    "box": track.bbox,
                                    "label": "person",
                                    "ppe_state": state,
                                    "conf": track.confidence,
                                    "occluded": track.occluded,
                                    "coat_diagnostic": pipe.ppe_readings().iter().find(|reading| reading.track_id == track.id).map(|reading| reading.observation.coat_diagnostic),
                                })
                            })
                            .collect();
                        let zones: Vec<serde_json::Value> = policy
                            .zones
                            .iter()
                            .map(|z| serde_json::json!({"id": z.id, "points": z.points}))
                            .collect();
                        let payload = serde_json::json!({
                            "camera_id": cfg.camera_id,
                            "ts": ts,
                            "img_w": frame.width,
                            "img_h": frame.height,
                            "tracks": tracks,
                            "zones": zones,
                            "episode_countdowns": episodes.countdowns(&policy),
                            "objects": if motion_skip { &[] } else { detector.objects() },
                        });
                        let _ = detections.send(payload.to_string());
                    }
                    // UX2 cascade：suppress 策略下本地事件先不派发（复核肯定补投递）
                    let mut ev_round: Vec<(i64, ls_analyzer::pipeline::Candidate)> = Vec::new();
                    if continuous_ppe && !motion_skip {
                        match episodes.process(&store, &sink, &pipe, &policy, &episode_frame) {
                            Ok(events) => {
                                for (id, candidate) in events {
                                    spawn_finalize_at(
                                        &st,
                                        &evidence,
                                        id,
                                        recorder.as_ref(),
                                        captured.timestamp,
                                    );
                                    alert_events += u64::from(video_file);
                                    ev_round.push((id, candidate));
                                }
                            }
                            Err(error) => crate::logger::error(&format!(
                                "[ls-worker] cam-{cid} 事件段落库失败: {error}"
                            )),
                        }
                    }
                    let rules_hit = !cands.is_empty() || !ev_round.is_empty();
                    if !cands.is_empty() {
                        // 事件帧快照：优先复用本帧抽帧结果，未命中 stride 则现编
                        let snap = match ev_snapshot.as_ref() {
                            Some(j) if !j.is_empty() => j.clone(),
                            _ => ls_analyzer::evidence::encode_jpeg_bgr(
                                &frame.data,
                                frame.width,
                                frame.height,
                            )
                            .unwrap_or_default()
                            .into(),
                        };
                        for cand in cands {
                            let bounds = tracked_box(cand.track_id);
                            let overlay = detection_overlay(
                                frame.width,
                                frame.height,
                                bounds,
                                cand.zone_id
                                    .and_then(|id| policy.zones.iter().find(|zone| zone.id == id)),
                                pipe.last_tracks()
                                    .iter()
                                    .find(|track| track.id == cand.track_id)
                                    .map(|track| {
                                        serde_json::json!({
                                            "person_confidence": track.confidence,
                                            "occluded": track.occluded,
                                            "coat_diagnostic": pipe.ppe_readings().iter().find(|reading| reading.track_id == track.id).map(|reading| reading.observation.coat_diagnostic),
                                        })
                                    }),
                            );
                            match sink.record_located(
                                &cand,
                                Some(&snap),
                                Some(review_dispatch(dispatch_now)),
                                bounds,
                                overlay.as_deref(),
                                None,
                            ) {
                                Ok(Some(eid)) => {
                                    if video_file {
                                        alert_events += 1;
                                    }
                                    spawn_finalize_at(
                                        &st,
                                        &evidence,
                                        eid,
                                        recorder.as_ref(),
                                        captured.timestamp,
                                    );
                                    if let Some(track) = pipe
                                        .last_tracks()
                                        .iter()
                                        .find(|track| track.id == cand.track_id && !track.occluded)
                                    {
                                        crate::local_face::identify_event(
                                            &st,
                                            &store,
                                            crate::local_face::MatchTarget::Event(eid),
                                            cfg.camera_id,
                                            track.bbox,
                                            &snap,
                                        );
                                    }
                                    ev_round.push((eid, cand));
                                }
                                Ok(None) => {} // 去重命中
                                Err(e) => crate::logger::error(&format!(
                                    "[ls-worker] cam-{} 事件落地失败: {e}",
                                    cfg.camera_id
                                )),
                            }
                        }
                        ev_snapshot = Some(snap);
                    }
                    if mode == "cascade" {
                        keep_geometry_local(&store, &sink, &mut ev_round, cascade_suppress);
                        let tracks = pipe.last_tracks();
                        reviewed_tracks.retain(|id| pipe.can_resume_track(*id));
                        let gray = |track: &ls_analyzer::pipeline::LiveTrack| {
                            !motion_skip
                                && !track.occluded
                                && crate::detect::cascade_should_review(
                                    &dcfg,
                                    1,
                                    track.confidence,
                                    false,
                                )
                        };
                        let mut groups = group_events(ev_round);
                        if groups.is_empty() && last_vlm.is_none_or(|t| t.elapsed() >= vlm_interval)
                        {
                            if let Some(target) = tracks
                                .iter()
                                .find(|track| gray(track) && !reviewed_tracks.contains(&track.id))
                            {
                                groups.insert(target.id, Vec::new());
                            }
                        }
                        if !groups.is_empty() {
                            last_vlm = Some(Instant::now());
                            let jpeg = ev_snapshot
                                .filter(|jpeg| !jpeg.is_empty())
                                .or_else(|| {
                                    ls_analyzer::evidence::encode_jpeg_bgr(
                                        &frame.data,
                                        frame.width,
                                        frame.height,
                                    )
                                    .ok()
                                    .map(Bytes::from)
                                })
                                .unwrap_or_default();
                            for (track_id, events) in groups {
                                let track = tracks
                                    .iter()
                                    .find(|track| track.id == track_id && !track.occluded);
                                if dcfg.trigger == "persons" && !track.is_some_and(gray) {
                                    finish_cascade_events(
                                        &store,
                                        &sink,
                                        &events,
                                        cascade_suppress,
                                        &serde_json::json!({"status":"unreviewed","reason":"trigger_not_met"}),
                                    );
                                    continue;
                                }
                                reviewed_tracks.insert(track_id);
                                submit_cascade_review(
                                    &store,
                                    &sink,
                                    CascadeReview {
                                        camera_id: cid,
                                        cfg: dcfg.clone(),
                                        jpeg: jpeg.clone(),
                                        bounds: track.map(|track| track.bbox),
                                        track_scope: (track_id > 0)
                                            .then_some((review_source, track_id)),
                                        detected_people: dets.len(),
                                        ev_round: events,
                                        suppress: cascade_suppress,
                                        evidence: Some(Arc::clone(&evidence)),
                                        evidence_key_prefix: format!(
                                            "vlmc:{}:{track_id}",
                                            frame.index
                                        ),
                                    },
                                );
                            }
                        }
                    } else if let (true, Some(jpeg)) = (vlm_cfg.enabled, ev_snapshot.as_ref()) {
                        let peak = dets
                            .iter()
                            .map(|detection| detection.score)
                            .fold(0.0, f32::max);
                        if let Some(sequence) = api_window.observe(
                            visual_scan::Sample {
                                at: episode_clock,
                                index: frame.index,
                                timestamp: &ts,
                                jpeg,
                                people: dets.len(),
                                score: peak,
                            },
                            vlm_interval,
                        ) {
                            alert_events += scanner.review(
                                sequence,
                                &mut api_counts,
                                video_file.then_some(&handle.stop),
                            );
                        }
                    }
                    if let Ok(mut metrics) = handle.performance.lock() {
                        metrics.record(FrameTiming {
                            read_wait: received.saturating_duration_since(read_started),
                            queue_wait: received.saturating_duration_since(captured.arrived),
                            analysis_age: analyzed.saturating_duration_since(captured.arrived),
                            overwritten: captured.overwritten,
                            jpeg: jpeg_elapsed,
                            detection: detection_elapsed,
                            rules: rules_elapsed,
                            ort: inference.run,
                            directml_wait: inference.directml_wait,
                            vulkan: (inference.vulkan_calls > 0).then_some(inference.vulkan_run),
                            vulkan_first: inference.vulkan_first_run,
                            vulkan_wait: (inference.vulkan_calls > 0)
                                .then_some(inference.vulkan_wait),
                            gpu_queue: (inference.vulkan_calls > 0 || inference.directml_calls > 0)
                                .then_some(inference.vulkan_wait + inference.directml_wait),
                            person_ppe: pipe
                                .ppe_elapsed()
                                .filter(|_| !motion_skip)
                                .map(|ppe| detection_elapsed + ppe),
                            ppe: if motion_skip {
                                Default::default()
                            } else {
                                pipe.ppe_timings()
                            },
                            analysis: analysis_elapsed,
                            persistence: rules_hit.then(|| received.elapsed()),
                            inferred: inference.calls > 0,
                            directml_calls: inference.directml_calls,
                            vulkan_calls: inference.vulkan_calls,
                        });
                    }
                }
                Ok(None) => {
                    stream_ended = true;
                    break;
                }
                Err(e) => {
                    crate::logger::error(&format!(
                        "[ls-worker] cam-{} 读帧失败: {e}",
                        cfg.camera_id
                    ));
                    break;
                }
            }
        }
        let file_exit_ok = reader.file_exit_ok();
        drop(reader);
        drop(recorder); // A pending original clip holds its own session reference.
        if handle.stop.load(Ordering::SeqCst) {
            break;
        }
        if vlm_cfg.enabled && video_file && stream_ended {
            if let Some(sequence) = api_window.finish() {
                alert_events += scanner.review(sequence, &mut api_counts, Some(&handle.stop));
            }
        } else {
            api_window.discard();
        }
        let vlm_failed = vlm_cfg.enabled
            && (api_counts.attempted > api_counts.succeeded
                || api_counts.preparation_failed > 0
                || api_counts.budget_skipped > 0);
        let file_completed = cfg.spec.type_ == "file"
            && !cfg.spec.file_loop
            && running_marked
            && stream_ended
            && file_exit_ok
            && checked_frames > 0
            && failed_frames == 0
            && ppe_failed_frames == 0
            && pose_failed_frames == 0
            && !vlm_failed;
        evidence.flush(); // Release the old session before any reconnect/backoff.
        if cfg.spec.type_ == "file" && !cfg.spec.file_loop {
            exit_status = if file_completed {
                "completed"
            } else if exit_status == "gpu_paused" {
                "gpu_paused"
            } else {
                "error"
            };
            break;
        }
        if let Ok(mut metrics) = handle.performance.lock() {
            metrics.reconnect();
        }
        if input_kind != "main" {
            use_main_stream = true;
            reconnect.good_since = None;
            continue;
        }
        use_main_stream = false;
        if !after_failure(&mut reconnect, "画面流中断") {
            exit_status = "error";
            break;
        }
        if !sleep_interruptible(&handle.stop, restart_backoff(reconnect.attempts)) {
            break;
        }
    }
    evidence.flush();
    episodes.interrupt(&store, &sink, cid, &crate::util::iso_now());
    if video_file
        && (checked_frames > 0
            || failed_frames > 0
            || exit_status == "error"
            || exit_status == "gpu_paused")
    {
        let outcome = match exit_status {
            "completed" => "检查完成",
            "gpu_paused" => "检查失败（GPU 不可用，已暂停）",
            "error" => "检查异常",
            _ => "检查已停止",
        };
        let person_state = if failed_frames > 0 {
            "failed"
        } else if checked_frames > 0 {
            "ok"
        } else {
            "skipped"
        };
        let ppe_state = if !ppe_required {
            "skipped"
        } else if ppe_failed_frames > 0 {
            "failed"
        } else if ppe_executed_frames > 0 || person_frames == 0 {
            "ok"
        } else {
            "skipped"
        };
        let pose_needed = mode != "api"
            && policy
                .rules
                .iter()
                .any(|r| r.enabled && r.behavior == "person_fall");
        let pose_state = if !pose_needed {
            "skipped"
        } else if pose_failed_frames > 0 {
            "failed"
        } else {
            "ok"
        };
        let vlm_state = if !vlm_cfg.enabled {
            "skipped"
        } else if api_counts.attempted > api_counts.succeeded
            || api_counts.preparation_failed > 0
            || api_counts.budget_skipped > 0
        {
            "partial"
        } else {
            "ok"
        };
        let enabled_rules = policy.rules.iter().filter(|rule| rule.enabled).count();
        let mut detail = format!(
            "视频{outcome}。已处理 {checked_frames} 帧，{person_frames} 帧检出人员，{failed_frames} 帧人员推理失败，{ppe_failed_frames} 帧 PPE 推理失败，{pose_failed_frames} 帧姿态推理失败，启用规则 {enabled_rules} 条，已记录规则和模型事件 {alert_events} 条。分项状态：人员={person_state}、PPE={ppe_state}、姿态={pose_state}、VLM={vlm_state}。"
        );
        if vlm_cfg.enabled {
            detail.push_str(&format!(
                " 视觉 API {} 次返回结果，{} 次发送后失败，{} 次准备失败未发送，{} 次因预算跳过。",
                api_counts.succeeded,
                api_counts.attempted - api_counts.succeeded,
                api_counts.preparation_failed,
                api_counts.budget_skipped
            ));
        }
        let finished = crate::util::iso_now();
        let latest = handle.latest_jpeg.lock().ok().and_then(|slot| slot.clone());
        let snapshot = latest.and_then(|frame| {
            sink.save_snapshot(cid, &finished, &frame.jpeg)
                .map_err(|error| {
                    crate::logger::warn(&format!("[ls-worker] cam-{cid} {error}"));
                })
                .ok()
        });
        if let Err(error) = store.add_check_event_with_digest(
            cid,
            "video_check",
            &detail,
            &finished,
            snapshot.as_ref().map(|image| image.path.as_str()),
            snapshot.as_ref().map(|image| image.sha256.as_str()),
        ) {
            if let Some(image) = snapshot {
                let _ = std::fs::remove_file(image.path);
            }
            crate::logger::error(&format!(
                "[ls-worker] cam-{cid} 无法保存视频检查记录: {error}"
            ));
        }
    }
    st.workers
        .remove_and_stop(Some(&store), cid, Some(&handle), exit_status);
}

// ---------------------------------------------------------------------------
// RA1.3：folder worker（扫描登记 → folder_images；识别推理 RA2）
// 对齐 Python FolderWorker 的调度语义（轮询 + wake 即扫 + 目录缺失 error 重试
// + stop → stopped）；识别字段如实 0 占位——Python 侧本就声明「folder 源暂不
// 在 Rust 数据面支持范围」（pipeline.py:674），RA2 引图像解码依赖后补推理。
// ---------------------------------------------------------------------------

/// UNIX 秒 → 本地时区 ISO "YYYY-MM-DDTHH:MM:SS"（彻底消除与全站 8 小时时区撕裂）。
fn iso_secs(secs: u64) -> String {
    ls_core::time::local_iso_from_unix(secs as i64)
}

/// 可中断等待：stop → false；wake → true（提前醒，调用方消费标志）。
fn sleep_interruptible_wake(stop: &AtomicBool, wake: &AtomicBool, d: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + d;
    while std::time::Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        if wake.load(Ordering::SeqCst) {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    !stop.load(Ordering::SeqCst)
}

fn folder_loop(st: Shared, cfg: WorkerConfig, handle: Arc<WorkerHandle>) {
    ls_infer::ort_session::set_thread_gpu_priority(ls_infer::ort_session::GpuPriority::Background);
    let Ok(store) = ls_store::Store::open(&st.db_path) else {
        st.workers
            .remove_and_stop(None, cfg.camera_id, Some(&handle), "error");
        return;
    };
    if st
        .workers
        .with_current(cfg.camera_id, &handle, || {
            store.set_camera_status(cfg.camera_id, "starting")
        })
        .is_none()
    {
        return;
    }
    let root = PathBuf::from(cfg.spec.source.trim());
    let interval = env_f64("LS_FOLDER_POLL_S", 3.0).max(0.5);
    let scan_cfg = ls_ingest::folder::FolderScanConfig::default();
    let internal = Some(PathBuf::from(&st.data_dir)); // 截图/视频数据目录不入库
                                                      // UX2：检测模式解析（default=跟随全局 / rust=仅本地 / vlm=仅 API / cascade=协作）
    let dcfg = crate::detect::DetectCfg::for_role(&store, Path::new(&st.data_dir), "verifier");
    let mode = crate::detect::effective_mode(&cfg.analyzer, &dcfg.mode);
    let cascade_suppress = mode == "cascade" && dcfg.on_negative == "suppress";
    let mut vlm_cfg = dcfg.to_vlm_cfg();
    // UX2：per-camera 覆盖（analyzer=vlm）在全局 mode=local 时也必须生效
    vlm_cfg.enabled = mode == "api" && dcfg.compliance_ok();
    let review_interval = std::time::Duration::from_secs(
        (60f64 / env_f64("LS_VLM_MAX_PER_MIN", 6.0).max(0.1)).round() as u64,
    );
    let mut last_review: Option<std::time::Instant> = None; // 首图即可复核（无下溢 panic）
    let mut marked: Option<String> = None;
    let mut set_status = |v: &str| {
        if marked.as_deref() != Some(v) {
            let _ = st.workers.with_current(cfg.camera_id, &handle, || {
                store.set_camera_status(cfg.camera_id, v)
            });
            marked = Some(v.into());
        }
    };
    // RA2 反思修正：识别器/管件在循环外构造一次——此前在 loop 体内，
    // 每 tick（3s）都重新加载 YOLO 模型（数百 ms 级开销 × 每 3s）
    let Some(mut detector) = worker_detector(&st, &store, &cfg, &handle) else {
        return;
    };
    let api_prompt = crate::vlm::monitor_prompt(&dcfg.effective_prompt());
    let mut ppe_runner = if vlm_cfg.enabled {
        None
    } else {
        match load_worker_ppe(&st, &cfg, &handle) {
            Ok(runner) => runner,
            Err(err) => {
                fail_ppe_init(&st, &store, &cfg, &handle, &err);
                return;
            }
        }
    };
    let mut policy = cfg.policy.clone();
    let sink = EventSink::new(Arc::clone(&st)).use_cascade(mode != "local");
    let provenance = provenance::Inputs::new(
        &cfg,
        &st.version,
        &mode,
        &api_prompt,
        handle.ppe_loaded.get() == Some(&true),
    );
    provenance.update(&sink, &policy);
    loop {
        if handle.stop.load(Ordering::SeqCst) {
            break;
        }
        handle.wake.store(false, Ordering::SeqCst); // 消费上一轮唤醒
        if let Some((revision, updated)) =
            changed_camera_policy(&st, &store, cfg.camera_id, &handle)
        {
            policy = updated;
            provenance.update(&sink, &policy);
            handle
                .applied_policy_revision
                .store(revision, Ordering::Release);
        }
        if !root.is_dir() {
            set_status("error"); // Python：目录缺失 → error 状态持续重试
            if !sleep_interruptible_wake(
                &handle.stop,
                &handle.wake,
                std::time::Duration::from_secs_f64(interval.max(5.0)),
            ) {
                break;
            }
            continue;
        }
        set_status("running");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        let cands = ls_ingest::folder::scan_candidates(&root, &scan_cfg, now, internal.as_deref());
        let max_per_tick = env_f64("LS_FOLDER_MAX_PER_TICK", 20.0).max(1.0) as usize;
        let mut scanned = 0usize;
        // LS-043 修复饥饿：不再对全量 cands 截断 `.take(max_per_tick)`（此前目录 >20 张图时
        // 前 20 张已处理图占满名额，第 21 张及更早图片永久不会被扫描），改为仅实际新识别满额后 break。
        for c in cands.iter() {
            if handle.stop.load(Ordering::SeqCst) || scanned >= max_per_tick {
                break;
            }
            if let Some((revision, updated)) =
                changed_camera_policy(&st, &store, cfg.camera_id, &handle)
            {
                policy = updated;
                handle
                    .applied_policy_revision
                    .store(revision, Ordering::Release);
            }
            let ts = iso_secs(c.mtime_s as u64); // Python：ts=文件 mtime
            let processed_ts = iso_secs(now as u64);
            let name = c.path.file_name().map(|n| n.to_string_lossy().into_owned());
            let mtime_ns = (c.mtime_s * 1e9) as i64;
            let path_s = c.path.to_string_lossy().into_owned();
            // 先幂等登记（唯一键 camera_id,path）——失败不阻断本轮其它图片
            let iid = match store.add_folder_image(
                cfg.camera_id,
                &path_s,
                name.as_deref(),
                mtime_ns,
                c.size as i64,
                &ts,
                &processed_ts,
                None,
                None,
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
            ) {
                Ok(id) => id,
                Err(e) => {
                    crate::logger::error(&format!(
                        "[ls-folder] cam-{} 登记失败 {}: {e}",
                        cfg.camera_id,
                        c.path.display()
                    ));
                    continue;
                }
            };
            // 已识别过的行跳过（width 非空 = 跑过识别；RA1.3 占位行 width=NULL
            // 会被真值回填）——唯一键幂等 + 此判据防重复解码/重复建事件
            if let Ok(Some(row)) = store.folder_image(iid) {
                if row.width.is_some() {
                    continue;
                }
            }
            // 单图解码 → BGR 1280x720（ffmpeg；中文路径安全）
            let (bgr, w, h) = match ls_ingest::decode_image(&c.path, 1280, 720) {
                Ok(v) => v,
                Err(e) => {
                    let _ = store.update_folder_image_analysis(
                        iid,
                        0,
                        0,
                        0,
                        0,
                        0,
                        0,
                        "[]",
                        "[]",
                        false,
                        false,
                        None,
                        Some(&format!("无法解码（损坏或非图片文件）: {e}")),
                        &processed_ts,
                    );
                    continue;
                }
            };
            let frame = ls_ingest::Frame {
                width: w,
                height: h,
                data: bgr,
                index: 0,
            };
            if !cfg.detector.use_gpu
                && !st
                    .compute
                    .allow_cpu_for(&format!("camera:{}", cfg.camera_id))
            {
                st.workers.remove_and_stop(
                    Some(&store),
                    cfg.camera_id,
                    Some(&handle),
                    "gpu_paused",
                );
                return;
            }
            let bgr = frame.data.as_slice();
            // RA5：外部联网 VLM 判定路径（LS_ANALYZER_BACKEND=vlm + LS_VLM_*）——
            // 解码后单图交外部模型，persons/violations 真值回填+事件；失败降级
            // 如实落 error（绝不误报）。与 YOLO 路径互斥，continue 隔离。
            if vlm_cfg.enabled {
                let local_count = match detector.try_detect(&frame) {
                    Ok(dets) => dets.len(),
                    Err(error) => {
                        crate::logger::error(&format!(
                            "[ls-folder] cam-{} 人员推理失败: {error}",
                            cfg.camera_id
                        ));
                        if cfg.detector.use_gpu {
                            let reason = format!(
                                "运行中 GPU 推理失败（已暂停文件夹扫描，未标记已完成）：{error}"
                            );
                            st.compute.mark_paused(
                                format!("camera:{}", cfg.camera_id),
                                &cfg.spec.name,
                                &cfg.spec.type_,
                                &reason,
                                Some(format!("本轮已扫描 {scanned} 张，未检查图片保持待处理")),
                            );
                            let _ = st.events_tx.send(
                                serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":reason})
                                    .to_string(),
                            );
                            st.workers.remove_and_stop(
                                Some(&store),
                                cfg.camera_id,
                                Some(&handle),
                                "gpu_paused",
                            );
                            return;
                        }
                        let _ = store.set_folder_image_error(
                            iid,
                            "本地人员检测失败，请检查所选人员模型（保持待重试）",
                            &processed_ts,
                        );
                        scanned += 1;
                        continue;
                    }
                };
                let mut jpeg = Vec::new();
                let verdict = if local_count == 0 {
                    Ok(
                        serde_json::json!({"persons":0,"no_ppe":0,"violations":[],"summary":"本地未检出人员，跳过 API"}),
                    )
                } else {
                    let Some(slot) = crate::vlm::ReviewSlot::acquire_for_file(&handle.stop) else {
                        break; // Preserve the pending row so a later scan may finish it.
                    };
                    if !dcfg.still_authorized(&store, Path::new(&st.data_dir), cfg.camera_id, "api")
                    {
                        Err("视觉接入已变更，请重新检查".into())
                    } else if crate::detect::usage_today(&store, &dcfg).exhausted() {
                        Err("今日视觉调用已达设置的预算".into())
                    } else {
                        jpeg =
                            ls_analyzer::evidence::encode_jpeg_bgr(bgr, w, h).unwrap_or_default();
                        if jpeg.is_empty() {
                            Err("JPEG 编码失败".into())
                        } else {
                            crate::vlm::prepare_visual(
                                &slot,
                                &vlm_cfg,
                                &api_prompt,
                                std::slice::from_ref(&jpeg),
                            )
                            .and_then(|prepared| {
                                if crate::detect::usage_try_consume(&store, &dcfg, true).0 {
                                    return Err("今日视觉调用已达设置的预算".into());
                                }
                                prepared.verdict()
                            })
                            .map(|mut result| {
                                crate::vlm::limit_to_local_people(&mut result, local_count);
                                result
                            })
                        }
                    }
                };
                match verdict {
                    Ok(v) => {
                        let persons = v["persons"].as_i64().unwrap_or(0);
                        let violations: Vec<String> = v["violations"]
                            .as_array()
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let no_ppe = v["no_ppe"].as_i64().unwrap_or(0);
                        let wearing_coat = v["wearing_coat"].as_i64().unwrap_or(0);
                        let key = persons > 0;
                        let violation = !violations.is_empty();
                        let (snapshot_path, snapshot_jpeg) = if violation {
                            let snap_dir = PathBuf::from(&st.data_dir).join("snapshots");
                            let snap_path = snap_dir.join(format!("folder_{iid}.jpg"));
                            if !jpeg.is_empty()
                                && crate::storage::write_evidence_jpeg(&st, &snap_path, &jpeg)
                                    .is_ok()
                            {
                                (Some(snap_path.to_string_lossy().into_owned()), Some(jpeg))
                            } else {
                                (None, None)
                            }
                        } else {
                            (None, None)
                        };
                        // verdict 全量存 zones 列（诊断：summary+计数字段）
                        let zones_json = v.to_string();
                        let violations_json =
                            serde_json::to_string(&violations).unwrap_or_else(|_| "[]".into());
                        let _ = store.update_folder_image_analysis(
                            iid,
                            w as i64,
                            h as i64,
                            persons,
                            persons,
                            no_ppe,
                            wearing_coat,
                            &zones_json,
                            &violations_json,
                            key,
                            violation,
                            snapshot_path.as_deref(),
                            None,
                            &processed_ts,
                        );
                        if violation {
                            for behavior in &violations {
                                let behavior = if behavior == "no_ppe" {
                                    "enter_no_ppe"
                                } else {
                                    behavior.as_str()
                                };
                                let cand = ls_analyzer::pipeline::Candidate {
                                    camera_id: cfg.camera_id,
                                    zone_id: None,
                                    behavior: behavior.into(),
                                    level: 2,
                                    track_id: 0,
                                    detail: format!(
                                        "AI 精判：图片检出 {}（{} 人，未穿服 {}）— {}",
                                        ls_dispatch::type_text(behavior),
                                        persons,
                                        no_ppe,
                                        v["summary"].as_str().unwrap_or("")
                                    ),
                                    ts_iso: processed_ts.clone(),
                                    evidence_key: format!("folder:{iid}:{behavior}"),
                                };
                                if let Ok(Some(veid)) = sink.record(&cand, snapshot_jpeg.as_deref())
                                {
                                    let _ = store.set_event_vision_source(
                                        veid,
                                        &vlm_cfg.model,
                                        &crate::util::sha256_hex(api_prompt.as_bytes()),
                                    );
                                    let _ = store.set_folder_image_event(iid, veid);
                                }
                            }
                        }
                    }
                    Err(e) => {
                        let _ = store.set_folder_image_error(
                            iid,
                            &format!("VLM 判定失败（未标完成，保持待重试）: {e}"),
                            &processed_ts,
                        );
                    }
                }
                scanned += 1;
                continue;
            }
            let mut dets = match detector.try_detect(&frame) {
                Ok(dets) => dets,
                Err(error) => {
                    crate::logger::error(&format!(
                        "[ls-folder] cam-{} 人员推理失败: {error}",
                        cfg.camera_id
                    ));
                    if cfg.detector.use_gpu {
                        let reason = format!(
                            "运行中 GPU 推理失败（已暂停文件夹扫描，未标记已完成）：{error}"
                        );
                        st.compute.mark_paused(
                            format!("camera:{}", cfg.camera_id),
                            &cfg.spec.name,
                            &cfg.spec.type_,
                            &reason,
                            Some(format!("本轮已扫描 {scanned} 张，未检查图片保持待处理")),
                        );
                        let _ = st.events_tx.send(
                            serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":reason})
                                .to_string(),
                        );
                        st.workers.remove_and_stop(
                            Some(&store),
                            cfg.camera_id,
                            Some(&handle),
                            "gpu_paused",
                        );
                        return;
                    }
                    let _ = store.set_folder_image_error(
                        iid,
                        "人员推理失败，请检查所选模型与诊断日志（保持待重试）",
                        &processed_ts,
                    );
                    scanned += 1;
                    continue;
                }
            };
            let mut unmasked = std::collections::HashSet::new();
            let mut ppe_observations = Vec::new();
            // PPE 级联：逐人框判定（LS-043：空图 0 人跳过 PPE 推理节省算力）
            if !dets.is_empty() {
                if let Some(runner) = ppe_runner.as_mut() {
                    let boxes: Vec<[f32; 4]> = dets.iter().map(|d| d.box_).collect();
                    ppe_observations = runner.observations(bgr, w, h, &boxes);
                    if let Some(ppe_err) = runner.last_error() {
                        crate::logger::error(&format!(
                            "[ls-folder] cam-{} PPE 推理失败: {ppe_err}",
                            cfg.camera_id
                        ));
                        if cfg.detector.use_gpu
                            && !crate::compute::is_model_format_or_contract_error(ppe_err)
                        {
                            let reason = format!(
                                "运行中 PPE GPU 推理失败（已暂停文件夹扫描，未标记完成）：{ppe_err}"
                            );
                            st.compute.mark_paused(
                                format!("camera:{}", cfg.camera_id),
                                &cfg.spec.name,
                                &cfg.spec.type_,
                                &reason,
                                Some(format!("本轮已扫描 {scanned} 张，未检查图片保持待处理")),
                            );
                            let _ = st.events_tx.send(
                                serde_json::json!({"op":"gpu_paused","camera_id":cfg.camera_id,"reason":reason})
                                    .to_string(),
                            );
                            st.workers.remove_and_stop(
                                Some(&store),
                                cfg.camera_id,
                                Some(&handle),
                                "gpu_paused",
                            );
                            return;
                        }
                        let _ = store.set_folder_image_error(
                            iid,
                            &format!("PPE 推理失败（未标完成，保持待重试）：{ppe_err}"),
                            &processed_ts,
                        );
                        scanned += 1;
                        continue;
                    }
                    for (index, (d, observation)) in
                        dets.iter_mut().zip(&ppe_observations).enumerate()
                    {
                        d.ppe = observation.coat;
                        if observation.mask == ls_analyzer::pipeline::PpeStatus::NoPpe {
                            unmasked.insert(index);
                        }
                    }
                }
            }
            let cid = cfg.camera_id;
            let audit_frame = crate::spatial::AuditFrame {
                data_dir: &st.data_dir,
                jpeg: None,
                pixels: Some((bgr, w, h)),
            };
            let uncoated: HashSet<_> = dets
                .iter()
                .enumerate()
                .filter_map(|(index, det)| {
                    (det.ppe == ls_analyzer::pipeline::PpeStatus::NoPpe
                        && !policy.spatial.suppress_with_evidence(
                            &store,
                            cid,
                            "enter_no_ppe",
                            det.box_,
                            &processed_ts,
                            Some(&audit_frame),
                        ))
                    .then_some(index)
                })
                .collect();
            unmasked.retain(|&index| {
                !policy.spatial.suppress_with_evidence(
                    &store,
                    cid,
                    "no_mask",
                    dets[index].box_,
                    &processed_ts,
                    Some(&audit_frame),
                )
            });
            // 照片按与视频相同的区域锚点判定；单帧没有历史在场状态。
            let mut zone_hits: Vec<serde_json::Value> = Vec::new();
            let mut in_zone_ids: std::collections::HashSet<usize> = Default::default();
            let ppe_no = dets
                .iter()
                .filter(|d| d.ppe == ls_analyzer::pipeline::PpeStatus::NoPpe)
                .count() as i64;
            let ppe_wearing = dets
                .iter()
                .filter(|d| d.ppe == ls_analyzer::pipeline::PpeStatus::Wearing)
                .count() as i64;
            let mut violations: Vec<String> = Vec::new();
            let mut occupancy = std::collections::HashMap::new();
            let mut zone_members = std::collections::HashMap::<_, HashSet<_>>::new();
            for z in &policy.zones {
                let mut zone_person = 0i64;
                let mut zone_no = 0i64;
                let mut zone_wear = 0i64;
                for (di, d) in dets.iter().enumerate() {
                    if z.spatial.observe(&z.points, d.box_) == Some(true) {
                        zone_person += 1;
                        in_zone_ids.insert(di);
                        zone_members.entry(z.id).or_default().insert(di);
                        match d.ppe {
                            ls_analyzer::pipeline::PpeStatus::NoPpe => {
                                zone_no += 1;
                            }
                            ls_analyzer::pipeline::PpeStatus::Wearing => {
                                zone_wear += 1;
                            }
                            ls_analyzer::pipeline::PpeStatus::Unknown => {}
                        }
                    }
                }
                if zone_person > 0 {
                    occupancy.insert(z.id, zone_person);
                    zone_hits.push(serde_json::json!({
                        "zone_id": z.id, "name": z.name,
                        "persons": zone_person, "no": zone_no, "wearing": zone_wear,
                    }));
                }
            }
            let persons = dets.len() as i64;
            let in_zone = in_zone_ids.len() as i64;
            if !uncoated.is_empty() {
                violations.push("enter_no_ppe".into());
            }
            if !unmasked.is_empty() {
                violations.push("no_mask".into());
            }
            let mut matches = Vec::new();
            let scoped_matrix: HashSet<_> = policy
                .lab
                .ppe_policies
                .iter()
                .filter_map(|matrix| matrix.zone_id)
                .filter_map(|id| zone_members.get(&id))
                .flatten()
                .copied()
                .collect();
            for rule in &policy.rules {
                if !ls_analyzer::pipeline::rule_active_at(rule, &processed_ts, &policy.calendar) {
                    continue;
                }
                let zone_id = (rule.zone_id != 0).then_some(rule.zone_id);
                let count = zone_id.map_or(persons, |id| occupancy.get(&id).copied().unwrap_or(0));
                if rule.behavior == "ppe_policy" {
                    let Some(matrix) = policy
                        .lab
                        .ppe_policies
                        .iter()
                        .find(|matrix| matrix.zone_id == zone_id)
                    else {
                        continue;
                    };
                    let members = zone_id.and_then(|id| zone_members.get(&id));
                    for (index, &observation) in ppe_observations.iter().enumerate() {
                        let in_scope = zone_id.map_or_else(
                            || !scoped_matrix.contains(&index),
                            |_| members.is_some_and(|people| people.contains(&index)),
                        );
                        if in_scope
                            && ls_analyzer::lab_rules::evaluate_ppe_policy(matrix, observation).0
                                == ls_analyzer::pipeline::PpeStatus::NoPpe
                            && !policy.spatial.suppress_with_evidence(
                                &store,
                                cid,
                                "ppe_policy",
                                dets[index].box_,
                                &processed_ts,
                                Some(&audit_frame),
                            )
                        {
                            matches.push((rule, zone_id, 1, Some(index)));
                        }
                    }
                    continue;
                }
                let hits = match rule.behavior.as_str() {
                    "enter_no_ppe" => &uncoated,
                    "no_mask" => &unmasked,
                    "occupancy_over" if rule.threshold >= 0 && count > rule.threshold => {
                        matches.push((rule, zone_id, count, None));
                        continue;
                    }
                    _ => continue,
                };
                let members = zone_id.and_then(|id| zone_members.get(&id));
                let mut targets = hits.iter().copied().filter(|index| {
                    zone_id.is_none()
                        && (rule.behavior != "enter_no_ppe" || in_zone_ids.contains(index))
                        || members.is_some_and(|people| people.contains(index))
                });
                if mode == "cascade" {
                    matches.extend(targets.map(|index| (rule, zone_id, 1, Some(index))));
                } else if let Some(first) = targets.next() {
                    matches.push((
                        rule,
                        zone_id,
                        count,
                        targets.next().is_none().then_some(first),
                    ));
                }
            }
            for (rule, _, _, _) in &matches {
                violations.push(rule.behavior.clone());
            }
            violations.sort();
            violations.dedup();
            let key = persons > 0;
            let violation = !violations.is_empty();
            // 违规快照：从解码帧现编 JPEG（q80，与事件截图同口径），落盘
            // data/snapshots 且保留字节供 EventSink 入库（绝对路径入 DB 与 Python 同口径）
            let (snapshot_path, snapshot_jpeg) = if violation {
                let snap_dir = PathBuf::from(&st.data_dir).join("snapshots");
                let snap_path = snap_dir.join(format!("folder_{iid}.jpg"));
                let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(bgr, w, h).unwrap_or_default();
                if !jpeg.is_empty()
                    && crate::storage::write_evidence_jpeg(&st, &snap_path, &jpeg).is_ok()
                {
                    (Some(snap_path.to_string_lossy().into_owned()), Some(jpeg))
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
            let zones_json = serde_json::to_string(&zone_hits).unwrap_or_else(|_| "[]".into());
            let violations_json =
                serde_json::to_string(&violations).unwrap_or_else(|_| "[]".into());
            let _ = store.update_folder_image_analysis(
                iid,
                w as i64,
                h as i64,
                persons,
                in_zone,
                ppe_no,
                ppe_wearing,
                &zones_json,
                &violations_json,
                key,
                violation,
                snapshot_path.as_deref(),
                None,
                &processed_ts,
            );
            // 违规 → 事件（走 EventSink：入库 + WS 广播 + MQTT + 首发派发）
            // UX2 cascade：suppress 策略下先不派发，VLM 复核后放行/抑制
            let dispatch_now = !cascade_suppress;
            let mut ev_round: Vec<(i64, ls_analyzer::pipeline::Candidate)> = Vec::new();
            for (rule, zone_id, count, target_index) in matches {
                let zone = policy.zones.iter().find(|zone| Some(zone.id) == zone_id);
                let behavior = &rule.behavior;
                let target = target_index.map(|index| dets[index].box_);
                let cand = ls_analyzer::pipeline::Candidate {
                    camera_id: cfg.camera_id,
                    zone_id,
                    behavior: behavior.clone(),
                    level: if rule.level > 0 { rule.level } else { 2 },
                    track_id: target_index
                        .filter(|_| mode == "cascade" || behavior == "ppe_policy")
                        .map_or(0, |index| index as i64 + 1),
                    // UX（2026-11-21 用户实测反馈）：detail 人话化——
                    // 文件名截短（原始名含长哈希后缀），行为名中文化
                    detail: format!(
                        "图片 {} 检测到 {} 人{}（{}）",
                        name.as_deref()
                            .unwrap_or("")
                            .split("_-_")
                            .next()
                            .unwrap_or(""),
                        count,
                        zone.map(|z| format!("，位于「{}」", z.name))
                            .unwrap_or_default(),
                        ls_dispatch::type_text(behavior)
                    ),
                    ts_iso: processed_ts.clone(),
                    evidence_key: format!("folder:{iid}:{}", rule.id),
                };
                let visual = target_index.map(|index| {
                    let det = &dets[index];
                    let ppe = ppe_observations.get(index).copied().unwrap_or_default();
                    serde_json::json!({"person_confidence": det.score, "coat": det.ppe, "mask": ppe.mask, "gloves": ppe.gloves, "goggles": ppe.goggles})
                });
                let overlay = detection_overlay(w, h, target, zone, visual);
                if let Ok(Some(eid)) = sink.record_located(
                    &cand,
                    snapshot_jpeg.as_deref(),
                    Some(review_dispatch(dispatch_now)),
                    target,
                    overlay.as_deref(),
                    None,
                ) {
                    let _ = store.set_folder_image_event(iid, eid);
                    ev_round.push((eid, cand));
                }
            }
            if mode == "cascade" {
                keep_geometry_local(&store, &sink, &mut ev_round, cascade_suppress);
                let gray = |score| crate::detect::cascade_should_review(&dcfg, 1, score, false);
                let mut groups = group_events(ev_round);
                if groups.is_empty() && last_review.is_none_or(|t| t.elapsed() >= review_interval) {
                    if let Some((index, _)) = dets
                        .iter()
                        .enumerate()
                        .filter(|(_, det)| gray(det.score))
                        .max_by(|(_, a), (_, b)| a.score.total_cmp(&b.score))
                    {
                        groups.insert(index as i64 + 1, Vec::new());
                    }
                }
                if !groups.is_empty() {
                    last_review = Some(Instant::now());
                    let jpeg = axum::body::Bytes::from(
                        snapshot_jpeg
                            .or_else(|| ls_analyzer::evidence::encode_jpeg_bgr(bgr, w, h).ok())
                            .unwrap_or_default(),
                    );
                    for (track_id, events) in groups {
                        let target = track_id
                            .checked_sub(1)
                            .and_then(|index| dets.get(index as usize));
                        if dcfg.trigger == "persons" && !target.is_some_and(|det| gray(det.score)) {
                            finish_cascade_events(
                                &store,
                                &sink,
                                &events,
                                cascade_suppress,
                                &serde_json::json!({"status":"unreviewed","reason":"trigger_not_met"}),
                            );
                            continue;
                        }
                        let bounds = target.map(|det| det.box_).filter(|bounds| {
                            !dets.iter().any(|other| {
                                other.box_ != *bounds
                                    && ls_analyzer::ppe::overlapping_people(*bounds, other.box_)
                            })
                        });
                        submit_cascade_review(
                            &store,
                            &sink,
                            CascadeReview {
                                camera_id: cfg.camera_id,
                                cfg: dcfg.clone(),
                                jpeg: jpeg.clone(),
                                bounds,
                                track_scope: None,
                                detected_people: dets.len(),
                                ev_round: events,
                                suppress: cascade_suppress,
                                evidence: None,
                                evidence_key_prefix: format!("vlmc-f:{iid}:{track_id}"),
                            },
                        );
                    }
                }
            }
            scanned += 1;
        }
        if !cands.is_empty() {
            println!(
                "[ls-folder] cam-{} 本轮 {} 候选，识别 {} 张（上限 {max_per_tick}）",
                cfg.camera_id,
                cands.len(),
                scanned
            );
        }
        let _ = scanned;
        if !sleep_interruptible_wake(
            &handle.stop,
            &handle.wake,
            std::time::Duration::from_secs_f64(interval),
        ) {
            break;
        }
    }
    st.workers
        .remove_and_stop(Some(&store), cfg.camera_id, Some(&handle), "stopped");
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::helpers::{seed_schema, test_state_custom};

    fn cand(cid: i64, key: &str) -> ls_analyzer::pipeline::Candidate {
        ls_analyzer::pipeline::Candidate {
            camera_id: cid,
            zone_id: None,
            behavior: "person_enter".into(),
            level: 2,
            track_id: 7,
            detail: "测试事件".into(),
            ts_iso: "2026-11-13T12:00:00+08:00".into(),
            evidence_key: key.into(),
        }
    }

    #[test]
    fn record_writes_snapshot_event_and_broadcasts() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        // Store::open 不跑迁移（schema 由 Python 侧拥有，ADR-0008）——先播种
        seed_schema(tmp.path().join("test.db").as_path());
        {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            s.add_camera_full("cam-1", "rtsp://x", "rtsp", "").unwrap();
        }
        let sink = EventSink::with_paths(
            st.clone(),
            SinkPaths::from_data_dir(tmp.path().to_str().unwrap()),
        );
        let mut rx = st.events_tx.subscribe();
        let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(&[110; 8 * 8 * 3], 8, 8).unwrap();
        let eid = sink
            .record(&cand(1, "cam:1:100"), Some(&jpeg))
            .unwrap()
            .expect("首条不应去重");
        // DB 行 + 截图文件
        let s = ls_store::Store::open(&st.db_path).unwrap();
        let row = s.event_by_id(eid).unwrap().expect("事件行存在");
        assert_eq!(row.type_, "person_enter");
        assert_eq!(row.track_id, 7);
        let snap = row.snapshot.expect("截图路径已入库");
        assert!(std::path::Path::new(&snap).is_file(), "截图文件真实存在");
        let saved = std::fs::read(&snap).unwrap();
        assert_eq!(saved, jpeg);
        assert_eq!(
            image::guess_format(&saved).unwrap(),
            image::ImageFormat::Jpeg
        );
        use sha2::{Digest, Sha256};
        assert_eq!(
            row.snapshot_sha256.as_deref(),
            Some(format!("{:x}", Sha256::digest(&saved)).as_str())
        );
        let jpeg = ls_jobs::media::snapshot_jpeg(std::path::Path::new(&snap)).unwrap();
        assert_eq!(
            image::guess_format(&jpeg).unwrap(),
            image::ImageFormat::Jpeg
        );
        // WS 广播行口径与 /api/events 一致（无绝对路径泄漏）
        let payload = rx.try_recv().unwrap();
        assert!(payload.contains("\"has_snapshot\":true"), "{payload}");
        assert!(!payload.contains(&snap), "绝对路径不外泄");
    }

    #[tokio::test]
    async fn event_stays_queryable_when_snapshot_exceeds_storage_quota() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store
            .add_camera_full("cam-1", "rtsp://fixture", "rtsp", "")
            .unwrap();
        store.setting_set("storage.max_total_mb", "256").unwrap();
        // Simulate an already-used data directory without creating production data.
        let filler = tmp.path().join("existing-evidence.bin");
        std::fs::File::create(&filler)
            .unwrap()
            .set_len(192 * 1024 * 1024)
            .unwrap();
        let st = test_state_custom(
            db.to_str().unwrap(),
            "",
            false,
            tmp.path().to_str().unwrap(),
            true,
            "",
        );
        let sink = EventSink::new(st.clone());
        let mut rx = st.events_tx.subscribe();
        let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(&[110; 8 * 8 * 3], 8, 8).unwrap();
        let saved = sink
            .record(&cand(1, "over-quota"), Some(&jpeg))
            .unwrap()
            .unwrap();
        assert!(store
            .event_by_id(saved)
            .unwrap()
            .unwrap()
            .snapshot
            .is_none());
        assert!(rx.try_recv().unwrap().contains("\"has_snapshot\":false"));
        assert_eq!(
            std::fs::read_dir(tmp.path().join("snapshots"))
                .unwrap()
                .count(),
            0
        );
        assert_eq!(std::fs::metadata(filler).unwrap().len(), 192 * 1024 * 1024);
        let reply = crate::tests::helpers::req_hdr(
            &crate::build_router(st),
            "GET",
            "/api/storage",
            None,
            &[],
        )
        .await;
        assert_eq!(reply.status(), axum::http::StatusCode::OK);
        let usage = crate::tests::helpers::body_json(reply).await;
        assert_eq!(usage["evidence_writes_denied"], 1);
        assert_eq!(usage["last_evidence_denial"], "storage_quota");
    }

    #[test]
    fn record_dedups_on_evidence_key_behavior_track() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        seed_schema(tmp.path().join("test.db").as_path());
        {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            s.add_camera_full("cam-1", "rtsp://x", "rtsp", "").unwrap();
        }
        let sink = EventSink::with_paths(
            st.clone(),
            SinkPaths::from_data_dir(tmp.path().to_str().unwrap()),
        );
        sink.record(&cand(1, "cam:1:100"), None).unwrap().unwrap();
        let again = sink.record(&cand(1, "cam:1:100"), None).unwrap();
        assert!(again.is_none(), "同 key 重放应去重");
        let s = ls_store::Store::open(&st.db_path).unwrap();
        assert_eq!(s.count_events().unwrap(), 1, "去重后只有一条");
    }

    #[test]
    fn finalize_empty_frames_errors_without_touching_db() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        seed_schema(tmp.path().join("test.db").as_path());
        let s = ls_store::Store::open(&st.db_path).unwrap();
        let eid = s
            .add_event(&ls_store::NewEvent {
                camera_id: 1,
                type_: "person_enter",
                level: 2,
                track_id: 1,
                detail: "x",
                snapshot: None,
                ts: "2026-11-13T12:00:00+08:00",
            })
            .unwrap();
        let sink = EventSink::with_paths(
            st.clone(),
            SinkPaths::from_data_dir(tmp.path().to_str().unwrap()),
        );
        let err = sink
            .finalize(eid, &[] as &[Vec<u8>], 5.0, None)
            .unwrap_err();
        assert_eq!(err, "encode_failed");
        let s = ls_store::Store::open(&st.db_path).unwrap();
        assert!(s.event_by_id(eid).unwrap().unwrap().video.is_none());
    }

    #[test]
    fn finalize_reencoded_event_discards_partial_clip_and_reuses_budget() {
        if !ls_core::bin::available("ffmpeg") {
            eprintln!("skip: ffmpeg 不可用");
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let db = root.path().join("test.db");
        seed_schema(&db);
        let db = db.to_str().unwrap();
        let st = test_state_custom(db, "", false, root.path().to_str().unwrap(), true, "");
        let store = ls_store::Store::open(db).unwrap();
        store
            .add_camera_full("cam-1", "rtsp://fixture", "rtsp", "")
            .unwrap();
        store.setting_set("storage.max_total_mb", "256").unwrap();
        let sink = EventSink::new(st);
        let event = sink
            .record_ext(&cand(1, "clip-fixture"), None, false)
            .unwrap()
            .unwrap();
        assert!(store.start_event_recording(event).unwrap());
        let already_used: u64 = std::fs::read_dir(root.path())
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap())
            .filter(|meta| meta.is_file())
            .map(|meta| meta.len())
            .sum();
        let filler = std::fs::File::create(root.path().join("protected-fixture.bin")).unwrap();
        filler
            .set_len(192 * 1024 * 1024 - already_used - 80 * 1024)
            .unwrap();
        let mut seed = 109u32;
        let frames: Vec<_> = (0..20)
            .map(|_| {
                let bgr: Vec<u8> = (0..320 * 240 * 3)
                    .map(|_| {
                        seed ^= seed << 13;
                        seed ^= seed >> 17;
                        seed ^= seed << 5;
                        seed as u8
                    })
                    .collect();
                ls_analyzer::evidence::encode_jpeg_bgr(&bgr, 320, 240).unwrap()
            })
            .collect();
        assert_eq!(
            sink.finalize(event, &frames, 10.0, None),
            Err("storage_clip_limit")
        );
        assert!(store.event_by_id(event).unwrap().unwrap().video.is_none());
        let videos = root.path().join("videos");
        assert_eq!(std::fs::read_dir(&videos).unwrap().count(), 0);
        store.setting_set("storage.max_total_mb", "512").unwrap();
        sink.finalize(event, &frames, 10.0, None).unwrap();
        let row = store.event_by_id(event).unwrap().unwrap();
        let path = root.path().join(row.video.unwrap());
        let bytes = std::fs::read(path).unwrap();
        assert!(bytes.len() > 80 * 1024);
        assert_eq!(&bytes[4..8], b"ftyp");
        assert_eq!(
            store.event_recording(event).unwrap().unwrap().state,
            "reencoded"
        );
        assert_eq!(std::fs::read_dir(&videos).unwrap().count(), 1);
        println!(
            "partial clip discarded; same event saved {} bytes after quota increased",
            bytes.len()
        );
    }

    // ---- RA1.2：worker 生命周期 ----

    #[test]
    fn parse_polygon_ok() {
        let pts = super::parse_polygon("[[10,20],[30,40],[50,60]]").unwrap();
        assert_eq!(pts, vec![(10, 20), (30, 40), (50, 60)]);
        assert!(super::parse_polygon("not json").is_none());
        // <3 点过滤在 from_db 层（与管线 ZoneSpec 滤网一致），parse 只做形态解析
        assert_eq!(super::parse_polygon("[[1,2]]").unwrap().len(), 1);
    }

    #[test]
    fn worker_config_from_db_assembles_camera_zones_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        seed_schema(tmp.path().join("test.db").as_path());
        let s = ls_store::Store::open(&db).unwrap();
        let cid = s
            .add_camera_full("cam-1", "rtsp://10.0.0.5/stream", "rtsp", "")
            .unwrap();
        let zid = s
            .add_zone(cid, "桌面", "[[0,0],[100,0],[100,100]]")
            .unwrap();
        let rid = s
            .add_rule(
                cid,
                Some(zid),
                "person_enter",
                2,
                30,
                Some("08:00"),
                Some("18:00"),
                1,
                true,
            )
            .unwrap();
        s.conn()
            .execute(
                "UPDATE rules SET days_of_week='1,2,3,4,5' WHERE id=?",
                [rid],
            )
            .unwrap();
        let cfg = WorkerConfig::from_db(&s, cid).unwrap().expect("配置组装");
        assert_eq!(cfg.camera_id, cid);
        assert_eq!(cfg.spec.source, "rtsp://10.0.0.5/stream");
        assert_eq!(cfg.spec.analysis_fps, 5.0, "默认 LS_ANALYSIS_FPS=5.0");
        assert_eq!(cfg.policy.zones.len(), 1);
        assert_eq!(
            cfg.policy.zones[0].points,
            vec![(0, 0), (100, 0), (100, 100)]
        );
        assert_eq!(cfg.policy.rules.len(), 1);
        assert_eq!(
            cfg.policy.rules[0].weekdays, "1,2,3,4,5",
            "RA1.1 days_of_week 进 RuleSpec"
        );
        assert_eq!(cfg.policy.rules[0].zone_id, zid);
        assert_eq!(cfg.policy.rules[0].time_start, "08:00");
        assert_eq!(cfg.policy.calendar.len(), 0);
        assert!(cfg.detector.model_path.is_none(), "默认 NullDetector");
        // 不存在的相机 → None
        assert!(WorkerConfig::from_db(&s, 999).unwrap().is_none());
    }

    #[test]
    fn analysis_capacity_counts_a_stopping_admission_and_releases_after_exit() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        seed_schema(&path);
        let db = path.to_str().unwrap();
        let st = test_state_custom(db, "", false, tmp.path().to_str().unwrap(), true, "");
        let store = ls_store::Store::open(db).unwrap();
        let add = |name: &str| {
            store
                .conn_add_camera(name, tmp.path().to_str().unwrap(), "folder")
                .unwrap()
        };
        let first = add("stopping");
        let second = add("waiting");
        let slots = st
            .workers
            .worker_slots
            .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_ANALYSIS_WORKERS)));
        let dummy = Arc::clone(slots)
            .try_acquire_many_owned((MAX_ANALYSIS_WORKERS - 1) as u32)
            .unwrap();
        let cfg = |id| WorkerConfig::from_db(&store, id).unwrap().unwrap();
        let pending = cfg(first);
        let (entered, reached) = std::sync::mpsc::channel();
        let (unblock, release) = std::sync::mpsc::channel();
        let server = Arc::clone(&st);
        let worker = std::thread::spawn(move || {
            start_worker_with_intent(&server, pending, || {
                entered.send(()).unwrap();
                release
                    .recv_timeout(Duration::from_secs(4))
                    .map_err(|err| err.to_string())
            })
        });
        reached.recv_timeout(Duration::from_secs(4)).unwrap();
        assert_eq!(start_worker(&st, cfg(first)).unwrap_err(), "已在运行");
        assert!(stop_worker(&st, first));
        assert!(st.workers.get(first).is_none());
        assert!(!st.workers.is_idle());
        assert_eq!(
            start_worker_with_intent(&st, cfg(second), || panic!(
                "must not persist rejected start"
            ))
            .unwrap_err(),
            ANALYSIS_CAPACITY_REACHED
        );
        assert!(st.workers.get(second).is_none());
        unblock.send(()).unwrap();
        worker.join().unwrap().unwrap();
        let end = Instant::now() + Duration::from_secs(4);
        while slots.available_permits() != 1 {
            assert!(Instant::now() < end, "stopped job still holds the slot");
            std::thread::sleep(Duration::from_millis(10));
        }
        start_worker(&st, cfg(second)).unwrap();
        assert!(stop_worker(&st, second));
        drop(dummy);
        let end = Instant::now() + Duration::from_secs(4);
        while !st.workers.is_idle() {
            assert!(Instant::now() < end, "worker failed to release resources");
            std::thread::sleep(Duration::from_millis(10));
        }
        println!("busy through stop/unregister; no persist on rejection; slots restored to {MAX_ANALYSIS_WORKERS}");
    }

    #[test]
    #[cfg(windows)]
    #[ignore = "uses the packaged ORT/model and an invalid adapter in an isolated test process"]
    fn unavailable_gpu_stops_file_and_folder_before_analysis() {
        use ls_infer::ort_session::{directml_adapter, select_directml_adapter};

        struct RestoreAdapter(Option<i32>);
        impl Drop for RestoreAdapter {
            fn drop(&mut self) {
                select_directml_adapter(self.0);
            }
        }
        let _restore = RestoreAdapter(directml_adapter());
        select_directml_adapter(Some(i32::MAX));

        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("test.db");
        seed_schema(&path);
        let db = path.to_str().unwrap();
        let root = tmp.path().to_str().unwrap();
        let st = test_state_custom(db, "", false, root, true, "");
        let store = ls_store::Store::open(db).unwrap();
        let model = PathBuf::from(std::env::var_os("LS_BENCH_PERSON_MODEL").unwrap());
        assert!(model.is_file());
        for (kind, source) in [("file", "never-open.mp4"), ("folder", root)] {
            let id = store.add_camera_full(kind, source, kind, "").unwrap();
            let mut cfg = WorkerConfig::from_db(&store, id).unwrap().unwrap();
            cfg.detector.model_path = Some(model.clone());
            cfg.detector.use_gpu = true;
            cfg.cv_backend = "dml".into();
            cfg.spec.file_loop = false;
            start_worker(&st, cfg).unwrap();
            let deadline = Instant::now() + Duration::from_secs(8);
            loop {
                let status: String = store
                    .conn()
                    .query_row("SELECT status FROM cameras WHERE id=?", [id], |row| {
                        row.get(0)
                    })
                    .unwrap();
                if status == "gpu_paused" && st.workers.is_idle() {
                    assert!(st.workers.get(id).is_none());
                    eprintln!("{kind}: {status}, no active inference worker");
                    break;
                }
                assert!(Instant::now() < deadline, "{kind} remained {status}");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(
            st.compute.paused_tasks().len(),
            2,
            "file and folder both recorded in paused_tasks"
        );
        let (events, failed): (i64, i64) = store
            .conn()
            .query_row(
                "SELECT count(*), sum(CASE WHEN type='video_check' AND detail LIKE '%视频检查失败%' THEN 1 ELSE 0 END) FROM events",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!((events, failed), (1, 1));
    }

    #[test]
    fn start_stop_lifecycle_with_bad_source() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        seed_schema(tmp.path().join("test.db").as_path());
        let mut cfg = {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let cid = s
                .add_camera_full("cam-bad", "rtsp://127.0.0.1:9/x", "rtsp", "")
                .unwrap();
            WorkerConfig::from_db(&s, cid).unwrap().unwrap()
        };
        // 阶段 1：max_restarts 大 → worker 驻留注册表（spawn 失败进入 1s 退避），
        // 期间重复启动必须被拒（「已在运行」）
        cfg.max_restarts = 99;
        start_worker(&st, cfg).unwrap();
        assert!(st.workers.get(1).is_some());
        let dup = {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            WorkerConfig::from_db(&s, 1).unwrap().unwrap()
        };
        assert!(start_worker(&st, dup).is_err(), "重复启动必须被拒");
        // 阶段 2：stop 打断退避 → 注册表移除 + 状态最终 stopped
        assert!(stop_worker(&st, 1));
        assert!(st.workers.get(1).is_none(), "停止后注册表移除");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let status: String = s
                .conn()
                .query_row("SELECT status FROM cameras WHERE id=1", [], |r| r.get(0))
                .unwrap();
            if status == "stopped" {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "线程应尽快落 stopped");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!stop_worker(&st, 1), "幂等停止");
    }

    #[test]
    fn given_up_after_max_restarts_marks_error_and_cleans_registry() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        seed_schema(tmp.path().join("test.db").as_path());
        let mut cfg = {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let cid = s
                .add_camera_full(
                    "cam-bad",
                    &tmp.path().join("missing.mp4").to_string_lossy(),
                    "file",
                    "",
                )
                .unwrap();
            WorkerConfig::from_db(&s, cid).unwrap().unwrap()
        };
        cfg.spec.file_loop = true; // 缺失的循环文件源触发重连逻辑；普通文件 EOF 正常结束。
        cfg.max_restarts = 0;
        start_worker(&st, cfg).unwrap();
        // given_up：状态 error + 注册表自清理（≤5s 轮询）
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let status: String = s
                .conn()
                .query_row("SELECT status FROM cameras WHERE id=1", [], |r| r.get(0))
                .unwrap();
            if status == "error" {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "5s 内应 given_up（error）"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(st.workers.get(1).is_none(), "given_up 后注册表自清理");
        assert!(!stop_worker(&st, 1));
    }

    #[test]
    fn stop_worker_interrupts_backoff() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("test.db").to_string_lossy().into_owned();
        let st = test_state_custom(&db, "", false, tmp.path().to_str().unwrap(), true, "");
        seed_schema(tmp.path().join("test.db").as_path());
        let mut cfg = {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let cid = s
                .add_camera_full("cam-slow", "rtsp://127.0.0.1:9/x", "rtsp", "")
                .unwrap();
            WorkerConfig::from_db(&s, cid).unwrap().unwrap()
        };
        cfg.max_restarts = 3; // 退避序列中会被 stop 打断
        start_worker(&st, cfg).unwrap();
        assert!(st.workers.get(1).is_some());
        assert!(stop_worker(&st, 1), "运行中停止返回 true");
        assert!(st.workers.get(1).is_none(), "停止后注册表移除");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        loop {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let status: String = s
                .conn()
                .query_row("SELECT status FROM cameras WHERE id=1", [], |r| r.get(0))
                .unwrap();
            if status == "stopped" {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "线程应尽快落 stopped");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!stop_worker(&st, 1), "幂等停止");
    }

    // ---- RA1.3：folder worker + 首发派发 ----

    /// folder_images 表建表（seed_schema 未含；列与唯一索引对齐 Python
    /// store.MIGRATIONS——四元组 (camera_id,path,mtime_ns,size)，文件覆盖即新图）。
    fn seed_folder_images(db: &std::path::Path) {
        let c = rusqlite::Connection::open(db).unwrap();
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS folder_images(\
             id INTEGER PRIMARY KEY AUTOINCREMENT, camera_id INTEGER, path TEXT, \
             name TEXT, mtime_ns INTEGER, size INTEGER, ts TEXT, processed_ts TEXT, \
             width INTEGER, height INTEGER, persons INTEGER DEFAULT 0, in_zone INTEGER DEFAULT 0, \
             ppe_no INTEGER DEFAULT 0, ppe_wearing INTEGER DEFAULT 0, zones TEXT, \
             violations TEXT, key INTEGER DEFAULT 0, violation INTEGER DEFAULT 0, \
             event_id INTEGER, snapshot TEXT, error TEXT);\
             CREATE UNIQUE INDEX IF NOT EXISTS idx_folder_images_uniq \
             ON folder_images(camera_id, path, mtime_ns, size);",
        )
        .unwrap();
    }

    #[test]
    fn add_folder_image_is_idempotent_on_camera_path() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("t.db");
        seed_folder_images(&db);
        let s = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let id1 = s
            .add_folder_image(
                1,
                "/d/a.jpg",
                Some("a.jpg"),
                111,
                222,
                "2026-11-13T00:00:00",
                "2026-11-13T00:00:00",
                None,
                None,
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
            .unwrap();
        let id2 = s
            .add_folder_image(
                1,
                "/d/a.jpg",
                Some("a.jpg"),
                111,
                222,
                "2026-11-13T00:00:01",
                "2026-11-13T00:00:01",
                None,
                None,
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
            .unwrap();
        assert_eq!(id1, id2, "唯一键冲突返回既有 id");
        let n: i64 = s
            .conn()
            .query_row("SELECT COUNT(*) FROM folder_images", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn folder_worker_registers_images_and_stops() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("t.db");
        // data_dir 与受监视图片目录同级——worker 的 internal_dir=数据目录
        // （截图/视频不入册），受监视目录不能嵌在它下面
        let data = tmp.path().join("data");
        std::fs::create_dir_all(&data).unwrap();
        let st = test_state_custom(
            db.to_str().unwrap(),
            "",
            false,
            data.to_str().unwrap(),
            true,
            "",
        );
        seed_schema(&db);
        seed_folder_images(&db);
        // 图片目录：两张图 + 一个非图片扩展名干扰项
        let imgs = tmp.path().join("imgs");
        std::fs::create_dir_all(&imgs).unwrap();
        std::fs::write(imgs.join("a.jpg"), b"jpeg-a").unwrap();
        std::fs::write(imgs.join("b.png"), b"png-b").unwrap();
        std::fs::write(imgs.join("c.txt"), b"not-image").unwrap();
        let mut cfg = {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            s.migrate().unwrap();
            let cid = s
                .add_camera_full("cam-folder", imgs.to_str().unwrap(), "folder", "")
                .unwrap();
            WorkerConfig::from_db(&s, cid).unwrap().unwrap()
        };
        assert_eq!(cfg.spec.type_, "folder");
        cfg.max_restarts = 0;
        start_worker(&st, cfg).unwrap();
        // 轮询：两张图入册（≤5s）
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let s = ls_store::Store::open(&st.db_path).unwrap();
            let n: i64 = s
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM folder_images WHERE camera_id=1 AND error IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            if n >= 2 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "5s 内应处理 2 张损坏图片"
            );
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let s = ls_store::Store::open(&st.db_path).unwrap();
        let bad: i64 = s
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM folder_images WHERE path LIKE '%c.txt'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bad, 0, "非图片扩展名不入册");
        // RA2-S3：假 jpg 无法解码 → error 字段如实（persons=0 且 width=0），
        // 不再是无条件 0 占位
        let (persons, err): (i64, Option<String>) = s
            .conn()
            .query_row(
                "SELECT persons, error FROM folder_images LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(persons, 0);
        assert!(err.is_some(), "解码失败应落 error 字段");
        assert!(stop_worker(&st, 1));
    }

    #[tokio::test]
    async fn folder_scan_wake_or_start_contract() {
        use crate::tests::helpers::{body_json, req, test_state};
        use crate::*;
        use axum::http::StatusCode;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        seed_schema(&db);
        {
            let s = ls_store::Store::open(db.to_str().unwrap()).unwrap();
            let fid = s
                .add_camera_full(
                    "cam-folder",
                    dir.path().join("imgs").to_str().unwrap(),
                    "folder",
                    "",
                )
                .unwrap();
            let _ = fid;
            let _ = s
                .add_camera_full("cam-rtsp", "rtsp://x", "rtsp", "")
                .unwrap();
        }
        let app = build_router(test_state(db.to_str().unwrap()));
        // 非文件夹源 → 400
        let r = req(&app, "POST", "/api/folders/2/scan", None).await;
        assert_eq!(r.status(), StatusCode::BAD_REQUEST, "rtsp 源 scan 拒绝");
        // 文件夹源未运行 → started=true（folder worker 启动）
        let r = req(&app, "POST", "/api/folders/1/scan", None).await;
        assert_eq!(r.status(), StatusCode::OK, "RA1.3：scan 摘 503");
        let j = body_json(r).await;
        assert_eq!(j["ok"], true);
        assert_eq!(j["started"], true, "未运行 → 启动");
        // 再次 scan → started=false（wake 已运行 worker）
        let r = req(&app, "POST", "/api/folders/1/scan", None).await;
        let j = body_json(r).await;
        assert_eq!(j["started"], false, "运行中 → wake");
        assert_eq!(j["msg"], "已触发立即扫描");
        // 不存在的相机 → 404
        let r = req(&app, "POST", "/api/folders/99/scan", None).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[test]
    fn capture_commits_alert_intent_only_for_events_eligible_to_send() {
        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("outbox.db");
        seed_schema(&db_path);
        let st = test_state_custom(
            db_path.to_str().unwrap(),
            "",
            false,
            tmp.path().to_str().unwrap(),
            true,
            "",
        );
        let store = ls_store::Store::open(&st.db_path).unwrap();
        let sink = EventSink::new(st);
        let candidate = ls_analyzer::pipeline::Candidate {
            camera_id: 1,
            zone_id: None,
            behavior: "no_mask".into(),
            level: 2,
            track_id: 1,
            detail: "fixture".into(),
            ts_iso: "2026-11-25T12:00:00".into(),
            evidence_key: "alert-outbox-test".into(),
        };
        store
            .conn()
            .execute_batch(
                "CREATE TRIGGER reject_fixture_outbox BEFORE INSERT ON alert_outbox
             BEGIN SELECT RAISE(ABORT, 'fixture rollback'); END;",
            )
            .unwrap();
        assert!(
            sink.record_ext(&candidate, None, true).is_err(),
            "告警意图写入失败应回滚事件"
        );
        assert_eq!(store.count_events().unwrap(), 0);
        store
            .conn()
            .execute_batch("DROP TRIGGER reject_fixture_outbox")
            .unwrap();
        let event_id = sink.record_ext(&candidate, None, true).unwrap().unwrap();
        let mut deferred = candidate;
        deferred.track_id = 2;
        deferred.evidence_key = "deferred-outbox-test".into();
        assert!(sink.record_ext(&deferred, None, false).unwrap().is_some());
        let committed = store.pending_alerts().unwrap();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].1, event_id);
    }

    #[test]
    fn dispatch_event_no_channels_is_noop() {
        // 无渠道配置（env 空 + 未注入）→ 0 投递、不建 delivery 行（不崩即契约）
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("t.db");
        seed_schema(&db);
        let st = test_state_custom(
            db.to_str().unwrap(),
            "",
            false,
            tmp.path().to_str().unwrap(),
            true,
            "",
        );
        let store = ls_store::Store::open(&st.db_path).unwrap();
        let eid = store
            .add_event(&ls_store::NewEvent {
                camera_id: 1,
                type_: "person_enter",
                level: 2,
                track_id: 1,
                detail: "x",
                snapshot: None,
                ts: "2026-11-13T00:00:00",
            })
            .unwrap();
        store
            .enqueue_alert(eid, ls_store::AlertDispatchKind::Initial)
            .unwrap();
        st.jobs.retry_tick();
        let rows: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM alert_deliveries", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "无渠道不建投递行");
    }

    #[tokio::test]
    async fn face_compliance_gates() {
        use crate::tests::helpers::{body_json, test_state};
        use crate::*;
        use axum::http::StatusCode;
        use tower::ServiceExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        seed_schema(&db);
        let app = build_router(test_state(db.to_str().unwrap()));
        // 默认关 → POST /api/face/recognize 触发 403 合规门（在任何模型调用前）
        let boundary = "----LSFACEGATE";
        let jpeg = ls_analyzer::evidence::encode_jpeg_bgr(&[125; 64 * 64 * 3], 64, 64).unwrap();
        let mut body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"consent\"\r\n\r\ntrue\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"photo\"; filename=\"p.jpg\"\r\n\
             Content-Type: image/jpeg\r\n\r\n"
        )
        .into_bytes();
        body.extend_from_slice(&jpeg);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let request = axum::http::Request::builder()
            .method("POST")
            .uri("/api/face/recognize")
            .header("host", "127.0.0.1")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(axum::body::Body::from(body))
            .unwrap();
        let r = app.oneshot(request).await.unwrap();
        assert_eq!(r.status(), StatusCode::FORBIDDEN);
        let j = body_json(r).await;
        assert!(j["detail"].as_str().unwrap().contains("未开启"), "合规文案");
    }

    #[tokio::test]
    async fn status_endpoints_ra2_shape() {
        use crate::tests::helpers::{body_json, req, test_state};
        use crate::*;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        seed_schema(&db);
        let app = build_router(test_state(db.to_str().unwrap()));
        // S2：mqtt/status 九字段（默认关）
        let j = body_json(req(&app, "GET", "/api/mqtt/status", None).await).await;
        assert_eq!(j["enabled"], false);
        assert!(
            j.get("published").is_some()
                && j.get("queue_depth").is_some()
                && j.get("host").is_some()
                && j.get("topic_prefix").is_some()
        );
    }

    #[tokio::test]
    async fn system_contract_today_and_alerts() {
        use crate::tests::helpers::{body_json, req, test_state};
        use crate::*;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        seed_schema(&db);
        {
            let s = ls_store::Store::open(db.to_str().unwrap()).unwrap();
            s.add_camera_full("cam-1", "rtsp://x", "rtsp", "").unwrap();
            // 两条今日事件（一条 new 一条已处置）+ 一条投递行——ts 用 SQL localtime
            // 生成，与 today_event_counts 的匹配口径同源
            for status in ["new", "acked"] {
                s.conn()
                    .execute(
                        "INSERT INTO events(ts,camera_id,type,level,track_id,detail,status) \
                         VALUES(date('now','localtime')||'T08:00:00',1,'person_enter',2,1,'x',?)",
                        [status],
                    )
                    .unwrap();
            }
            s.add_delivery(1, "webhook").unwrap();
        }
        let app = build_router(test_state(db.to_str().unwrap()));
        let r = req(&app, "GET", "/api/system", None).await;
        let j = body_json(r).await;
        assert_eq!(j["today_counts"]["2"], 2, "今日按级别计数");
        assert_eq!(j["unhandled_today"], 1, "今日未处置（new）");
        assert_eq!(j["alerts"]["pending"], 1, "投递行计数");
        assert_eq!(j["backend"], "rust");
    }

    #[tokio::test]
    async fn snapshot_503_when_worker_absent_and_404_when_missing() {
        use crate::tests::helpers::{body_json, req, seed_schema as _seed, test_state};
        use crate::*;
        use axum::http::StatusCode;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("t.db");
        _seed(&db);
        // 播一台相机（exist→404 对照组用 99）
        {
            let s = ls_store::Store::open(db.to_str().unwrap()).unwrap();
            s.add_camera_full("cam-1", "rtsp://x", "rtsp", "").unwrap();
        }
        let app = build_router(test_state(db.to_str().unwrap()));
        let r = req(&app, "GET", "/api/cameras/1/snapshot", None).await;
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        let j = body_json(r).await;
        assert_eq!(j["code"], "no_worker");
        let r = req(&app, "GET", "/api/cameras/99/snapshot", None).await;
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn ls001_broken_ppe_stops_file_worker_without_marking_completed() {
        use crate::tests::helpers::{seed_schema as _seed, test_state_cfg_dir};
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls001_ppe.db");
        _seed(&db);
        let st = test_state_cfg_dir(
            db.to_str().unwrap(),
            "",
            false,
            dir.path().to_str().unwrap(),
        );
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let cid = store
            .add_camera_full("vid-ppe", "D:/no_such_video.mp4", "file", "")
            .unwrap();
        store
            .setting_set("ppe_model", "D:/no_such_model/broken_ppe.onnx")
            .unwrap();
        let cfg = WorkerConfig::from_db(&store, cid).unwrap().unwrap();
        assert!(cfg.ppe_config_error.is_some());
        start_worker(&st, cfg).unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let cam = store.camera(cid).unwrap().unwrap();
            if cam.status != "starting" && st.workers.get(cid).is_none() {
                assert_ne!(cam.status, "completed");
                assert_eq!(cam.status, "model_error");
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "worker did not stop cleanly on broken PPE"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let detail: String = store
            .conn()
            .query_row(
                "SELECT detail FROM events WHERE camera_id=? AND type='video_check' ORDER BY id DESC LIMIT 1",
                [cid],
                |r| r.get(0),
            )
            .expect("expected video_check failure event");
        assert!(
            detail.contains("视频检查失败"),
            "unexpected detail: {detail}"
        );
    }

    #[test]
    fn ls001_folder_error_keeps_pending_and_empty_compliance_logs_frames() {
        use crate::tests::helpers::seed_schema as _seed;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls001_folder.db");
        _seed(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let cid = store
            .add_camera_full("fold-1", dir.path().to_str().unwrap(), "folder", "")
            .unwrap();
        let iid = store
            .add_folder_image(
                cid,
                "img1.jpg",
                Some("img1.jpg"),
                1,
                100,
                "2026-12-07T10:00:00",
                "2026-12-07T10:00:00",
                None,
                None,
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
            .unwrap();
        store
            .set_folder_image_error(
                iid,
                "PPE 推理失败（未标完成，保持待重试）",
                "2026-12-07T10:00:01",
            )
            .unwrap();
        let row = store.folder_image(iid).unwrap().unwrap();
        assert!(
            row.width.is_none(),
            "failed image must remain width=NULL for retry"
        );
        assert!(row.error.as_deref().unwrap_or("").contains("未标完成"));

        // Normal empty-room live inspection records frames without polluting unknown
        store
            .add_compliance_sample(cid, "2026-12-07", 0, 0, 0)
            .unwrap();
        let (frames, compliant, violations, unknown): (i64, i64, i64, i64) = store
            .conn()
            .query_row(
                "SELECT frames, compliant, violations, unknown FROM compliance_daily WHERE camera_id=? AND day=?",
                rusqlite::params![cid, "2026-12-07"],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap();
        assert_eq!((frames, compliant, violations, unknown), (1, 0, 0, 0));
    }

    #[test]
    fn ls001_broken_custom_ppe_model_does_not_silently_fallback_to_bundled() {
        use crate::tests::helpers::seed_schema as _seed;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("ls001_no_fallback.db");
        _seed(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store
            .setting_set(
                "ppe_model",
                dir.path().join("missing-custom-ppe.onnx").to_str().unwrap(),
            )
            .unwrap();
        let sel = resolve_ppe_model(&store);
        assert_eq!(sel.source, "custom");
        assert!(sel.path.is_none());
        assert!(sel
            .warning
            .as_deref()
            .unwrap_or("")
            .contains("已拒绝静默回退"));
    }
}
