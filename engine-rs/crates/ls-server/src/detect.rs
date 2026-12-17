//! UX2（2026-11-20）：检测模式全局策略——设置中心「模型与检测」的数据面。
//!
//! 三模式语义（docs/plan/ux-roadmap-2026-11-20.md）：
//! - `local`   仅本地：ONNX 推理，零 API 成本（默认，与历史行为一致）；
//! - `api`     仅 API：判定直接走外部联网模型（现 vlm 路径）；
//! - `cascade` 本地+API 协作：本地先行扫人与可疑，触发条件的帧才送 API 精判
//!   （省钱是第一验收指标：无触发帧不产生 API 调用）。
//!
//! 数据模型（app_settings 键，密钥 fernet `enc:v1:` 先例）：
//!   detect.mode / detect.vlm.{provider,url,model,api_key,timeout_s,allow_remote}
//!   detect.cascade.{trigger,conf_lo,conf_hi,daily_budget,on_negative}
//!   detect.usage.{date,count}（当日调用计数，跨重启累计）
//!
//! 读取顺序 **DB → env → 默认**：env（LS_VLM_*）只在 DB 无值时兜底——老部署
//! 环境变量继续生效，网页端配置后以网页为准。
//!
//! 合规红线（不降级）：API URL 非回环时，DB `allow_remote` 与 env
//! `LS_VLM_ALLOW_REMOTE` **任一为真**才放行（双确认；未确认拒绝调用并落 error）。

use std::path::Path;

use crate::fernet;
use crate::state::Shared;
use crate::util::*;
use axum::extract::{Path as AxPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::{json, Value};

/// 全局检测策略（load 后的快照；worker 启动时读一次，PUT 后软重启生效）。
#[derive(Debug, Clone, PartialEq)]
pub struct DetectCfg {
    pub mode: String, // local | api | cascade
    pub provider: String,
    pub url: String,
    pub model: String,
    pub api_key: String, // 明文（内存中；DB 落盘为 enc:v1:，GET 一律脱敏）
    pub timeout_s: u64,
    pub allow_remote: bool, // DB 合规确认位
    pub trigger: String,    // persons | rules | both
    pub conf_lo: f64,
    pub conf_hi: f64,
    pub daily_budget: u64,   // 0=不限
    pub on_negative: String, // keep | suppress
    /// LS-050 自定义 VLM 提示词（空=走内置默认实验室安全提示词）。
    pub vlm_prompt: String,
}

impl Default for DetectCfg {
    fn default() -> Self {
        DetectCfg {
            mode: "local".into(),
            provider: "openai_compat".into(),
            url: String::new(),
            model: "gpt-4o-mini".into(),
            api_key: String::new(),
            timeout_s: 30,
            allow_remote: false,
            trigger: "both".into(),
            conf_lo: 0.35,
            conf_hi: 0.65,
            daily_budget: 200,
            on_negative: "keep".into(),
            vlm_prompt: String::new(),
        }
    }
}

fn db_get(s: &ls_store::Store, key: &str) -> Option<String> {
    s.setting_get(key)
        .ok()
        .flatten()
        .filter(|v| !v.trim().is_empty())
}

pub const MAX_PERSON_REVIEW_WINDOW_S: u64 = 3_600;

pub const VISION_ROLES: [&str; 4] = ["verifier", "shift_summary", "chat", "embeddings"];

pub fn person_review_window(s: &ls_store::Store) -> u64 {
    db_get(s, "detect.cascade.person_window_s")
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(300)
        .min(MAX_PERSON_REVIEW_WINDOW_S)
}

fn env_get(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.trim().is_empty())
}

fn env_bool(key: &str) -> Option<bool> {
    env_get(key).map(|v| {
        matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn parse_f64(v: &str) -> Option<f64> {
    v.trim().parse::<f64>().ok().filter(|x| x.is_finite())
}

impl DetectCfg {
    /// 未启用多接入档案时的旧链：DB → env → 默认。`data_dir` 供 fernet 解密 api_key。
    fn load_legacy(s: &ls_store::Store, data_dir: &Path) -> DetectCfg {
        let d = DetectCfg::default();
        let mode = db_get(s, "detect.mode")
            .or_else(|| env_get("LS_DETECT_MODE"))
            .unwrap_or_else(|| d.mode.clone());
        let provider = db_get(s, "detect.vlm.provider")
            .or_else(|| env_get("LS_VLM_PROVIDER"))
            .unwrap_or_else(|| d.provider.clone());
        let url = db_get(s, "detect.vlm.url")
            .or_else(|| env_get("LS_VLM_URL"))
            .map(|u| u.trim_end_matches('/').to_string())
            .unwrap_or_default();
        let model = db_get(s, "detect.vlm.model")
            .or_else(|| env_get("LS_VLM_MODEL"))
            .unwrap_or_else(|| d.model.clone());
        // api_key：DB（enc:v1: 解密）→ env → 空
        let api_key = match db_get(s, "detect.vlm.api_key") {
            Some(enc) => fernet::unprotect(&enc, data_dir),
            None => env_get("LS_VLM_API_KEY").unwrap_or_default(),
        };
        let timeout_s = db_get(s, "detect.vlm.timeout_s")
            .or_else(|| env_get("LS_VLM_TIMEOUT_S"))
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|v| v.max(1))
            .unwrap_or(d.timeout_s);
        // 合规位：DB 与 env 任一为真即放行（双确认不降级）
        let allow_remote = db_get(s, "detect.vlm.allow_remote")
            .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
            .or_else(|| env_bool("LS_VLM_ALLOW_REMOTE"))
            .unwrap_or(false);
        let trigger = db_get(s, "detect.cascade.trigger").unwrap_or_else(|| d.trigger.clone());
        let conf_lo = db_get(s, "detect.cascade.conf_lo")
            .and_then(|v| parse_f64(&v))
            .unwrap_or(d.conf_lo);
        let conf_hi = db_get(s, "detect.cascade.conf_hi")
            .and_then(|v| parse_f64(&v))
            .unwrap_or(d.conf_hi);
        let daily_budget = db_get(s, "detect.cascade.daily_budget")
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(d.daily_budget);
        let on_negative =
            db_get(s, "detect.cascade.on_negative").unwrap_or_else(|| d.on_negative.clone());
        // LS-050：自定义 VLM 提示词（DB → env，空=默认）。限长 4000 字符防滥用。
        let vlm_prompt = db_get(s, "detect.vlm_prompt")
            .or_else(|| env_get("LS_VLM_PROMPT"))
            .map(|p| p.chars().take(4000).collect())
            .unwrap_or_default();
        DetectCfg {
            mode,
            provider,
            url,
            model,
            api_key,
            timeout_s,
            allow_remote,
            trigger,
            conf_lo,
            conf_hi,
            daily_budget,
            on_negative,
            vlm_prompt,
        }
    }

    /// 生效的 VLM 提示词（自定义非空则用它，否则内置默认）。
    pub fn effective_prompt(&self) -> String {
        if self.vlm_prompt.trim().is_empty() {
            crate::vlm::VLM_PROMPT.to_string()
        } else {
            self.vlm_prompt.clone()
        }
    }

    /// 生效配置：多接入档案（detect.profiles）有存量时以「当前启用档案」覆盖
    /// API 字段；否则沿用旧链（DB → env → 默认）。
    pub fn load(s: &ls_store::Store, data_dir: &Path) -> DetectCfg {
        let mut cfg = Self::load_legacy(s, data_dir);
        let profiles = profiles_load(s, data_dir);
        if profiles.is_empty() {
            return cfg;
        }
        let id = active_profile_id(s)
            .filter(|id| profiles.iter().any(|p| &p.id == id))
            .unwrap_or_else(|| profiles[0].id.clone());
        if let Some(p) = profiles.iter().find(|p| p.id == id) {
            cfg.apply_profile(p);
        }
        cfg
    }

    fn apply_profile(&mut self, p: &Profile) {
        self.provider.clone_from(&p.provider);
        self.url.clone_from(&p.url);
        self.model.clone_from(&p.model);
        self.api_key.clone_from(&p.api_key);
        self.timeout_s = p.timeout_s;
        self.allow_remote = p.allow_remote;
    }

    pub fn for_role(s: &ls_store::Store, data_dir: &Path, role: &str) -> Self {
        let mut cfg = Self::load(s, data_dir);
        let routing = vision_routing(s);
        if let Some(id) = routing.get(role).and_then(Value::as_str) {
            if let Some(profile) = profiles_load(s, data_dir)
                .iter()
                .find(|profile| profile.id == id)
            {
                cfg.apply_profile(profile);
            } else {
                cfg.url.clear();
                cfg.api_key.clear();
            }
        }
        cfg
    }

    /// 合规红线（与模式无关）：URL 非空且（回环免确认 / DB 或 env 确认位任一）。
    /// per-camera 覆盖（analyzer=vlm/cascade）在全局 mode=local 时也必须能判——
    /// worker 层用本方法而不是 vlm_enabled。
    pub fn compliance_ok(&self) -> bool {
        !self.url.is_empty()
            && (crate::vlm::is_loopback(&self.url)
                || self.allow_remote
                || env_bool("LS_VLM_ALLOW_REMOTE").unwrap_or(false))
    }

    pub(crate) fn still_authorized(
        &self,
        store: &ls_store::Store,
        data_dir: &Path,
        camera_id: i64,
        mode: &str,
    ) -> bool {
        let current = Self::for_role(store, data_dir, "verifier");
        current.compliance_ok()
            && self.provider == current.provider
            && self.url == current.url
            && self.model == current.model
            && self.api_key == current.api_key
            && store.camera(camera_id).is_ok_and(|camera| {
                camera.is_some_and(|camera| effective_mode(&camera.analyzer, &current.mode) == mode)
            })
    }

    /// 外部联网判定可用性：`mode!=local` 且合规。`mode==local` 时恒 false
    /// （零 API 成本红线）——API 层（detect/test）用；worker 层用 compliance_ok。
    pub fn vlm_enabled(&self) -> bool {
        self.mode != "local" && self.compliance_ok()
    }

    /// 组装 vlm::VlmCfg（复用 analyze_frames 既有实现）。
    pub fn to_vlm_cfg(&self) -> crate::vlm::VlmCfg {
        crate::vlm::VlmCfg {
            provider: self.provider.clone(),
            url: self.url.clone(),
            model: self.model.clone(),
            api_key: self.api_key.clone(),
            timeout_s: self.timeout_s,
            enabled: self.vlm_enabled(),
        }
    }
}

pub(crate) fn vision_routing(s: &ls_store::Store) -> Value {
    db_get(s, "detect.vlm.roles")
        .and_then(|data| serde_json::from_str::<Value>(&data).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({}))
}

pub(crate) fn reload_verifier(st: &Shared, store: &ls_store::Store, before: &DetectCfg) -> usize {
    let after = DetectCfg::for_role(store, Path::new(&st.data_dir), "verifier");
    if before == &after {
        return 0;
    }
    store
        .cameras()
        .unwrap_or_default()
        .iter()
        .filter(|camera| {
            matches!(
                camera.status.as_str(),
                "running" | "starting" | "reconnecting"
            )
        })
        .filter(|camera| {
            [before, &after]
                .iter()
                .any(|cfg| effective_mode(&camera.analyzer, &cfg.mode) != "local")
        })
        .filter(|camera| crate::worker::restart_camera_if_running(st, store, camera.id))
        .count()
}

pub(crate) fn reload_verifier_unlocked(st: &Shared, before: &DetectCfg) -> usize {
    let cids: Vec<i64> = st
        .pool
        .with_read(|store| {
            let after = DetectCfg::for_role(store, Path::new(&st.data_dir), "verifier");
            if before == &after {
                return Ok(Vec::new());
            }
            Ok(store
                .cameras()?
                .into_iter()
                .filter(|camera| {
                    matches!(
                        camera.status.as_str(),
                        "running" | "starting" | "reconnecting"
                    )
                })
                .filter(|camera| {
                    [before, &after]
                        .iter()
                        .any(|cfg| effective_mode(&camera.analyzer, &cfg.mode) != "local")
                })
                .map(|camera| camera.id)
                .collect())
        })
        .unwrap_or_default();
    crate::worker::restart_cameras_unlocked(st, &cids)
}

/// 相机级覆盖解析：`default`=跟随全局；`rust`/`python`（历史）=仅本地；
/// `vlm`=仅 API；`cascade`=协作。未知值回退全局。
pub fn effective_mode(analyzer: &str, global_mode: &str) -> String {
    match analyzer {
        "rust" | "python" => "local".into(),
        "vlm" => "api".into(),
        "cascade" => "cascade".into(),
        _ => global_mode.to_string(),
    }
}

/// cascade 触发判定：规则命中恒触发；人员触发看置信度灰区（< conf_lo 视为
/// 噪声不复核；≥ conf_hi 本地已确信不复核省钱；带间才交 API 精判）。
pub fn cascade_should_review(
    cfg: &DetectCfg,
    persons: i64,
    max_conf: f32,
    rules_hit: bool,
) -> bool {
    match cfg.trigger.as_str() {
        "persons" => persons_triggered(persons, max_conf, cfg),
        "rules" => rules_hit,
        _ => rules_hit || persons_triggered(persons, max_conf, cfg), // both（缺省）
    }
}

fn persons_triggered(persons: i64, max_conf: f32, cfg: &DetectCfg) -> bool {
    if persons < 1 {
        return false;
    }
    let c = max_conf as f64;
    c >= cfg.conf_lo && (cfg.conf_hi <= 0.0 || c < cfg.conf_hi)
}

// ---- 多接入档案（0.4.0：用户可保存多个 API 服务并随时切换）----
//
// 存储：app_settings `detect.profiles` = JSON 数组；每项 api_key 以 fernet
// `enc:v1:` 落盘（与旧 detect.vlm.api_key 同口径），内存中为明文。
// `detect.active_profile` = 当前启用 id。无存量时回退旧单配置（detect.vlm.*）。

#[derive(Debug, Clone, PartialEq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub url: String,
    pub model: String,
    pub api_key: String, // 内存明文；落盘加密
    pub timeout_s: u64,
    pub allow_remote: bool,
}

/// 读取档案（解密 api_key）；JSON 损坏时返回空表（按旧配置回退，不阻塞服务）。
pub fn profiles_load(s: &ls_store::Store, data_dir: &Path) -> Vec<Profile> {
    let Some(raw) = db_get(s, "detect.profiles") else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(items) = v.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|it| {
            let id = it.get("id")?.as_str()?.trim().to_string();
            if id.is_empty() {
                return None;
            }
            let raw_key = it.get("api_key").and_then(|x| x.as_str()).unwrap_or("");
            let api_key = if raw_key.is_empty() {
                String::new()
            } else if raw_key.starts_with("enc:v1:") {
                fernet::unprotect(raw_key, data_dir)
            } else {
                // 兼容手工写入的明文（不主动回写，保存时即加密）
                raw_key.to_string()
            };
            Some(Profile {
                id,
                name: it
                    .get("name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("API 服务")
                    .to_string(),
                provider: it
                    .get("provider")
                    .and_then(|x| x.as_str())
                    .unwrap_or("openai_compat")
                    .to_string(),
                url: it
                    .get("url")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .trim_end_matches('/')
                    .to_string(),
                model: it
                    .get("model")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string(),
                api_key,
                timeout_s: it
                    .get("timeout_s")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(30)
                    .clamp(1, 120),
                allow_remote: it
                    .get("allow_remote")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// 写回档案；任一 api_key 加密失败则整体拒绝（拒绝明文落盘语义）。
pub fn profiles_store(
    s: &ls_store::Store,
    data_dir: &Path,
    profiles: &[Profile],
) -> Result<(), String> {
    let mut arr = Vec::with_capacity(profiles.len());
    for p in profiles {
        let key = if p.api_key.is_empty() {
            String::new()
        } else {
            fernet::protect(&p.api_key, data_dir)
                .ok_or_else(|| "api_key 加密失败（密钥存储不可用），已拒绝保存".to_string())?
        };
        arr.push(json!({
            "id": p.id,
            "name": p.name,
            "provider": p.provider,
            "url": p.url.trim_end_matches('/'),
            "model": p.model,
            "api_key": key,
            "timeout_s": p.timeout_s,
            "allow_remote": p.allow_remote,
        }));
    }
    s.setting_set("detect.profiles", &Value::Array(arr).to_string())
        .map(|_| ())
        .map_err(|e| e.to_string())
}

pub fn active_profile_id(s: &ls_store::Store) -> Option<String> {
    db_get(s, "detect.active_profile").map(|v| v.trim().to_string())
}

/// 对外 JSON：api_key 一律掩码，仅回 api_key_set。
pub fn profile_json(p: &Profile) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "provider": p.provider,
        "url": p.url,
        "model": p.model,
        "api_key": "***",
        "api_key_set": !p.api_key.is_empty(),
        "timeout_s": p.timeout_s,
        "allow_remote": p.allow_remote,
    })
}

/// 旧单配置 → 虚拟档案（仅展示/迁移用，不落库）。
fn legacy_profile(cfg: &DetectCfg) -> Profile {
    Profile {
        id: "default".into(),
        name: "默认服务".into(),
        provider: cfg.provider.clone(),
        url: cfg.url.clone(),
        model: cfg.model.clone(),
        api_key: cfg.api_key.clone(),
        timeout_s: cfg.timeout_s,
        allow_remote: cfg.allow_remote,
    }
}

fn next_profile_id(list: &[Profile]) -> String {
    let mut n = 1u32;
    loop {
        let id = format!("p{n}");
        if !list.iter().any(|p| p.id == id) {
            return id;
        }
        n += 1;
    }
}

// ---- 用量计数（跨重启持久化 app_settings）----

fn today_local() -> String {
    ls_core::time::local_today_iso()
}

static USAGE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub struct Usage {
    pub date: String,
    pub count: u64,
    pub budget: u64,
}

impl Usage {
    pub fn exhausted(&self) -> bool {
        self.budget > 0 && self.count >= self.budget
    }
}

/// 今日用量（detect.usage.date 与本地日期不一致 = 跨天，按 0 计）。
pub fn usage_today(s: &ls_store::Store, cfg: &DetectCfg) -> Usage {
    let today = today_local();
    let (date, count) = match (
        db_get(s, "detect.usage.date"),
        db_get(s, "detect.usage.count"),
    ) {
        (Some(d), Some(c)) if d == today => (d, c.trim().parse::<u64>().unwrap_or(0)),
        _ => (today, 0),
    };
    Usage {
        date,
        count,
        budget: cfg.daily_budget,
    }
}

/// 调用计数 +1（跨天自动归零，进程级加锁防并发丢更新）。返回 {计后是否已达预算, 计后计数}。
#[cfg(test)]
pub fn usage_bump(s: &ls_store::Store, cfg: &DetectCfg) -> (bool, u64) {
    let (_, count) = usage_try_consume(s, cfg, false);
    (cfg.daily_budget > 0 && count >= cfg.daily_budget, count)
}

/// 原子扣减今日额度（LS-041 修复 off-by-one：先判超限再自增，预算 N 精确允许 N 次调用；
/// 超限时不再自增）。返回 `(blocked, count)`：`blocked == true` 表示已超限拒绝本次调用。
pub fn usage_try_consume(
    s: &ls_store::Store,
    cfg: &DetectCfg,
    enforce_budget: bool,
) -> (bool, u64) {
    usage_commit(s, cfg, enforce_budget, || Ok(()))
        .unwrap_or_else(|_| (true, usage_today(s, cfg).count))
}

// The optional durable person marker and the debit either both commit or both roll back.
pub(crate) fn usage_commit(
    s: &ls_store::Store,
    cfg: &DetectCfg,
    enforce_budget: bool,
    record: impl FnOnce() -> rusqlite::Result<()>,
) -> rusqlite::Result<(bool, u64)> {
    let _g = USAGE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let tx = s.conn().unchecked_transaction()?;
    let u = usage_today(s, cfg);
    if enforce_budget && u.exhausted() {
        return Ok((true, u.count));
    }
    let next = u.count.saturating_add(1);
    s.setting_set("detect.usage.date", &u.date)?;
    s.setting_set("detect.usage.count", &next.to_string())?;
    record()?;
    tx.commit()?;
    Ok((false, next))
}

// ---- HTTP handlers（新增三条，不改既有契约）----

const MODES: [&str; 3] = ["local", "api", "cascade"];
const PROVIDERS: [&str; 3] = ["openai_compat", "ollama", "gemini"];
const TRIGGERS: [&str; 3] = ["persons", "rules", "both"];
const ON_NEGATIVE: [&str; 2] = ["keep", "suppress"];

const VALID_STEPS: [&str; 4] = ["person_detect", "ppe_local", "coat_confirm", "vlm_review"];

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PipelineStepConfig {
    pub id: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipelineConfig {
    pub steps: Vec<PipelineStepConfig>,
}

pub fn recommended_pipeline(mode: &str) -> Vec<PipelineStepConfig> {
    let vlm_on = matches!(mode, "api" | "cascade");
    let cv_on = mode != "api";
    vec![
        PipelineStepConfig {
            id: "person_detect".into(),
            enabled: true,
        },
        PipelineStepConfig {
            id: "ppe_local".into(),
            enabled: cv_on,
        },
        PipelineStepConfig {
            id: "coat_confirm".into(),
            enabled: cv_on,
        },
        PipelineStepConfig {
            id: "vlm_review".into(),
            enabled: vlm_on,
        },
    ]
}

pub fn validate_pipeline_order(
    mode: &str,
    steps: &[PipelineStepConfig],
) -> Result<Vec<PipelineStepConfig>, String> {
    let mut normalized = Vec::with_capacity(VALID_STEPS.len());
    let mut order_seen: Vec<usize> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for step in steps {
        let id = step.id.trim().to_string();
        let Some(expected_idx) = VALID_STEPS.iter().position(|&v| v == id) else {
            return Err(format!("不支持的识别步骤: {id}"));
        };
        if !seen.insert(id.clone()) {
            return Err(format!("识别步骤重复: {id}"));
        }
        if let Some(&last) = order_seen.last() {
            if expected_idx < last {
                return Err("识别流程为固定拓扑顺序（人员检测 → PPE/实验服 → 白大褂复核 → 多模态复核），不允许重排".into());
            }
        }
        order_seen.push(expected_idx);
        normalized.push(PipelineStepConfig {
            id,
            enabled: step.enabled,
        });
    }
    let enabled_of = |id: &str| normalized.iter().any(|s| s.id == id && s.enabled);
    if !enabled_of("person_detect") {
        return Err("当前管线依赖「人员检测」作为输入基座，不可关闭".into());
    }
    if enabled_of("coat_confirm") && !enabled_of("ppe_local") {
        return Err("「白大褂二次复核」依赖「PPE / 实验服识别」，须先启用 PPE".into());
    }
    if enabled_of("vlm_review") && mode == "local" {
        return Err(
            "「仅本地检测」模式下不能启用「多模态复核」；请切换为「本地+API 协作」或「仅多模态」"
                .into(),
        );
    }
    Ok(normalized)
}

pub fn load_pipeline_config(s: &ls_store::Store, mode: &str) -> PipelineConfig {
    let ppe_on = s
        .setting_get("ppe.enabled")
        .ok()
        .flatten()
        .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"));
    let coat_confirm_on = s
        .setting_get("ppe.coat_confirm_enabled")
        .ok()
        .flatten()
        .is_none_or(|v| !matches!(v.trim(), "0" | "false" | "off" | "no"));
    let vlm_on = matches!(mode, "api" | "cascade");
    PipelineConfig {
        steps: vec![
            PipelineStepConfig {
                id: "person_detect".into(),
                enabled: true,
            },
            PipelineStepConfig {
                id: "ppe_local".into(),
                enabled: ppe_on && mode != "api",
            },
            PipelineStepConfig {
                id: "coat_confirm".into(),
                enabled: ppe_on && coat_confirm_on && mode != "api",
            },
            PipelineStepConfig {
                id: "vlm_review".into(),
                enabled: vlm_on,
            },
        ],
    }
}

/// GET /api/detect/config——api_key 一律脱敏 ***（泄漏面控制）。
pub(crate) async fn detect_config_get(State(st): State<Shared>) -> Response {
    with_store(&st, |s| {
        let cfg = DetectCfg::load(s, Path::new(&st.data_dir));
        let usage = usage_today(s, &cfg);
        let adapters = crate::gpu_enum::adapters();
        let pipeline = load_pipeline_config(s, &cfg.mode);
        let compute = st.compute.status(&adapters);
        let hardware_validation = hardware_validation_status(s, &st.version, &adapters);
        let slow_inference = st.workers.slow_inference_status();
        Ok(Json(json!({
            "mode": cfg.mode,
            "vlm": {
                "provider": cfg.provider,
                "url": cfg.url,
                "model": cfg.model,
                "api_key_set": !cfg.api_key.is_empty(),
                "api_key": "***",
                "timeout_s": cfg.timeout_s,
                "allow_remote": cfg.allow_remote,
            },
            "cascade": {
                "trigger": cfg.trigger,
                "conf_lo": cfg.conf_lo,
                "conf_hi": cfg.conf_hi,
                "daily_budget": cfg.daily_budget,
                "person_window_s": person_review_window(s),
                "on_negative": cfg.on_negative,
            },
            // LS-050：自定义 VLM 提示词（空=内置默认）；性能开关（Motion Gate）
            "vlm_prompt": cfg.vlm_prompt,
            "perf": perf_config(s),
            "sensitivity": sensitivity_preset(s),
            "usage": {"date": usage.date, "count": usage.count,
                      "budget": usage.budget, "exhausted": usage.exhausted()},
            "pipeline": {
                "steps": pipeline.steps,
                "recommended": recommended_pipeline(&cfg.mode),
                "tracker_mode": "bytetrack",
            },
            "runtime": {
                "ep": runtime_ep_pref(s),
                "backend": runtime_backend(s),
                "gpu_id": runtime_gpu_id(s),
                "vulkan_available": vulkan_gray_available(),
                "camera_devices": st.workers.inference_devices(),
                "last_loaded_ep": ls_infer::yolo::ep_used(),
                "adapter_index": legacy_runtime_adapter(s),
                "effective_adapter_index": ls_infer::ort_session::directml_adapter(),
                "adapters": adapters,
                "compute": compute,
                "hardware_validation": hardware_validation,
                "slow_inference": slow_inference,
            },
        }))
        .into_response())
    })
}

/// LS-050 性能开关（Motion Gate）读取：app_settings perf.*。
pub fn motion_recording_enabled(s: &ls_store::Store) -> bool {
    s.setting_get("perf.motion_event_recording")
        .ok()
        .flatten()
        .as_deref()
        == Some("1")
}

pub fn perf_config(s: &ls_store::Store) -> Value {
    let enabled = s
        .setting_get("perf.motion_gate_enabled")
        .ok()
        .flatten()
        .map(|v| matches!(v.trim(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false);
    let threshold = s
        .setting_get("perf.motion_threshold")
        .ok()
        .flatten()
        .and_then(|v| v.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v >= 0.0)
        .unwrap_or(ls_analyzer::motion::DEFAULT_MOTION_THRESHOLD);
    json!({"motion_gate_enabled": enabled, "motion_threshold": threshold,
        "motion_event_recording": motion_recording_enabled(s)})
}

/// LS-109：GPU 优先自动选路——不再把 `"cpu"` 作为持久启动后端（旧 `"cpu"` / `LS_GPU=0` 只触发暂停与显式确认）。
pub(crate) fn runtime_backend(s: &ls_store::Store) -> String {
    s.setting_get("runtime.backend")
        .ok()
        .flatten()
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|value| matches!(value.as_str(), "dml" | "auto" | "auto_vulkan" | "vulkan"))
        .unwrap_or_else(|| legacy_runtime_ep(s))
}

fn legacy_runtime_ep(s: &ls_store::Store) -> String {
    let _ = s;
    if vulkan_gray_available() {
        "auto_vulkan".into()
    } else {
        "dml".into()
    }
}

/// 若历史上保留了 `"cpu"` 设置或启动环境设置了 `LS_GPU=0`，返回暂停原因而非静默跳过 GPU。
pub(crate) fn legacy_cpu_blocked(s: &ls_store::Store) -> Option<String> {
    if std::env::var("LS_GPU").as_deref() == Ok("0") {
        return Some(
            "当前环境设置了 LS_GPU=0（已禁用硬件 GPU）；未取得本次受限 CPU 确认前已暂停推理".into(),
        );
    }
    let stored_backend = s
        .setting_get("runtime.backend")
        .ok()
        .flatten()
        .map(|v| v.trim().to_ascii_lowercase());
    let stored_ep = s
        .setting_get("runtime.ep")
        .ok()
        .flatten()
        .map(|v| v.trim().to_ascii_lowercase());
    if stored_backend.as_deref() == Some("cpu") || stored_ep.as_deref() == Some("cpu") {
        return Some("检测到旧版仅 CPU 配置；按新规禁止静默启动无上限 CPU 推理，请选择重试 GPU 或确认受限 CPU 兜底".into());
    }
    None
}

pub fn runtime_ep_pref(s: &ls_store::Store) -> &'static str {
    let _ = s;
    "dml"
}

const GPU_VERIFIED_SIG_KEY: &str = "gpu.verified_signature";
const GPU_VALIDATED_ENGINES_KEY: &str = "gpu.validated_engines";
const GPU_LAST_FAILED_ENGINE_KEY: &str = "gpu.last_failed_engine";
const GPU_LAST_VALIDATION_ERROR_KEY: &str = "gpu.last_validation_error";

/// LS-012：读取持久化 GPU 硬件验证指纹与已验引擎列表；环境指纹变化时自动失效。
pub(crate) fn hardware_validation_status(
    s: &ls_store::Store,
    app_version: &str,
    adapters: &[crate::gpu_enum::Adapter],
) -> Value {
    let current_signature = crate::gpu_enum::compute_hardware_signature(app_version, adapters);
    hardware_validation_status_for_sig(s, &current_signature)
}

fn hardware_validation_status_for_sig(s: &ls_store::Store, current_signature: &str) -> Value {
    let verified_signature = s
        .setting_get(GPU_VERIFIED_SIG_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let signature_matches =
        !verified_signature.is_empty() && verified_signature == current_signature;
    let validated_engines: Vec<String> = if signature_matches {
        s.setting_get(GPU_VALIDATED_ENGINES_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    let last_failed_engine = if signature_matches {
        s.setting_get(GPU_LAST_FAILED_ENGINE_KEY)
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())
    } else {
        None
    };
    let last_validation_error = if signature_matches {
        s.setting_get(GPU_LAST_VALIDATION_ERROR_KEY)
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())
    } else {
        None
    };
    json!({
        "verified_signature": verified_signature,
        "current_signature": current_signature,
        "signature_matches": signature_matches,
        "validated_engines": validated_engines,
        "last_failed_engine": last_failed_engine,
        "last_validation_error": last_validation_error,
    })
}

pub(crate) fn record_gpu_engine_validated(s: &ls_store::Store, app_version: &str, engine: &str) {
    let adapters = crate::gpu_enum::adapters();
    let sig = crate::gpu_enum::compute_hardware_signature(app_version, &adapters);
    record_gpu_engine_validated_for_sig(s, &sig, engine);
}

fn record_gpu_engine_validated_for_sig(s: &ls_store::Store, sig: &str, engine: &str) {
    let prev_sig = s
        .setting_get(GPU_VERIFIED_SIG_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut engines: Vec<String> = if prev_sig == sig {
        s.setting_get(GPU_VALIDATED_ENGINES_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if !engines.iter().any(|e| e == engine) {
        engines.push(engine.to_string());
    }
    let engines_json = serde_json::to_string(&engines).unwrap_or_else(|_| "[]".into());
    let prev_failed = s
        .setting_get(GPU_LAST_FAILED_ENGINE_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    if prev_sig != sig || prev_failed == engine {
        let _ = s.settings_set(&[
            (GPU_VERIFIED_SIG_KEY, sig),
            (GPU_VALIDATED_ENGINES_KEY, engines_json.as_str()),
            (GPU_LAST_FAILED_ENGINE_KEY, ""),
            (GPU_LAST_VALIDATION_ERROR_KEY, ""),
        ]);
    } else {
        let _ = s.settings_set(&[
            (GPU_VERIFIED_SIG_KEY, sig),
            (GPU_VALIDATED_ENGINES_KEY, engines_json.as_str()),
        ]);
    }
}

pub(crate) fn record_gpu_engine_failed(
    s: &ls_store::Store,
    app_version: &str,
    engine: &str,
    error: &str,
) {
    let adapters = crate::gpu_enum::adapters();
    let sig = crate::gpu_enum::compute_hardware_signature(app_version, &adapters);
    record_gpu_engine_failed_for_sig(s, &sig, engine, error);
}

fn record_gpu_engine_failed_for_sig(s: &ls_store::Store, sig: &str, engine: &str, error: &str) {
    let prev_sig = s
        .setting_get(GPU_VERIFIED_SIG_KEY)
        .ok()
        .flatten()
        .unwrap_or_default();
    let mut engines: Vec<String> = if prev_sig == sig {
        s.setting_get(GPU_VALIDATED_ENGINES_KEY)
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Vec<String>>(&raw).ok())
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    engines.retain(|e| e != engine);
    let engines_json = serde_json::to_string(&engines).unwrap_or_else(|_| "[]".into());
    let clean = crate::logger::redact_crash_text(error);
    let limit = clean.floor_char_boundary(240);
    let _ = s.settings_set(&[
        (GPU_VERIFIED_SIG_KEY, sig),
        (GPU_VALIDATED_ENGINES_KEY, engines_json.as_str()),
        (GPU_LAST_FAILED_ENGINE_KEY, engine),
        (GPU_LAST_VALIDATION_ERROR_KEY, &clean[..limit]),
    ]);
}

pub(crate) fn vulkan_requested(backend: &str) -> bool {
    matches!(backend, "auto" | "auto_vulkan" | "vulkan")
}

fn vulkan_gray_available() -> bool {
    cfg!(all(windows, feature = "vulkan-cv"))
        && crate::deploy::default_install_root()
            .join("vulkan/ncnn.dll.xz")
            .is_file()
}

fn runtime_gpu_id(s: &ls_store::Store) -> String {
    runtime_vulkan_adapter(s).id()
}

pub(crate) fn runtime_vulkan_adapter(s: &ls_store::Store) -> ls_infer::yolo::VulkanAdapter {
    s.setting_get("runtime.gpu_id")
        .ok()
        .flatten()
        .as_deref()
        .and_then(ls_infer::yolo::VulkanAdapter::parse)
        .unwrap_or_default()
}

pub(crate) fn migrate_runtime_gpu_identity(store: &ls_store::Store) {
    use ls_infer::yolo::VulkanAdapter;
    let saved = runtime_vulkan_adapter(store);
    if let VulkanAdapter::Luid(_) = saved {
        let stable = crate::gpu_enum::persistable_id(&crate::gpu_enum::adapters(), saved);
        if stable != saved {
            if let Err(error) = store.setting_set("runtime.gpu_id", &stable.id()) {
                eprintln!("[ls-infer] 无法保存 Vulkan 显卡 UUID: {error}");
            }
        }
    }
}

pub(crate) fn runtime_adapter(store: &ls_store::Store) -> Option<i32> {
    use ls_infer::yolo::VulkanAdapter::{Index, Luid, Uuid};
    if vulkan_requested(&runtime_backend(store)) {
        let all = crate::gpu_enum::adapters();
        match runtime_vulkan_adapter(store) {
            selection @ (Luid(_) | Uuid(_)) => {
                if let Some(index) = crate::gpu_enum::by_physical_id(&all, selection)
                    .and_then(|adapter| adapter.dxgi_index)
                {
                    return Some(index);
                }
            }
            Index(v_idx) => {
                if let Some(index) = crate::gpu_enum::by_physical_id(&all, Index(v_idx))
                    .and_then(|adapter| adapter.dxgi_index)
                {
                    return Some(index);
                }
            }
            ls_infer::yolo::VulkanAdapter::Auto => {}
        }
    }
    legacy_runtime_adapter(store)
}

fn legacy_runtime_adapter(store: &ls_store::Store) -> Option<i32> {
    store
        .setting_get("runtime.adapter_index")
        .ok()
        .flatten()
        .and_then(|value| value.parse().ok())
        .filter(|index| *index >= 0)
}

const SENSITIVITY_KEYS: [&str; 3] = ["detector.conf", "ppe.violation_conf", "ppe.wearing_conf"];
const SENSITIVITY_PRESETS: [(&str, [f32; 3]); 3] = [
    ("conservative", [0.50, 0.65, 0.40]),
    ("balanced", [0.40, 0.50, 0.40]),
    ("sensitive", [0.32, 0.42, 0.40]),
];

fn sensitivity_preset(store: &ls_store::Store) -> Option<&'static str> {
    let current = SENSITIVITY_KEYS.map(|key| {
        store
            .setting_get(key)
            .ok()
            .flatten()
            .and_then(|value| value.parse::<f32>().ok())
    });
    SENSITIVITY_PRESETS
        .iter()
        .find_map(|(name, settings)| (current == settings.map(Some)).then_some(*name))
}

/// PUT /api/detect/config——增量写（缺字段/空串=不变更；api_key 仅在给出非
/// "***" 且非空时改写并加密）。生效：运行中「跟随全局」的相机软重启。
pub(crate) async fn detect_config_put(
    State(st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    // 形校验先行（不合法整体拒绝，避免半套配置入库）
    let sensitivity = match body.get("sensitivity") {
        Some(value) => match SENSITIVITY_PRESETS
            .iter()
            .find(|(name, _)| value.as_str() == Some(*name))
        {
            Some((_, thresholds)) => Some(*thresholds),
            None => {
                return detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "灵敏度必须为保守、平衡或敏感",
                )
                .into_response()
            }
        },
        None => None,
    };
    let mode = body.get("mode").and_then(|v| v.as_str());
    if let Some(m) = mode {
        if !MODES.contains(&m) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "mode 必须是 local|api|cascade",
            )
            .into_response();
        }
    }
    let vlm = body.get("vlm");
    let provider = vlm.and_then(|v| v.get("provider")).and_then(|x| x.as_str());
    if let Some(p) = provider {
        if !PROVIDERS.contains(&p) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "provider 必须是 openai_compat|ollama|gemini",
            )
            .into_response();
        }
    }
    let cascade = body.get("cascade");
    let trig = cascade
        .and_then(|v| v.get("trigger"))
        .and_then(|x| x.as_str());
    if let Some(t) = trig {
        if !TRIGGERS.contains(&t) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "trigger 必须是 persons|rules|both",
            )
            .into_response();
        }
    }
    let on_neg = cascade
        .and_then(|v| v.get("on_negative"))
        .and_then(|x| x.as_str());
    if let Some(o) = on_neg {
        if !ON_NEGATIVE.contains(&o) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "on_negative 必须是 keep|suppress",
            )
            .into_response();
        }
    }
    let url_in = vlm
        .and_then(|v| v.get("url"))
        .and_then(|x| x.as_str())
        .map(|s| s.trim().to_string());
    if let Some(u) = &url_in {
        if !u.is_empty() && !u.starts_with("http://") && !u.starts_with("https://") {
            return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "url 必须是 http(s) 地址")
                .into_response();
        }
    }

    enum RestartScope {
        All,
        Verifier(Box<DetectCfg>),
        FollowingGlobal,
    }
    struct SavePlan {
        written: usize,
        restart: RestartScope,
        pipeline_steps: Vec<PipelineStepConfig>,
        recommended: Vec<PipelineStepConfig>,
        usage_count: u64,
        usage_budget: u64,
        usage_exhausted: bool,
    }

    let plan_res = st.pool.with_write(|s| {
        let data_dir = Path::new(&st.data_dir);
        let previous = DetectCfg::for_role(s, data_dir, "verifier");
        let mut writes: Vec<(String, String)> = Vec::new();
        let mut errs: Vec<String> = Vec::new();
        if let Some(thresholds) = sensitivity {
            writes.extend(
                SENSITIVITY_KEYS
                    .into_iter()
                    .zip(thresholds)
                    .map(|(key, value)| (key.into(), value.to_string())),
            );
        }
        if let Some(m) = mode {
            writes.push(("detect.mode".into(), m.into()));
        }
        if let Some(v) = vlm {
            if let Some(p) = v.get("provider").and_then(|x| x.as_str()) {
                writes.push(("detect.vlm.provider".into(), p.into()));
            }
            if let Some(u) = &url_in {
                writes.push(("detect.vlm.url".into(), u.trim_end_matches('/').into()));
            }
            if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                writes.push(("detect.vlm.model".into(), m.into()));
            }
            // api_key：非空且非掩码才改写（空串=清除）；加密失败拒绝保存（拒绝明文语义）
            if let Some(k) = v.get("api_key").and_then(|x| x.as_str()) {
                if k != "***" {
                    if k.is_empty() {
                        writes.push(("detect.vlm.api_key".into(), String::new()));
                    } else {
                        match fernet::protect(k, data_dir) {
                            Some(enc) => writes.push(("detect.vlm.api_key".into(), enc)),
                            None => {
                                errs.push("api_key 加密失败（密钥存储不可用），已拒绝保存".into())
                            }
                        }
                    }
                }
            }
            if let Some(t) = v.get("timeout_s").and_then(|x| x.as_u64()) {
                writes.push(("detect.vlm.timeout_s".into(), t.clamp(1, 120).to_string()));
            }
            if let Some(a) = v.get("allow_remote").and_then(|x| x.as_bool()) {
                writes.push((
                    "detect.vlm.allow_remote".into(),
                    if a { "1".into() } else { "0".into() },
                ));
            }
        }
        let mut backend_changed = false;
        let mut gpu_changed = false;
        let mut adapter_changed = false;
        let mut pipeline_changed = false;
        let effective_next_mode = mode
            .map(String::from)
            .unwrap_or_else(|| DetectCfg::load(s, data_dir).mode);
        if let Some(pipeline_val) = body.get("pipeline") {
            let Some(steps_val) = pipeline_val.get("steps") else {
                return Ok(Err(detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "pipeline.steps 必填",
                )
                .into_response()));
            };
            let Ok(steps) = serde_json::from_value::<Vec<PipelineStepConfig>>(steps_val.clone())
            else {
                return Ok(Err(detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "pipeline.steps 格式无效",
                )
                .into_response()));
            };
            match validate_pipeline_order(&effective_next_mode, &steps) {
                Ok(validated) => {
                    // LS-003：`api` 模式下前端固定展示 ppe_local=false，保存时不得覆写持久化的 ppe.enabled，
                    // 确保切回 local/cascade 时仍保留用户原有 PPE 开关设置。
                    if effective_next_mode != "api" {
                        pipeline_changed = true;
                        let ppe_on = validated
                            .iter()
                            .any(|st_cfg| st_cfg.id == "ppe_local" && st_cfg.enabled);
                        let coat_confirm_on = validated
                            .iter()
                            .any(|st_cfg| st_cfg.id == "coat_confirm" && st_cfg.enabled);
                        writes.push((
                            "ppe.enabled".into(),
                            if ppe_on { "1" } else { "0" }.into(),
                        ));
                        writes.push((
                            "ppe.coat_confirm_enabled".into(),
                            if coat_confirm_on { "1" } else { "0" }.into(),
                        ));
                    }
                }
                Err(msg) => {
                    return Ok(Err(
                        detail_err(StatusCode::UNPROCESSABLE_ENTITY, &msg).into_response()
                    ));
                }
            }
        }
        static RUNTIME_UPDATE: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _runtime_guard = body.get("runtime").map(|_| {
            RUNTIME_UPDATE
                .lock()
                .unwrap_or_else(|error| error.into_inner())
        });
        if let Some(rt) = body.get("runtime") {
            if !rt.is_object() {
                return Ok(Err(detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "runtime 必须是对象",
                )
                .into_response()));
            }
            let previous = runtime_backend(s);
            if let Some(ep_val) = rt.get("ep") {
                let ep_str = ep_val
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(ep_str.as_str(), "dml" | "auto" | "auto_vulkan" | "vulkan") {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        if ep_str == "cpu" {
                            "CPU 仅作为 GPU 不可用时的当次手动兜底，不能设为默认启动后端；请在 GPU 不可用提示中确认并设置全局 CPU 上限"
                        } else {
                            "请选择支持的 GPU 推理策略（auto / auto_vulkan / vulkan / dml）"
                        },
                    )
                    .into_response()));
                }
            }
            if let Some(request) = rt.get("backend").or_else(|| rt.get("ep")) {
                let backend = request
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if backend == "cpu" {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "CPU 仅作为 GPU 不可用时的当次手动兜底，不能设为默认启动后端；请在 GPU 不可用提示中确认并设置全局 CPU 上限",
                    )
                    .into_response()));
                }
                let normalized = if backend == "auto" {
                    if vulkan_gray_available() {
                        "auto_vulkan".to_string()
                    } else {
                        "dml".to_string()
                    }
                } else {
                    backend.clone()
                };
                if !matches!(normalized.as_str(), "dml" | "auto_vulkan" | "vulkan") {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "请选择支持的 GPU 推理策略（auto / auto_vulkan / vulkan / dml）",
                    )
                    .into_response()));
                }
                if vulkan_requested(&normalized)
                    && normalized != previous
                    && !vulkan_gray_available()
                {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "当前安装包未提供 Vulkan 灰度运行时",
                    )
                    .into_response()));
                }
                backend_changed = normalized != previous;
                writes.push(("runtime.backend".into(), normalized));
                writes.push(("runtime.ep".into(), "dml".into()));
            }
            if let Some(value) = rt.get("gpu_id") {
                use ls_infer::yolo::VulkanAdapter;
                let Some(requested) = value.as_str().and_then(VulkanAdapter::parse) else {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "请选择自动、列表中的物理显卡或有效的 Vulkan 设备编号",
                    )
                    .into_response()));
                };
                let selected = match requested {
                    VulkanAdapter::Luid(_) => {
                        crate::gpu_enum::persistable_id(&crate::gpu_enum::adapters(), requested)
                    }
                    _ => requested,
                };
                gpu_changed = selected != runtime_vulkan_adapter(s);
                writes.push(("runtime.gpu_id".into(), selected.id()));
            }
            if let Some(value) = rt.get("adapter_index") {
                let adapter = if value.is_null() {
                    None
                } else if let Some(index) = value
                    .as_i64()
                    .and_then(|index| i32::try_from(index).ok())
                    .filter(|index| {
                        crate::gpu_enum::adapters()
                            .iter()
                            .any(|adapter| adapter.dxgi_index == Some(*index))
                    })
                {
                    Some(index)
                } else {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "请选择列表中可用的 GPU",
                    )
                    .into_response()));
                };
                adapter_changed = adapter != legacy_runtime_adapter(s);
                writes.push((
                    "runtime.adapter_index".into(),
                    adapter.map_or_else(|| "-1".into(), |index| index.to_string()),
                ));
            }
        }
        if let Some(c) = cascade {
            let cur_cfg = DetectCfg::load(s, data_dir);
            let lo_in = c.get("conf_lo").and_then(|x| x.as_f64());
            let hi_in = c.get("conf_hi").and_then(|x| x.as_f64());
            let next_lo = lo_in.unwrap_or(cur_cfg.conf_lo);
            let next_hi = hi_in.unwrap_or(cur_cfg.conf_hi);
            if !(0.0..=1.0).contains(&next_lo)
                || !(0.0..=1.0).contains(&next_hi)
                || next_lo > next_hi
            {
                return Ok(Err(detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "conf_lo / conf_hi 必须在 0.0~1.0 且 conf_lo <= conf_hi",
                )
                .into_response()));
            }
            if let Some(t) = c.get("trigger").and_then(|x| x.as_str()) {
                writes.push(("detect.cascade.trigger".into(), t.into()));
            }
            if let Some(lo) = lo_in {
                writes.push(("detect.cascade.conf_lo".into(), lo.to_string()));
            }
            if let Some(hi) = hi_in {
                writes.push(("detect.cascade.conf_hi".into(), hi.to_string()));
            }
            if let Some(b) = c.get("daily_budget").and_then(|x| x.as_u64()) {
                writes.push(("detect.cascade.daily_budget".into(), b.to_string()));
            }
            if let Some(seconds) = c.get("person_window_s").and_then(|x| x.as_u64()) {
                writes.push((
                    "detect.cascade.person_window_s".into(),
                    seconds.min(MAX_PERSON_REVIEW_WINDOW_S).to_string(),
                ));
            }
            if let Some(o) = c.get("on_negative").and_then(|x| x.as_str()) {
                writes.push(("detect.cascade.on_negative".into(), o.into()));
            }
        }
        // LS-050：自定义 VLM 提示词（空字符串=清除恢复默认），限长 4000
        if let Some(p) = body.get("vlm_prompt").and_then(|x| x.as_str()) {
            if p.chars().count() > 4000 {
                return Ok(Err(detail_err(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    "vlm_prompt 超过 4000 字符",
                )
                .into_response()));
            }
            writes.push(("detect.vlm_prompt".into(), p.trim().to_string()));
        }
        // LS-050：性能开关（Motion Gate）——即时生效，worker 下次取帧即读新值
        if let Some(perf) = body.get("perf") {
            if let Some(value) = perf.get("motion_event_recording").and_then(Value::as_bool) {
                writes.push((
                    "perf.motion_event_recording".into(),
                    if value { "1" } else { "0" }.into(),
                ));
            }
            if let Some(e) = perf.get("motion_gate_enabled").and_then(|x| x.as_bool()) {
                writes.push((
                    "perf.motion_gate_enabled".into(),
                    if e { "1".into() } else { "0".into() },
                ));
            }
            if let Some(t) = perf.get("motion_threshold").and_then(|x| x.as_f64()) {
                if !t.is_finite() || t < 0.0 || t > 255.0 {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "perf.motion_threshold 必须在 0~255",
                    )
                    .into_response()));
                }
                writes.push(("perf.motion_threshold".into(), t.to_string()));
            }
        }
        // 先检查错误再落库，避免 api_key 加密失败时出现半套配置写入
        if !errs.is_empty() {
            return Ok(Err(detail_err(
                StatusCode::INTERNAL_SERVER_ERROR,
                &errs.join("；"),
            )
            .into_response()));
        }
        // 若存在 detect.profiles 且本次修改了 vlm 字段，同步更新当前启用档案消除影子覆盖
        if let Some(v) = vlm {
            let mut list = profiles_load(s, data_dir);
            if !list.is_empty() {
                let act = active_profile_id(s);
                let target_idx = act
                    .as_deref()
                    .and_then(|id| list.iter().position(|p| p.id == id))
                    .unwrap_or(0);
                let p = &mut list[target_idx];
                if let Some(pr) = v.get("provider").and_then(|x| x.as_str()) {
                    p.provider = pr.to_string();
                }
                if let Some(u) = &url_in {
                    p.url = u.trim_end_matches('/').to_string();
                }
                if let Some(m) = v.get("model").and_then(|x| x.as_str()) {
                    p.model = m.to_string();
                }
                if let Some(k) = v.get("api_key").and_then(|x| x.as_str()) {
                    if k != "***" {
                        p.api_key = k.to_string();
                    }
                }
                if let Some(t) = v.get("timeout_s").and_then(|x| x.as_u64()) {
                    p.timeout_s = t.clamp(1, 120);
                }
                if let Some(a) = v.get("allow_remote").and_then(|x| x.as_bool()) {
                    p.allow_remote = a;
                }
                if let Err(e) = profiles_store(s, data_dir, &list) {
                    return Ok(Err(
                        detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e).into_response()
                    ));
                }
            }
        }
        let tx = s.conn().unchecked_transaction()?;
        for (k, v) in &writes {
            s.setting_set(k, v)?;
        }
        tx.commit()?;
        if backend_changed || gpu_changed || adapter_changed {
            ls_infer::ort_session::select_directml_adapter(runtime_adapter(s));
            st.faces.reset_model();
        }
        let restart = if backend_changed
            || gpu_changed
            || adapter_changed
            || sensitivity.is_some()
            || pipeline_changed
        {
            RestartScope::All
        } else if vlm.is_some()
            || cascade.is_some()
            || body.get("mode").is_some()
            || body.get("vlm_prompt").is_some()
        {
            RestartScope::Verifier(Box::new(previous))
        } else {
            RestartScope::FollowingGlobal
        };
        let cfg = DetectCfg::load(s, data_dir);
        let usage = usage_today(s, &cfg);
        let pipeline = load_pipeline_config(s, &cfg.mode);
        Ok(Ok(SavePlan {
            written: writes.len(),
            restart,
            pipeline_steps: pipeline.steps,
            recommended: recommended_pipeline(&cfg.mode),
            usage_count: usage.count,
            usage_budget: usage.budget,
            usage_exhausted: usage.exhausted(),
        }))
    });
    let plan = match plan_res {
        Ok(Ok(plan)) => plan,
        Ok(Err(resp)) => return resp,
        Err(_) => return server_err(),
    };
    let st2 = st.clone();
    let restarted = tokio::task::spawn_blocking(move || match plan.restart {
        RestartScope::All => crate::worker::restart_all_running_unlocked(&st2),
        RestartScope::Verifier(previous) => reload_verifier_unlocked(&st2, &previous),
        RestartScope::FollowingGlobal => crate::worker::restart_following_global_unlocked(&st2),
    })
    .await
    .unwrap_or(0);
    Json(json!({
        "ok": true, "written": plan.written, "restarted": restarted,
        "pipeline": {"steps": plan.pipeline_steps, "recommended": plan.recommended},
        "usage": {"count": plan.usage_count, "budget": plan.usage_budget,
                  "exhausted": plan.usage_exhausted},
    }))
    .into_response()
}

/// POST /api/detect/runtime/cpu-consent —— GPU 不可用后，经用户当次知情同意并应用全局 CPU 硬上限后恢复指定任务。
pub(crate) async fn runtime_cpu_consent(
    State(st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    let task_ids: Vec<String> = body
        .get("task_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::trim).map(String::from))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_else(|| {
            st.compute
                .paused_tasks()
                .into_iter()
                .map(|t| t.task_id)
                .collect()
        });
    let Some(cap_percent) = body
        .get("cap_percent")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cap_percent 必须为 10~90 的整数百分比",
        )
        .into_response();
    };
    if let Err(err) = st.compute.approve_cpu(&task_ids, cap_percent) {
        return detail_err(StatusCode::CONFLICT, &err).into_response();
    }
    let restarted = with_store(&st, |s| {
        let _ = crate::compute::save_preferred_cap(s, cap_percent);
        let mut started = Vec::new();
        for task in &task_ids {
            if let Some(cid_str) = task.strip_prefix("camera:") {
                if let Ok(cid) = cid_str.parse::<i64>() {
                    if let Ok(Some(true)) =
                        crate::handlers::cameras::start_camera_worker(&st, s, cid)
                    {
                        started.push(cid);
                    }
                }
            }
        }
        Ok(Json(json!({
            "ok": true,
            "restarted_cameras": started,
            "compute": st.compute.status(&crate::gpu_enum::adapters()),
        }))
        .into_response())
    });
    restarted
}

/// PUT /api/detect/runtime/cpu-cap —— 实时调整全局 CPU 总占用上限；若操作系统执行失败则立即重暂停全部降级任务。
pub(crate) async fn runtime_cpu_cap(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let Some(cap_percent) = body
        .get("cap_percent")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
    else {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "cap_percent 必须为 10~90 的整数百分比",
        )
        .into_response();
    };
    tokio::task::spawn_blocking(move || match st.compute.update_cpu_cap(cap_percent) {
        Ok(applied) => with_store(&st, |s| {
            let _ = crate::compute::save_preferred_cap(s, applied);
            Ok(Json(json!({
                "ok": true,
                "cap_percent": applied,
                "compute": st.compute.status(&crate::gpu_enum::adapters()),
            }))
            .into_response())
        }),
        Err(cap_err) => {
            // LS-000 严格两段撤销（锁外执行，消除 TOCTOU）：
            // 1. 停止 local_vlm 与全部被撤销相机 worker 并强制等待线程退出；
            // 2. 等待在途 semantic/local_face/model_validate CPU 任务结束；
            // 3. 全部停稳后再解除操作系统级 CPU 硬上限；
            // 4. 短事务回写暂停标签。
            if cap_err.revoked_tasks.iter().any(|t| t == "local_vlm") {
                st.local_vlm.stop();
                st.compute.mark_paused(
                    "local_vlm",
                    "本地离线多模态",
                    "local_vlm",
                    &cap_err.detail,
                    None,
                );
            }
            let cids: Vec<i64> = cap_err
                .revoked_tasks
                .iter()
                .filter_map(|t| t.strip_prefix("camera:")?.parse::<i64>().ok())
                .collect();
            if !cids.is_empty() {
                crate::worker::stop_workers_without_clearing_cap(&st, &cids, "gpu_paused", true);
            }
            let _ = st
                .compute
                .wait_inflight_cpu_idle(std::time::Duration::from_secs(5));
            st.compute.finish_clear_cap_if_idle();
            if !cids.is_empty() {
                let _ = st.pool.with_read(|s| {
                    for &cid in &cids {
                        let label = s
                            .camera(cid)
                            .ok()
                            .flatten()
                            .map(|c| c.name)
                            .unwrap_or_else(|| format!("摄像头 #{cid}"));
                        st.compute.mark_paused(
                            format!("camera:{cid}"),
                            label,
                            "camera",
                            &cap_err.detail,
                            None,
                        );
                    }
                    Ok(())
                });
            }
            detail_err(StatusCode::CONFLICT, &cap_err.detail).into_response()
        }
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// POST /api/detect/runtime/retry-gpu —— 严格两段撤销临时 CPU 同意与全局 CPU 上限（先阻止并停妥所有降级任务与在途 CPU 推理，再解除限额），最后在 GPU 上重试。
pub(crate) async fn runtime_retry_gpu(State(st): State<Shared>) -> Response {
    tokio::task::spawn_blocking(move || {
        let mut cids = std::collections::BTreeSet::new();
        for task in st.compute.paused_tasks() {
            if let Some(cid) = task
                .task_id
                .strip_prefix("camera:")
                .and_then(|v| v.parse::<i64>().ok())
            {
                cids.insert(cid);
            }
        }
        let mut revoked_cameras = std::collections::HashSet::new();
        for task in st.compute.begin_revoke_all() {
            if let Some(cid) = task
                .strip_prefix("camera:")
                .and_then(|v| v.parse::<i64>().ok())
            {
                cids.insert(cid);
                revoked_cameras.insert(cid);
            } else if task == "local_vlm" {
                st.local_vlm.stop();
            }
        }
        let cids_vec: Vec<i64> = cids.iter().copied().collect();
        let revoked_cids: Vec<i64> = cids_vec
            .iter()
            .copied()
            .filter(|cid| revoked_cameras.contains(cid))
            .collect();
        let other_cids: Vec<i64> = cids_vec
            .iter()
            .copied()
            .filter(|cid| !revoked_cameras.contains(cid))
            .collect();
        if !revoked_cids.is_empty() {
            crate::worker::stop_workers_without_clearing_cap(&st, &revoked_cids, "stopped", true);
        }
        if !other_cids.is_empty() {
            crate::worker::stop_workers_without_clearing_cap(&st, &other_cids, "stopped", false);
        }
        let _ = st
            .compute
            .wait_inflight_cpu_idle(std::time::Duration::from_secs(5));
        st.compute.finish_clear_cap_if_idle();
        with_store(&st, |s| {
            let mut restarted = Vec::new();
            for cid in cids_vec {
                if let Ok(Some(true)) = crate::handlers::cameras::start_camera_worker(&st, s, cid) {
                    restarted.push(cid);
                }
            }
            Ok(Json(json!({
                "ok": true,
                "retried_cameras": restarted,
                "compute": st.compute.status(&crate::gpu_enum::adapters()),
            }))
            .into_response())
        })
    })
    .await
    .unwrap_or_else(|_| server_err())
}

// ---- 多接入档案 handlers（0.4.0）----

/// GET /api/detect/profiles——档案列表 + 当前启用；无存量时把旧单配置作为
/// 虚拟「默认服务」返回（legacy_fallback=true，首次保存即落库迁移）。
pub(crate) async fn detect_profiles_get(State(st): State<Shared>) -> Response {
    with_store(&st, |s| {
        let data_dir = Path::new(&st.data_dir);
        let stored = profiles_load(s, data_dir);
        let (list, legacy) = if stored.is_empty() {
            let cfg = DetectCfg::load_legacy(s, data_dir);
            let list = if cfg.url.is_empty() {
                Vec::new()
            } else {
                vec![legacy_profile(&cfg)]
            };
            (list, true)
        } else {
            (stored, false)
        };
        let active = active_profile_id(s)
            .filter(|id| list.iter().any(|p| &p.id == id))
            .unwrap_or_else(|| list.first().map(|p| p.id.clone()).unwrap_or_default());
        Ok(Json(json!({
            "active": active,
            "legacy_fallback": legacy,
            "profiles": list.iter().map(profile_json).collect::<Vec<_>>(),
        }))
        .into_response())
    })
}

/// POST /api/detect/profiles——新增或更新（按 id；无 id = 新增，自动分配 pN）。
/// api_key 缺省/`***`=保持不变，空串=清除；保存后若是唯一/启用档案则软重启生效。
pub(crate) async fn detect_profile_upsert(
    State(st): State<Shared>,
    Json(body): Json<Value>,
) -> Response {
    let provider_in = body.get("provider").and_then(|v| v.as_str());
    if let Some(p) = provider_in {
        if !PROVIDERS.contains(&p) {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "provider 必须是 openai_compat|ollama|gemini",
            )
            .into_response();
        }
    }
    let url_in = body
        .get("url")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().trim_end_matches('/').to_string());
    if let Some(u) = &url_in {
        if !u.is_empty() && !u.starts_with("http://") && !u.starts_with("https://") {
            return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "url 必须是 http(s) 地址")
                .into_response();
        }
    }
    let saved = st.pool.with_write(|s| {
        let data_dir = Path::new(&st.data_dir);
        let previous = DetectCfg::for_role(s, data_dir, "verifier");
        let mut list = profiles_load(s, data_dir);
        let id_in = body
            .get("id")
            .and_then(|v| v.as_str())
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());
        let idx = id_in
            .as_ref()
            .and_then(|id| list.iter().position(|p| &p.id == id));
        let id = match (idx, id_in) {
            (Some(i), _) => list[i].id.clone(),
            (None, Some(id)) => {
                if !id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
                {
                    return Ok(Err(detail_err(
                        StatusCode::UNPROCESSABLE_ENTITY,
                        "档案 id 只能包含字母、数字、- 和 _",
                    )
                    .into_response()));
                }
                id
            }
            (None, None) => next_profile_id(&list),
        };
        let mut p = match idx {
            Some(i) => list[i].clone(),
            None if list.is_empty() && id == "default" => {
                // LS-041：虚拟旧档案首次保存时继承旧 detect.vlm.* 基线，防止丢失原加密密钥
                let legacy = DetectCfg::load_legacy(s, data_dir);
                Profile {
                    id: id.clone(),
                    name: "默认服务".into(),
                    provider: legacy.provider,
                    url: legacy.url,
                    model: legacy.model,
                    api_key: legacy.api_key,
                    timeout_s: legacy.timeout_s,
                    allow_remote: legacy.allow_remote,
                }
            }
            None => Profile {
                id: id.clone(),
                name: "API 服务".into(),
                provider: "openai_compat".into(),
                url: String::new(),
                model: String::new(),
                api_key: String::new(),
                timeout_s: 30,
                allow_remote: false,
            },
        };
        if let Some(n) = body.get("name").and_then(|v| v.as_str()) {
            let n = n.trim();
            if !n.is_empty() {
                p.name = n.to_string();
            }
        }
        if let Some(v) = provider_in {
            p.provider = v.to_string();
        }
        if let Some(u) = &url_in {
            p.url = u.clone();
        }
        if let Some(m) = body.get("model").and_then(|v| v.as_str()) {
            p.model = m.trim().to_string();
        }
        if let Some(t) = body.get("timeout_s").and_then(|v| v.as_u64()) {
            p.timeout_s = t.clamp(1, 120);
        }
        if let Some(a) = body.get("allow_remote").and_then(|v| v.as_bool()) {
            p.allow_remote = a;
        }
        if let Some(k) = body.get("api_key").and_then(|v| v.as_str()) {
            if k != "***" {
                p.api_key = k.trim().to_string();
            }
        }
        match idx {
            Some(i) => list[i] = p.clone(),
            None => list.push(p.clone()),
        }
        if let Err(e) = profiles_store(s, data_dir, &list) {
            return Ok(Err(
                detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e).into_response()
            ));
        }
        // 首个档案默认启用；显式 activate=true 也切到该档案
        let want_active = body
            .get("activate")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cur_active = active_profile_id(s).unwrap_or_default();
        if cur_active.is_empty() || (want_active && cur_active != p.id) {
            s.setting_set("detect.active_profile", &p.id)?;
        }
        let active_now = active_profile_id(s).unwrap_or_default();
        Ok(Ok((previous, profile_json(&p), active_now)))
    });
    let (previous, profile, active_now) = match saved {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(_) => return server_err(),
    };
    let st2 = st.clone();
    let restarted = tokio::task::spawn_blocking(move || reload_verifier_unlocked(&st2, &previous))
        .await
        .unwrap_or(0);
    Json(json!({
        "ok": true,
        "profile": profile,
        "active": active_now,
        "restarted": restarted,
    }))
    .into_response()
}

/// POST /api/detect/profiles/{id}/activate——切换启用档案并软重启跟随全局的相机。
pub(crate) async fn detect_profile_activate(
    State(st): State<Shared>,
    AxPath(id): AxPath<String>,
) -> Response {
    let saved = st.pool.with_write(|s| {
        let data_dir = Path::new(&st.data_dir);
        let previous = DetectCfg::for_role(s, data_dir, "verifier");
        let list = profiles_load(s, data_dir);
        let Some(p) = list.iter().find(|p| p.id == id) else {
            return Ok(Err(
                detail_err(StatusCode::NOT_FOUND, "档案不存在").into_response()
            ));
        };
        s.setting_set("detect.active_profile", &p.id)?;
        Ok(Ok((previous, p.id.clone(), profile_json(p))))
    });
    let (previous, active_id, profile) = match saved {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(_) => return server_err(),
    };
    let st2 = st.clone();
    let restarted = tokio::task::spawn_blocking(move || reload_verifier_unlocked(&st2, &previous))
        .await
        .unwrap_or(0);
    Json(json!({
        "ok": true, "active": active_id, "restarted": restarted,
        "profile": profile,
    }))
    .into_response()
}

/// DELETE /api/detect/profiles/{id}——删除档案；删当前启用项则回退到第一个。
pub(crate) async fn detect_profile_delete(
    State(st): State<Shared>,
    AxPath(id): AxPath<String>,
) -> Response {
    let saved = st.pool.with_write(|s| {
        let data_dir = Path::new(&st.data_dir);
        let previous = DetectCfg::for_role(s, data_dir, "verifier");
        let mut list = profiles_load(s, data_dir);
        let before = list.len();
        list.retain(|p| p.id != id);
        if list.len() == before {
            return Ok(Err(
                detail_err(StatusCode::NOT_FOUND, "档案不存在").into_response()
            ));
        }
        if let Err(e) = profiles_store(s, data_dir, &list) {
            return Ok(Err(
                detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e).into_response()
            ));
        }
        let cur = active_profile_id(s).unwrap_or_default();
        if cur == id {
            let next = list.first().map(|p| p.id.clone()).unwrap_or_default();
            s.setting_set("detect.active_profile", &next)?;
        }
        Ok(Ok((
            previous,
            active_profile_id(s).unwrap_or_default(),
            list.len(),
        )))
    });
    let (previous, active_now, count) = match saved {
        Ok(Ok(v)) => v,
        Ok(Err(resp)) => return resp,
        Err(_) => return server_err(),
    };
    let st2 = st.clone();
    let restarted = tokio::task::spawn_blocking(move || reload_verifier_unlocked(&st2, &previous))
        .await
        .unwrap_or(0);
    Json(json!({
        "ok": true, "active": active_now,
        "count": count, "restarted": restarted,
    }))
    .into_response()
}

/// POST /api/detect/models——连通性检查 + 拉取上游模型清单（自动填充）。
/// body: {id?, provider?, url?, api_key?, timeout_s?}；给 id 时缺省字段与密钥
/// 取自该档案（免重复输入）。只发 GET /models（不发送监控画面）。
pub(crate) async fn detect_models(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    let mut provider = body
        .get("provider")
        .and_then(|v| v.as_str())
        .unwrap_or("openai_compat")
        .to_string();
    let mut url = body
        .get("url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let mut key = body
        .get("api_key")
        .and_then(|v| v.as_str())
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty() && v != "***")
        .unwrap_or_default();
    let mut timeout_s = body
        .get("timeout_s")
        .and_then(|v| v.as_u64())
        .unwrap_or(15)
        .clamp(3, 120);
    if let Some(id) = body.get("id").and_then(|v| v.as_str()) {
        if let Ok(s) = ls_store::Store::open(&st.db_path) {
            let data_dir = Path::new(&st.data_dir);
            if let Some(p) = profiles_load(&s, data_dir).into_iter().find(|p| p.id == id) {
                if url.is_empty() {
                    url = p.url.clone();
                }
                if key.is_empty() {
                    key = p.api_key.clone();
                }
                if body.get("provider").is_none() {
                    provider = p.provider.clone();
                }
                if body.get("timeout_s").is_none() {
                    timeout_s = p.timeout_s.clamp(3, 120);
                }
            }
        }
    }
    if url.is_empty() {
        return detail_err(StatusCode::UNPROCESSABLE_ENTITY, "未配置 API 地址").into_response();
    }
    if !PROVIDERS.contains(&provider.as_str()) {
        return detail_err(
            StatusCode::UNPROCESSABLE_ENTITY,
            "provider 必须是 openai_compat|ollama|gemini",
        )
        .into_response();
    }
    tokio::task::spawn_blocking(move || {
        let started = std::time::Instant::now();
        match crate::vlm::list_models(&provider, &url, &key, timeout_s) {
            Ok(models) => Json(json!({
                "ok": true,
                "provider": provider,
                "url": url.trim_end_matches('/'),
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "models": models,
                "count": models.len(),
            }))
            .into_response(),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(json!({
                    "ok": false,
                    "provider": provider,
                    "url": url.trim_end_matches('/'),
                    "elapsed_ms": started.elapsed().as_millis() as u64,
                    "models": [],
                    "detail": e,
                })),
            )
                .into_response(),
        }
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// POST /api/detect/test——「测试连接」：用当前配置对一张测试图发一次真实判定。
/// body: {"camera_id": <可选>}；给了且 worker 在跑 → 取该路最新帧，否则内置样张。
/// 返回判定 JSON / 耗时 / 错误（不落事件）。
pub(crate) async fn detect_test(State(st): State<Shared>, Json(body): Json<Value>) -> Response {
    tokio::task::spawn_blocking(move || {
        let Some(s) = ls_store::Store::open(&st.db_path).ok() else {
            return server_err();
        };
        let cfg = DetectCfg::load(&s, Path::new(&st.data_dir));
        if cfg.url.is_empty() {
            return detail_err(
                StatusCode::UNPROCESSABLE_ENTITY,
                "未配置 API 地址（detect.vlm.url）",
            )
            .into_response();
        }
        if !cfg.compliance_ok() {
            return detail_err(
                StatusCode::FORBIDDEN,
                "外部服务未授权：URL 非回环时需勾选「允许将截图发送到该外部服务」",
            )
            .into_response();
        }
        // 测试图：优先取运行中相机的最新帧，否则内置纯色样张
        let Some(slot) = crate::vlm::ReviewSlot::acquire() else {
            return detail_err(StatusCode::SERVICE_UNAVAILABLE, crate::vlm::REVIEW_BUSY);
        };
        let jpeg: Option<Vec<u8>> = body
            .get("camera_id")
            .and_then(|v| v.as_i64())
            .and_then(|cid| st.workers.get(cid))
            .and_then(|h| {
                let g = h.latest_jpeg.lock().ok()?;
                g.as_ref().map(|frame| frame.jpeg.to_vec())
            });
        let jpeg = match jpeg {
            Some(j) if !j.is_empty() => j,
            _ => built_in_sample_jpeg(),
        };
        if jpeg.is_empty() {
            return detail_err(StatusCode::INTERNAL_SERVER_ERROR, "测试图编码失败").into_response();
        }
        let started = std::time::Instant::now();
        let vlm_cfg = cfg.to_vlm_cfg();
        let prepared = crate::vlm::prepare_visual(
            &slot,
            &vlm_cfg,
            &cfg.effective_prompt(),
            std::slice::from_ref(&jpeg),
        );
        let (blocked, count) = if prepared.is_ok() {
            usage_try_consume(&s, &cfg, cfg.mode == "cascade")
        } else {
            (false, usage_today(&s, &cfg).count)
        };
        let exhausted = cfg.daily_budget > 0 && count >= cfg.daily_budget;
        let usage_json = json!({"count": count, "exhausted": exhausted});
        if blocked {
            return (
                StatusCode::TOO_MANY_REQUESTS,
                Json(
                    json!({"detail": "今日 API 复核预算已用尽（detect.cascade.daily_budget）",
                            "usage": usage_json}),
                ),
            )
                .into_response();
        }
        match prepared.and_then(crate::vlm::PreparedVisual::verdict) {
            Ok(v) => Json(json!({
                "ok": true,
                "elapsed_ms": started.elapsed().as_millis() as u64,
                "verdict": v,
                "usage": usage_json,
            }))
            .into_response(),
            Err(e) => (
                StatusCode::BAD_GATEWAY,
                Json(
                    json!({"ok": false, "elapsed_ms": started.elapsed().as_millis() as u64,
                            "detail": e, "usage": usage_json}),
                ),
            )
                .into_response(),
        }
    })
    .await
    .unwrap_or_else(|_| server_err())
}

/// 内置样张：640×360 纯色 BGR → JPEG（连通性测试；判定内容无关紧要）。
fn built_in_sample_jpeg() -> Vec<u8> {
    let w = 640usize;
    let h = 360usize;
    let mut bgr = Vec::with_capacity(w * h * 3);
    for y in 0..h {
        for x in 0..w {
            // 深蓝底 + 中央浅色块（给模型一点非均匀内容）；i32 差值防 usize 下溢
            let dx = (x as i64 - (w / 2) as i64).pow(2);
            let dy = (y as i64 - (h / 2) as i64).pow(2);
            let center = dx + dy < 80 * 80;
            if center {
                bgr.extend_from_slice(&[200, 210, 220]);
            } else {
                bgr.extend_from_slice(&[80, 60, 40]);
            }
        }
    }
    ls_analyzer::evidence::encode_jpeg_bgr(&bgr, w as u32, h as u32).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seed() -> (tempfile::TempDir, ls_store::Store) {
        let dir = tempfile::tempdir().unwrap();
        let s = ls_store::Store::open(dir.path().join("t.db").to_str().unwrap()).unwrap();
        let _ = s.ensure_schema();
        let _ = s.migrate();
        (dir, s)
    }

    #[test]
    fn defaults_when_no_db_no_env() {
        let (_dir, s) = seed();
        let cfg = DetectCfg::load(&s, _dir.path());
        assert_eq!(cfg.mode, "local");
        assert!(!cfg.vlm_enabled());
        assert_eq!(cfg.daily_budget, 200);
    }

    #[test]
    fn vlm_prompt_custom_and_fallback() {
        let (_dir, s) = seed();
        let cfg = DetectCfg::load(&s, _dir.path());
        assert!(cfg.vlm_prompt.is_empty());
        assert!(cfg.effective_prompt().contains("实验室安全监控分析员")); // 默认提示词
        s.setting_set("detect.vlm_prompt", "只数人数，输出 JSON")
            .unwrap();
        let cfg = DetectCfg::load(&s, _dir.path());
        assert_eq!(cfg.effective_prompt(), "只数人数，输出 JSON");
        // 4000 字符上限
        let long = "x".repeat(5000);
        s.setting_set("detect.vlm_prompt", &long).unwrap();
        let cfg = DetectCfg::load(&s, _dir.path());
        assert_eq!(cfg.vlm_prompt.chars().count(), 4000);
    }

    #[test]
    fn perf_config_defaults_and_values() {
        let (_dir, s) = seed();
        let p = perf_config(&s);
        assert_eq!(p["motion_gate_enabled"], false);
        assert_eq!(
            p["motion_threshold"],
            ls_analyzer::motion::DEFAULT_MOTION_THRESHOLD
        );
        s.setting_set("perf.motion_gate_enabled", "1").unwrap();
        s.setting_set("perf.motion_threshold", "3.5").unwrap();
        let p = perf_config(&s);
        assert_eq!(p["motion_gate_enabled"], true);
        assert_eq!(p["motion_threshold"], 3.5);
    }

    #[test]
    fn db_overrides_env_and_defaults() {
        let (_dir, s) = seed();
        s.setting_set("detect.mode", "cascade").unwrap();
        s.setting_set("detect.cascade.daily_budget", "50").unwrap();
        let cfg = DetectCfg::load(&s, _dir.path());
        assert_eq!(cfg.mode, "cascade");
        assert_eq!(cfg.daily_budget, 50);
    }

    #[test]
    fn api_key_encrypted_roundtrip_and_mask() {
        let (dir, s) = seed();
        let enc = fernet::protect("sk-secret", dir.path()).unwrap();
        assert!(enc.starts_with("enc:v1:"));
        s.setting_set("detect.vlm.api_key", &enc).unwrap();
        s.setting_set("detect.vlm.url", "http://127.0.0.1:8899")
            .unwrap();
        s.setting_set("detect.mode", "api").unwrap();
        let cfg = DetectCfg::load(&s, dir.path());
        assert_eq!(cfg.api_key, "sk-secret");
        // 回环 URL 无需远程确认即可用
        assert!(cfg.vlm_enabled());
    }

    #[test]
    fn per_camera_override_ignores_global_mode_gate() {
        // UX2 回归：全局 mode=local + 回环 URL 时，per-camera vlm/cascade 覆盖
        // 必须能工作（compliance_ok 与全局 mode 解耦；vlm_enabled 仍受模式门控）
        let (dir, s) = seed();
        s.setting_set("detect.vlm.url", "http://127.0.0.1:8899")
            .unwrap();
        // 全局 mode 缺省 local
        let cfg = DetectCfg::load(&s, dir.path());
        assert_eq!(cfg.mode, "local");
        assert!(!cfg.vlm_enabled(), "全局 local → API 层不可用");
        assert!(cfg.compliance_ok(), "合规门独立判定（回环免确认）");
        // effective_mode 的 per-camera 覆盖语义（worker 层组合）
        assert_eq!(effective_mode("vlm", &cfg.mode), "api");
        assert_eq!(effective_mode("cascade", &cfg.mode), "cascade");
    }

    #[test]
    fn remote_url_requires_allow_remote() {
        let (dir, s) = seed();
        s.setting_set("detect.vlm.url", "https://api.example.com")
            .unwrap();
        s.setting_set("detect.mode", "api").unwrap();
        let cfg = DetectCfg::load(&s, dir.path());
        assert!(!cfg.vlm_enabled(), "远程未确认必须拒绝");
        s.setting_set("detect.vlm.allow_remote", "1").unwrap();
        let cfg = DetectCfg::load(&s, dir.path());
        assert!(cfg.vlm_enabled(), "DB 确认位放行");
        let _ = dir;
    }

    #[test]
    fn effective_mode_matrix() {
        assert_eq!(effective_mode("default", "cascade"), "cascade");
        assert_eq!(effective_mode("", "api"), "api");
        assert_eq!(effective_mode("rust", "api"), "local");
        assert_eq!(effective_mode("python", "api"), "local");
        assert_eq!(effective_mode("vlm", "local"), "api");
        assert_eq!(effective_mode("cascade", "local"), "cascade");
        assert_eq!(effective_mode("bogus", "cascade"), "cascade");
    }

    #[test]
    fn cascade_trigger_grey_band() {
        let mut cfg = DetectCfg::default(); // conf_lo=0.35 conf_hi=0.65 trigger=both
        assert!(cascade_should_review(&cfg, 1, 0.50, false), "灰区人员→复核");
        assert!(
            !cascade_should_review(&cfg, 1, 0.20, false),
            "低置信噪声→不复核"
        );
        assert!(
            !cascade_should_review(&cfg, 1, 0.90, false),
            "高置信本地已定→省钱不复核"
        );
        assert!(cascade_should_review(&cfg, 0, 0.0, true), "规则命中→恒复核");
        assert!(
            !cascade_should_review(&cfg, 0, 0.0, false),
            "无人无规则→0 API 调用"
        );
        cfg.trigger = "rules".into();
        assert!(
            !cascade_should_review(&cfg, 1, 0.50, false),
            "persons 模式忽略人员触发"
        );
        cfg.trigger = "persons".into();
        assert!(
            !cascade_should_review(&cfg, 0, 0.50, true),
            "rules 模式忽略规则触发"
        );
    }

    #[test]
    fn usage_commit_rolls_back_if_person_marker_cannot_be_saved() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("budget.db");
        crate::tests::helpers::seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        let cfg = DetectCfg {
            daily_budget: 1,
            ..Default::default()
        };
        let failed = usage_commit(&store, &cfg, true, || {
            store.setting_set("fixture.review.marker", "sent")?;
            Err(rusqlite::Error::InvalidQuery)
        });
        assert!(failed.is_err());
        assert_eq!(usage_today(&store, &cfg).count, 0);
        assert!(store
            .setting_get("fixture.review.marker")
            .unwrap()
            .is_none());

        assert_eq!(
            usage_commit(&store, &cfg, true, || {
                store
                    .setting_set("fixture.review.marker", "sent")
                    .map(|_| ())
            })
            .unwrap(),
            (false, 1)
        );
        assert_eq!(
            store
                .setting_get("fixture.review.marker")
                .unwrap()
                .as_deref(),
            Some("sent")
        );
        assert_eq!(
            usage_commit(&store, &cfg, true, || {
                panic!("a budget rejection must not write a marker")
            })
            .unwrap(),
            (true, 1)
        );
    }

    #[test]
    fn usage_counts_and_budget_rollover() {
        let (_dir, s) = seed();
        let cfg = DetectCfg {
            daily_budget: 3,
            ..Default::default()
        };
        let (ex, n) = usage_bump(&s, &cfg);
        assert!(!ex);
        assert_eq!(n, 1);
        let (ex, n) = usage_bump(&s, &cfg);
        assert!(!ex);
        assert_eq!(n, 2);
        let (ex, n) = usage_bump(&s, &cfg);
        assert!(ex, "count 达到 budget=3 时即视为耗尽");
        assert_eq!(n, 3);
        assert!(usage_today(&s, &cfg).exhausted());
        // 跨天归零：把 usage.date 改成昨天
        s.setting_set("detect.usage.date", "2000-01-01").unwrap();
        let u = usage_today(&s, &cfg);
        assert_eq!(u.count, 0, "跨天计数归零");
        assert!(!u.exhausted());
    }

    #[test]
    fn budget_zero_means_unlimited() {
        let (_dir, s) = seed();
        let cfg = DetectCfg {
            daily_budget: 0,
            ..Default::default()
        };
        for _ in 0..10 {
            let (ex, _) = usage_bump(&s, &cfg);
            assert!(!ex);
        }
    }

    #[tokio::test]
    async fn api_mode_pipeline_save_does_not_overwrite_persisted_ppe_enabled() {
        use crate::tests::helpers::{body_json, req, seed_schema, test_state_cfg_dir};
        use axum::http::StatusCode;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("api_ppe_preserve.db");
        seed_schema(&db);
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.setting_set("ppe.enabled", "1").unwrap();
        store.setting_set("ppe.coat_confirm_enabled", "1").unwrap();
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
            "/api/detect/config",
            Some(json!({
                "mode": "api",
                "pipeline": {
                    "steps": [
                        {"id": "person_detect", "enabled": true},
                        {"id": "ppe_local", "enabled": false},
                        {"id": "coat_confirm", "enabled": false},
                        {"id": "vlm_review", "enabled": true}
                    ]
                }
            })),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            store.setting_get("ppe.enabled").unwrap().as_deref(),
            Some("1")
        );
        assert_eq!(
            store
                .setting_get("ppe.coat_confirm_enabled")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        let back = req(
            &app,
            "PUT",
            "/api/detect/config",
            Some(json!({"mode": "local"})),
        )
        .await;
        assert_eq!(back.status(), StatusCode::OK);
        let cfg = body_json(req(&app, "GET", "/api/detect/config", None).await).await;
        assert_eq!(cfg["pipeline"]["steps"][1]["enabled"], true);
        assert_eq!(cfg["pipeline"]["steps"][2]["enabled"], true);
    }

    #[test]
    fn hardware_validation_fingerprint_invalidates_on_env_change() {
        let (_dir, s) = seed();
        let sig_a = "sig-env-a-0001";
        let sig_b = "sig-env-b-0002";

        record_gpu_engine_validated_for_sig(&s, sig_a, "DirectML");
        record_gpu_engine_validated_for_sig(&s, sig_a, "Vulkan");
        let matched = hardware_validation_status_for_sig(&s, sig_a);
        assert_eq!(matched["signature_matches"], true);
        assert_eq!(matched["validated_engines"], json!(["DirectML", "Vulkan"]));
        assert!(matched["last_failed_engine"].is_null());

        // 记录失败会从已验列表移除并写入 last_failed_engine
        record_gpu_engine_failed_for_sig(&s, sig_a, "Vulkan", "vulkan device lost");
        let failed = hardware_validation_status_for_sig(&s, sig_a);
        assert_eq!(failed["validated_engines"], json!(["DirectML"]));
        assert_eq!(failed["last_failed_engine"], "Vulkan");
        assert_eq!(failed["last_validation_error"], "vulkan device lost");

        // 环境指纹变化（驱动/GPU/应用版本变化）自动失效重验
        let invalidated = hardware_validation_status_for_sig(&s, sig_b);
        assert_eq!(invalidated["signature_matches"], false);
        assert_eq!(invalidated["validated_engines"], json!([]));
        assert!(invalidated["last_failed_engine"].is_null());
        assert!(invalidated["last_validation_error"].is_null());
    }
}
