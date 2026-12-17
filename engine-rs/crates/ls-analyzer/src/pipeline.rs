//! 单路分析管线（T-331 数据面）：检测 → ByteTrack → 区域迟滞 → 规则/冷却 → 事件候选。
//!
//! 与 Python `pipeline.py::_analyze` + `rules.py::RuleEngine` 对齐：
//! - 区域使用各自的锚点、边界宽容和进出迟滞设置。
//! - 每帧对每个 zone 更新 `ZoneState`（enter/exit 帧数可配）；无检出帧对全部在内 track
//!   补离场观测（避免单帧遮挡导致 exit 永不触发）；
//! - `occupancy_over` 按区去重人数；rule.zone_id=0 统计整帧活跃人员；
//! - 冷却键 (rule_id, track_id)，以分析帧序号为单调时钟（与 Python 确定性模式一致）；
//! - 时段（支持跨午夜）/ weekday（"1-5" 或 "1,2,3"）/ 日历例外（holiday/workday）。
//!
//! 检测来源通过 [`Detector`] 抽象：T-325 ort 就绪前使用 [`NullDetector`]（零事件），
//! 推理层替换后本模块无需改动。

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use ls_core::state::ZoneState;
use ls_core::time::{self as ls_time, DateTime};
use ls_core::{ZoneChange, ZoneSpatial};
use ls_track::{ByteTrack, ByteTrackConfig, Detection as TrackDetection};

#[derive(Clone, Debug)]
pub struct CameraSpec {
    pub id: i64,
    pub name: String,
    pub source: String,
    pub type_: String,
    pub analysis_fps: f32,
    pub file_loop: bool,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct ZoneSpec {
    pub id: i64,
    pub camera_id: i64,
    pub name: String,
    pub points: Vec<(i64, i64)>,
    pub spatial: ZoneSpatial,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct RuleSpec {
    pub id: i64,
    pub camera_id: i64,
    /// 0 = 整画面（occupancy 口径）；enter/exit 规则 0 视为任意区域
    pub zone_id: i64,
    pub behavior: String,
    pub level: i64,
    pub cooldown_s: i64,
    pub time_start: String,
    pub time_end: String,
    /// "1-5" 或 "1,2,3"；空=全部
    pub weekdays: String,
    pub threshold: i64,
    pub enabled: bool,
    /// proto v1 尚无该字段（保留供后续契约扩展）
    pub holiday_only: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PpeStatus {
    #[default]
    Unknown,
    Wearing,
    NoPpe,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct PpeObservation {
    pub coat: PpeStatus,
    pub mask: PpeStatus,
    pub gloves: PpeStatus,
    pub goggles: PpeStatus,
    pub coat_violation_confidence: f32,
    pub mask_violation_confidence: f32,
    pub glove_violation_confidence: f32,
    pub goggle_violation_confidence: f32,
    pub coat_assignment_gap: Option<f32>,
    pub coat_diagnostic: CoatDiagnostic,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, serde::Serialize)]
pub struct CoatDiagnostic {
    pub input: &'static str,
    pub before_confirmation: PpeStatus,
    pub result: &'static str,
    pub confirmation_scores: Option<[f32; 2]>,
}

#[derive(Clone, Copy, Debug)]
pub struct PpeReading {
    pub track_id: i64,
    pub bbox: [f32; 4],
    pub observation: PpeObservation,
}

#[derive(Clone, Copy, Debug)]
pub struct PersonDetection {
    /// tlbr（像素）
    pub box_: [f32; 4],
    pub score: f32,
    pub ppe: PpeStatus,
    /// 可选原生跟踪 ID（如 DETR/MOT 端到端跟踪器提供时直接复用并跳过 ByteTrack）。
    pub native_track_id: Option<i64>,
}

#[derive(serde::Serialize)]
pub struct SceneObject {
    pub label: &'static str,
    pub bbox: [f32; 4],
    pub confidence: f32,
}

pub struct LiveTrack {
    pub id: i64,
    pub bbox: [f32; 4],
    pub ppe: PpeStatus,
    pub confidence: f32,
    pub occluded: bool,
}

#[derive(Default)]
pub struct PpeSample {
    pub compliant: i64,
    pub violations: i64,
    pub unknown: i64,
}

/// 检测器抽象（T-325 接入 ort 后替换实现）。
pub trait Detector: Send {
    /// 检测一帧（BGR raw），返回人员框 + 实验服状态。
    fn detect(&mut self, frame: &ls_ingest::Frame) -> Vec<PersonDetection>;

    fn try_detect(&mut self, frame: &ls_ingest::Frame) -> Result<Vec<PersonDetection>, String> {
        Ok(self.detect(frame))
    }

    fn objects(&self) -> &[SceneObject] {
        &[]
    }

    fn inference_device(&self) -> Option<ls_infer::yolo::InferenceDevice> {
        None
    }

    fn provides_native_tracks(&self) -> bool {
        false
    }
}

/// 无推理后端：保留管线/事件通道，不产事件（T-325 前）。
pub struct NullDetector;

impl Detector for NullDetector {
    fn detect(&mut self, _frame: &ls_ingest::Frame) -> Vec<PersonDetection> {
        Vec::new()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub camera_id: i64,
    pub zone_id: Option<i64>,
    pub behavior: String,
    pub level: i64,
    pub track_id: i64,
    pub detail: String,
    pub ts_iso: String,
    pub evidence_key: String,
}

pub struct CameraPipeline {
    camera: CameraSpec,
    zones: Vec<ZoneSpec>,
    rules: Vec<RuleSpec>,
    calendar: HashMap<String, String>,
    tracker_config: ByteTrackConfig,
    tracker: ByteTrack,
    active_tracker: &'static str,
    native_session_offset: i64,
    last_used_native: Option<bool>,
    native_last_seen: HashMap<i64, u64>,
    hysteresis: ls_core::state::Hysteresis,
    zone_states: HashMap<i64, ZoneState>,
    /// (rule_id, track_id) -> 最近触发帧序号
    last_fire: HashMap<(i64, i64), u64>,
    /// LS-050 单人留守：rule_id -> (当前独处 track_id, 开始独处的帧序号)。
    /// 独处人数 != 1 或 track 变化时清零重新计时。
    solo_since: HashMap<i64, (i64, u64)>,
    /// LS-050：上一帧活跃 track 数（Motion Gate 守卫：>0 时禁止跳帧）。
    last_active_count: usize,
    /// LS-051：上一帧活跃轨迹 `(track_id, tlbr, PPE 状态)`，供实时检测框广播。
    /// 用 Box 存以让新字段不影响现有栈上构造大小敏感路径。
    last_tracks: Vec<LiveTrack>,
    occluded_tracks: Vec<([f32; 4], i64)>,
    last_ppe_sample: PpeSample,
    last_ppe_error: Option<String>,
    last_ppe_executed: bool,
    ppe_elapsed: Option<Duration>,
    ppe_timings: PpeTimings,
    continuous_ppe: bool,
    ppe_readings: Vec<PpeReading>,
    observed_exits: Vec<(i64, i64)>,
    frame_index: u64,
    /// L1 对齐诊断：true 时每帧记录 ByteTrack 激活轨迹 (track_id, tlbr)
    pub log_tracks: bool,
    pub track_log: Vec<Vec<(i64, [f32; 4])>>,
    /// L1 对齐诊断：每帧 (tracked, lost, unconfirmed) 的 (external_id, mean_x) 快照
    pub state_log: Vec<ls_track::TrackStateSnap>,
    /// T-325/Q-14：PPE 检测器（None=未启用/未下载模型 → ppe 恒 Unknown，
    /// 与 Python `ppe_model` 缺失时的「仅人员检测」模式同口径）。
    ppe: Option<Box<dyn PpeRunner>>,
}

#[derive(Clone, Copy, Default)]
pub struct PpeTimings {
    pub full_frame: Option<Duration>,
    pub crops: Option<Duration>,
    pub coat_confirmation: Option<Duration>,
    pub close_mask: Option<Duration>,
}

/// PPE 检测器接口（每帧最多一次整图推理；实现由 ls-analyzer 用 YoloModel 提供）。
pub trait PpeRunner: Send {
    fn inference_device(&self) -> Option<ls_infer::yolo::InferenceDevice> {
        None
    }

    fn last_timings(&self) -> PpeTimings {
        PpeTimings::default()
    }

    fn last_error(&self) -> Option<&str> {
        None
    }

    /// 对整帧跑一次 PPE 证据检测，按人框归属返回每人状态（与 Python
    /// `vision.ppe_status_from_boxes` 同语义：违规证据优先、穿戴证据次之、
    /// 皆无 → Unknown——绝不把"证据不足"当"未穿"）。
    fn statuses(&mut self, bgr: &[u8], w: u32, h: u32, person_boxes: &[[f32; 4]])
        -> Vec<PpeStatus>;

    fn observations(
        &mut self,
        bgr: &[u8],
        w: u32,
        h: u32,
        person_boxes: &[[f32; 4]],
    ) -> Vec<PpeObservation> {
        self.statuses(bgr, w, h, person_boxes)
            .into_iter()
            .map(|coat| PpeObservation {
                coat,
                ..Default::default()
            })
            .collect()
    }
}

impl CameraPipeline {
    pub fn new(
        camera: CameraSpec,
        zones: Vec<ZoneSpec>,
        rules: Vec<RuleSpec>,
        calendar: HashMap<String, String>,
        enter_frames: u32,
        exit_frames: u32,
    ) -> Self {
        let fps = camera.analysis_fps.max(1.0);
        let tracker_config = ByteTrackConfig {
            frame_rate: fps.round() as u32,
            lost_track_buffer: (fps * 3.0) as u32,
            ..ByteTrackConfig::default()
        };
        let tracker = ByteTrack::new(tracker_config);
        let hysteresis = ls_core::state::Hysteresis {
            enter_frames,
            exit_frames,
        };
        let mut zone_states = HashMap::new();
        for z in &zones {
            zone_states.insert(z.id, ZoneState::new(z.spatial.hysteresis(hysteresis)));
        }
        Self {
            camera,
            zones,
            rules,
            calendar,
            tracker_config,
            tracker,
            active_tracker: "bytetrack",
            native_session_offset: 0,
            last_used_native: None,
            native_last_seen: HashMap::new(),
            hysteresis,
            zone_states,
            last_fire: HashMap::new(),
            solo_since: HashMap::new(),
            last_active_count: 0,
            last_tracks: Vec::new(),
            occluded_tracks: Vec::new(),
            last_ppe_sample: PpeSample::default(),
            last_ppe_error: None,
            last_ppe_executed: false,
            ppe_elapsed: None,
            ppe_timings: PpeTimings::default(),
            continuous_ppe: false,
            ppe_readings: Vec::new(),
            observed_exits: Vec::new(),
            frame_index: 0,
            log_tracks: false,
            track_log: Vec::new(),
            state_log: Vec::new(),
            ppe: None,
        }
    }

    /// T-325/Q-14：注入 PPE 检测器（`None` 时保持「仅人员检测」）。
    pub fn set_ppe(&mut self, ppe: Option<Box<dyn PpeRunner>>) {
        self.ppe = ppe;
    }

    /// 当前实际生效的跟踪源（`"native"` 与 `"bytetrack"` 互斥）。
    pub fn active_tracker(&self) -> &'static str {
        self.active_tracker
    }

    /// 断开重连或切换跟踪源时隔离新旧跟踪会话，防止跨会话 ID 串号或旧区状态残留。
    pub fn reset_tracking_session(&mut self) {
        self.tracker = ByteTrack::new(self.tracker_config);
        self.zone_states.clear();
        for z in &self.zones {
            self.zone_states
                .insert(z.id, ZoneState::new(z.spatial.hysteresis(self.hysteresis)));
        }
        self.last_fire.clear();
        self.solo_since.clear();
        self.last_active_count = 0;
        self.last_tracks.clear();
        self.occluded_tracks.clear();
        self.observed_exits.clear();
        self.native_session_offset = self.native_session_offset.saturating_add(100_000);
        self.last_used_native = None;
        self.native_last_seen.clear();
    }

    pub fn replace_policy(
        &mut self,
        zones: &[ZoneSpec],
        rules: &[RuleSpec],
        calendar: &HashMap<String, String>,
    ) {
        let unchanged_zones: HashSet<_> = zones
            .iter()
            .filter(|zone| {
                self.zones.iter().any(|old| {
                    old.id == zone.id && old.points == zone.points && old.spatial == zone.spatial
                })
            })
            .map(|zone| zone.id)
            .collect();
        self.zone_states
            .retain(|id, _| unchanged_zones.contains(id));
        for zone in zones {
            self.zone_states
                .entry(zone.id)
                .or_insert_with(|| ZoneState::new(zone.spatial.hysteresis(self.hysteresis)));
        }
        let unchanged_rules: HashSet<_> = rules
            .iter()
            .filter(|rule| {
                self.rules.contains(rule)
                    && (rule.zone_id == 0 || unchanged_zones.contains(&rule.zone_id))
            })
            .map(|rule| rule.id)
            .collect();
        self.last_fire
            .retain(|(id, _), _| unchanged_rules.contains(id));
        self.solo_since.retain(|id, _| unchanged_rules.contains(id));
        self.zones = zones.to_vec();
        self.rules = rules.to_vec();
        self.calendar.clone_from(calendar);
    }

    /// LS-050：上一帧活跃 track 数，供 Motion Gate 守卫（>0 禁止跳帧）。
    pub fn active_track_count(&self) -> usize {
        self.last_active_count
    }

    /// LS-051：上一帧活跃轨迹，供实时检测框广播。
    pub fn last_tracks(&self) -> &[LiveTrack] {
        &self.last_tracks
    }

    fn native_resume_window(&self) -> u64 {
        u64::from(self.tracker_config.lost_track_buffer.max(1))
    }

    pub fn can_resume_track(&self, id: i64) -> bool {
        if self.active_tracker == "native" {
            let window = self.native_resume_window();
            self.native_last_seen
                .get(&id)
                .is_some_and(|&seen| self.frame_index.saturating_sub(seen) <= window)
        } else {
            self.tracker.can_resume(id)
        }
    }

    pub fn last_ppe_sample(&self) -> &PpeSample {
        &self.last_ppe_sample
    }

    pub fn last_ppe_error(&self) -> Option<&str> {
        self.last_ppe_error.as_deref()
    }

    pub fn last_ppe_executed(&self) -> bool {
        self.last_ppe_executed
    }

    pub fn ppe_elapsed(&self) -> Option<Duration> {
        self.ppe_elapsed
    }

    pub fn ppe_timings(&self) -> PpeTimings {
        self.ppe_timings
    }

    pub fn set_continuous_ppe(&mut self, enabled: bool) {
        self.continuous_ppe = enabled;
    }

    pub fn ppe_readings(&self) -> &[PpeReading] {
        &self.ppe_readings
    }

    pub fn observed_exits(&self) -> &[(i64, i64)] {
        &self.observed_exits
    }

    pub fn confirmed_in_zone(&self, track: i64, zone: i64) -> bool {
        self.zone_states
            .get(&zone)
            .is_some_and(|state| state.is_inside(track))
    }

    /// 处理一帧检测结果，返回本帧事件候选（未入库）。
    /// 无帧数据 = PPE 恒 Unknown（黄金语料/无模型路径，与 Python ppe_model="" 同口径）。
    pub fn process(&mut self, dets: &[PersonDetection], frame_ts: &str) -> Vec<Candidate> {
        self.process_with_frame(dets, frame_ts, None)
    }

    /// T-325：带原始帧的处理——启用 PPE 时在**本帧有人可能进场**的情况下
    /// 整帧跑一次 PPE 推理（Python `_analyze` 的惰性语义近似：只多算进场前一帧）。
    pub fn process_with_frame(
        &mut self,
        dets: &[PersonDetection],
        frame_ts: &str,
        frame: Option<(&[u8], u32, u32)>,
    ) -> Vec<Candidate> {
        self.process_with_ppe_sample(dets, frame_ts, frame, false)
    }

    pub fn process_with_ppe_sample(
        &mut self,
        dets: &[PersonDetection],
        frame_ts: &str,
        frame: Option<(&[u8], u32, u32)>,
        sample_ppe: bool,
    ) -> Vec<Candidate> {
        self.process_with_recheck(dets, frame_ts, frame, sample_ppe, false)
    }

    pub fn process_with_recheck(
        &mut self,
        dets: &[PersonDetection],
        frame_ts: &str,
        frame: Option<(&[u8], u32, u32)>,
        sample_ppe: bool,
        recheck: bool,
    ) -> Vec<Candidate> {
        self.last_ppe_sample = PpeSample::default();
        self.ppe_elapsed = None;
        self.ppe_timings = PpeTimings::default();
        self.ppe_readings.clear();
        self.observed_exits.clear();
        self.frame_index += 1;
        let now = parse_ts(frame_ts).unwrap_or_else(ls_time::local_now_civil);
        let mut out = Vec::new();

        let occluded: Vec<_> = dets
            .iter()
            .enumerate()
            .filter_map(|(i, det)| {
                dets.iter()
                    .enumerate()
                    .any(|(j, other)| {
                        i != j && crate::ppe::overlapping_people(det.box_, other.box_)
                    })
                    .then_some(det.box_)
            })
            .collect();
        let retired: HashSet<_> = self
            .occluded_tracks
            .iter()
            .filter_map(|(bounds, id)| {
                (!occluded
                    .iter()
                    .any(|current| crate::ppe::overlapping_people(*bounds, *current)))
                .then_some(*id)
            })
            .collect();
        if !retired.is_empty() {
            if self.last_used_native != Some(true) {
                self.tracker.forget(&retired);
            } else {
                self.native_last_seen.retain(|id, _| !retired.contains(id));
            }
            for state in self.zone_states.values_mut() {
                state.forget(&retired);
            }
            self.solo_since.retain(|_, (id, _)| !retired.contains(id));
        }
        self.occluded_tracks.clear();

        // 与 Python `_analyze` 对齐：空检测帧**不调 ByteTrack**（track 状态冻结，
        // lost_time 不累积、frame_id 不推进），只对在场 track 补离场观测并回收状态。
        if dets.is_empty() {
            self.last_active_count = 0;
            self.last_tracks.clear();
            let window = self.native_resume_window();
            let current_frame = self.frame_index;
            self.native_last_seen
                .retain(|_, &mut seen| current_frame.saturating_sub(seen) <= window);
            let mut exits: Vec<(i64, i64)> = Vec::new();
            for (zid, st) in self.zone_states.iter_mut() {
                for tid in st.inside_ids() {
                    if st.update(tid, false) == Some(ZoneChange::Exit) {
                        exits.push((*zid, tid));
                    }
                }
                st.retain(&[], None);
            }
            for (zid, tid) in exits {
                let detail = format!("离开安全区「{}」", self.zone_name(zid));
                self.try_fire(Some(zid), "exit", tid, &detail, 2, &now, frame_ts, &mut out);
            }
            // LS-050：空帧无人 → 所有单人留守计时清零
            self.solo_since.clear();
            if self.log_tracks {
                self.track_log.push(Vec::new()); // 保持帧号对齐（空帧无激活轨迹）
                self.state_log.push(self.tracker.state_snapshot());
            }
            return out;
        }

        let use_native = dets.iter().any(|d| d.native_track_id.is_some());
        if self.last_used_native.is_some_and(|prev| prev != use_native) {
            self.reset_tracking_session();
        }
        self.last_used_native = Some(use_native);
        let active: Vec<([f32; 4], i64)> = if use_native {
            self.active_tracker = "native";
            const NATIVE_NONPOSITIVE_BIAS: i64 = 50_000;
            let mut seen_native_ids = HashSet::new();
            let mapped_tracks: Vec<([f32; 4], i64)> = dets
                .iter()
                .filter_map(|d| {
                    d.native_track_id.and_then(|raw| {
                        let mapped = if raw > 0 {
                            self.native_session_offset.saturating_add(raw)
                        } else {
                            let mag = i64::try_from(raw.unsigned_abs()).unwrap_or(i64::MAX / 4);
                            self.native_session_offset
                                .saturating_add(NATIVE_NONPOSITIVE_BIAS)
                                .saturating_add(mag)
                        };
                        seen_native_ids.insert(mapped).then_some((d.box_, mapped))
                    })
                })
                .collect();
            let window = self.native_resume_window();
            let current_frame = self.frame_index;
            self.native_last_seen
                .retain(|_, &mut seen| current_frame.saturating_sub(seen) <= window);
            for &(_, id) in &mapped_tracks {
                self.native_last_seen.insert(id, current_frame);
            }
            mapped_tracks
        } else {
            self.active_tracker = "bytetrack";
            let track_dets: Vec<TrackDetection> = dets
                .iter()
                .map(|d| TrackDetection {
                    box_: d.box_,
                    score: d.score,
                })
                .collect();
            self.tracker.update(&track_dets)
        };
        self.occluded_tracks.extend(
            active
                .iter()
                .copied()
                .filter(|(bounds, _)| occluded.contains(bounds)),
        );
        self.last_active_count = active.len();
        if self.log_tracks {
            self.track_log
                .push(active.iter().map(|(b, id)| (*id, *b)).collect());
        }
        // T-325/Q-14：PPE 惰性推理——只有"本帧有 track 可能进场"（anchor 在区内
        // 但该区尚未记录其在内）才整帧跑一次（与 Python 帧级缓存"每分析帧最多
        // 一次"同口径；进入事件的 PPE 判定必须发生在进场那一帧）。
        let mut det_ppe: Vec<PpeStatus> = dets.iter().map(|d| d.ppe).collect();
        let mut without_mask = HashSet::new();
        let mask_interval = self.camera.analysis_fps.round().max(1.0) as u64;
        let sample_masks = !self.continuous_ppe
            && (self.frame_index - 1).is_multiple_of(mask_interval)
            && self
                .rules
                .iter()
                .any(|r| r.enabled && r.behavior == "no_mask");
        let started_ppe_error: &mut Option<String> = &mut self.last_ppe_error;
        *started_ppe_error = None;
        self.last_ppe_executed = false;
        if let (Some(runner), Some((bgr, w, h))) = (self.ppe.as_mut(), frame) {
            if !active.is_empty()
                && !dets.is_empty()
                && (sample_ppe
                    || recheck
                    || sample_masks
                    || needs_ppe(&self.zones, &self.zone_states, &active))
            {
                let started = Instant::now();
                let person_boxes: Vec<[f32; 4]> = active.iter().map(|(b, _)| *b).collect();
                let observations = runner.observations(bgr, w, h, &person_boxes);
                self.ppe_elapsed = Some(started.elapsed());
                self.ppe_timings = runner.last_timings();
                if let Some(err) = runner.last_error() {
                    self.last_ppe_error = Some(err.to_string());
                } else {
                    self.last_ppe_executed = true;
                    for ((bbox, id), mut observation) in active.iter().zip(observations) {
                        if occluded.contains(bbox) {
                            observation = PpeObservation::default();
                        }
                        if self.continuous_ppe {
                            self.ppe_readings.push(PpeReading {
                                track_id: *id,
                                bbox: *bbox,
                                observation,
                            });
                        }
                        if let Some(i) = dets.iter().position(|d| d.box_ == *bbox) {
                            det_ppe[i] = observation.coat;
                            if observation.mask == PpeStatus::NoPpe {
                                without_mask.insert(*id);
                            }
                        }
                    }
                }
            }
        }
        for (bounds, id) in &self.occluded_tracks {
            without_mask.remove(id);
            if let Some(index) = dets.iter().position(|d| d.box_ == *bounds) {
                det_ppe[index] = PpeStatus::Unknown;
            }
        }
        if sample_ppe && self.ppe.is_some() && self.last_ppe_error.is_none() {
            for (bbox, _) in &active {
                let Some(index) = dets.iter().position(|d| d.box_ == *bbox) else {
                    continue;
                };
                match det_ppe[index] {
                    PpeStatus::Wearing => self.last_ppe_sample.compliant += 1,
                    PpeStatus::NoPpe => self.last_ppe_sample.violations += 1,
                    PpeStatus::Unknown => self.last_ppe_sample.unknown += 1,
                }
            }
        }
        let active_ids: HashSet<i64> = active.iter().map(|(_, id)| *id).collect();
        // LS-051：缓存本帧活跃轨迹 + PPE 状态，供实时检测框广播
        self.last_tracks = active
            .iter()
            .map(|(b, id)| {
                let detected = dets.iter().position(|d| d.box_ == *b);
                let ppe = detected.map_or(PpeStatus::Unknown, |i| det_ppe[i]);
                let occluded = occluded.contains(b);
                let ppe = if ppe == PpeStatus::Unknown && !occluded {
                    self.last_tracks
                        .iter()
                        .find(|t| t.id == *id)
                        .map_or(ppe, |t| t.ppe)
                } else {
                    ppe
                };
                LiveTrack {
                    id: *id,
                    bbox: *b,
                    ppe,
                    confidence: detected.map_or(0., |i| dets[i].score),
                    occluded,
                }
            })
            .collect();

        // 本帧未再出现的在场 track：补离场观测（单帧漏检不立即翻转为 exit——迟滞生效）
        let mut exits: Vec<(i64, i64)> = Vec::new();
        for (zid, st) in self.zone_states.iter_mut() {
            let gone: Vec<i64> = st
                .inside_ids()
                .into_iter()
                .filter(|t| !active_ids.contains(t))
                .collect();
            for tid in gone {
                if st.update(tid, false) == Some(ZoneChange::Exit) {
                    exits.push((*zid, tid));
                }
            }
        }
        for (zid, tid) in exits {
            let detail = format!("离开安全区「{}」", self.zone_name(zid));
            self.try_fire(Some(zid), "exit", tid, &detail, 2, &now, frame_ts, &mut out);
        }

        // 按区去重人数（occupancy 口径）
        let mut occ: HashMap<i64, HashSet<i64>> =
            self.zones.iter().map(|z| (z.id, HashSet::new())).collect();
        let mut changes: Vec<(i64, i64, ZoneChange, PpeStatus)> = Vec::new();
        for (bbox, tid) in &active {
            let ppe = dets
                .iter()
                .position(|d| d.box_ == *bbox)
                .map(|i| det_ppe[i])
                .unwrap_or(PpeStatus::Unknown);
            let mut inside = Vec::new();
            for z in &self.zones {
                let Some(state) = self.zone_states.get_mut(&z.id) else {
                    continue;
                };
                match z.spatial.observe(&z.points, *bbox) {
                    Some(observed) => {
                        if observed {
                            inside.push(z.id);
                        }
                        if let Some(change) = state.update(*tid, observed) {
                            changes.push((z.id, *tid, change, ppe));
                        }
                    }
                    None => {
                        state.hold(*tid);
                        if state.is_inside(*tid) {
                            inside.push(z.id);
                        }
                    }
                }
            }
            for zid in &inside {
                if let Some(s) = occ.get_mut(zid) {
                    s.insert(*tid);
                }
            }
            if !self.continuous_ppe && without_mask.contains(tid) {
                inside.sort_unstable();
                for zone_id in inside.into_iter().map(Some).chain(std::iter::once(None)) {
                    if self.try_fire(
                        zone_id,
                        "no_mask",
                        *tid,
                        "检测到人员未戴口罩",
                        2,
                        &now,
                        frame_ts,
                        &mut out,
                    ) {
                        break;
                    }
                }
            }
        }
        for (zid, tid, change, ppe) in changes {
            let zname = self.zone_name(zid);
            match change {
                ZoneChange::Exit => {
                    self.observed_exits.push((tid, zid));
                    let detail = format!("离开安全区「{zname}」");
                    self.try_fire(Some(zid), "exit", tid, &detail, 2, &now, frame_ts, &mut out);
                }
                ZoneChange::Enter => match ppe {
                    PpeStatus::Wearing => {
                        let detail = format!("进入安全区「{zname}」（已穿实验服）");
                        self.try_fire(
                            Some(zid),
                            "enter",
                            tid,
                            &detail,
                            2,
                            &now,
                            frame_ts,
                            &mut out,
                        );
                    }
                    PpeStatus::NoPpe => {
                        if self.continuous_ppe
                            && self.rules.iter().any(|rule| {
                                rule.behavior == "enter_no_ppe"
                                    && rule_zone_ok(rule, "enter_no_ppe", Some(zid))
                                    && rule_active_at(rule, frame_ts, &self.calendar)
                            })
                        {
                            continue;
                        }
                        let detail = format!("进入安全区「{zname}」未穿实验服");
                        if !self.try_fire(
                            Some(zid),
                            "enter_no_ppe",
                            tid,
                            &detail,
                            3,
                            &now,
                            frame_ts,
                            &mut out,
                        ) {
                            // 规则未配置 enter_no_ppe 时回退 enter（与 Python 合并语义一致）
                            let detail = format!("进入安全区「{zname}」（未穿实验服）");
                            self.try_fire(
                                Some(zid),
                                "enter",
                                tid,
                                &detail,
                                2,
                                &now,
                                frame_ts,
                                &mut out,
                            );
                        }
                    }
                    PpeStatus::Unknown => {
                        let detail = format!("进入安全区「{zname}」");
                        self.try_fire(
                            Some(zid),
                            "enter",
                            tid,
                            &detail,
                            2,
                            &now,
                            frame_ts,
                            &mut out,
                        );
                    }
                },
            }
        }

        // 状态回收：保留本帧活跃轨迹（在场项即使暂时消失也保留，等离场去抖完成）
        let ids: Vec<i64> = active_ids.iter().copied().collect();
        for st in self.zone_states.values_mut() {
            st.retain(&ids, None);
        }

        // 在场人数超限：按规则 zone_id 口径统计
        let occ_rules: Vec<RuleSpec> = self
            .rules
            .iter()
            .filter(|r| r.enabled && r.behavior == "occupancy_over")
            .cloned()
            .collect();
        for rule in occ_rules {
            let zid = if rule.zone_id == 0 {
                None
            } else {
                Some(rule.zone_id)
            };
            let n = match zid {
                None => active_ids.len(),
                Some(z) => occ.get(&z).map(|s| s.len()).unwrap_or(0),
            };
            if rule.threshold >= 0
                && n as i64 > rule.threshold
                && rule_active_at(&rule, frame_ts, &self.calendar)
            {
                let where_ = zid
                    .map(|z| format!("「{}」", self.zone_name(z)))
                    .unwrap_or_else(|| "画面".to_string());
                let detail = format!("{where_}在场人数 {n} 超过阈值 {}", rule.threshold);
                self.try_fire_rule(
                    &rule,
                    zid,
                    "occupancy_over",
                    0,
                    &detail,
                    rule.level,
                    frame_ts,
                    &mut out,
                );
            }
        }
        // LS-050 单人留守（solo_after_hours）：画面/指定区域内恰好 1 人且
        // 持续停留超过 rule.threshold 秒才触发。人数 != 1 或 track 变化即重新计时。
        let solo_rules: Vec<RuleSpec> = self
            .rules
            .iter()
            .filter(|r| r.enabled && r.behavior == "solo_after_hours")
            .cloned()
            .collect();
        for rule in solo_rules {
            // 仅在规则生效时段/工作日/节假日窗口内累计单人留守时长，避免窗口刚开始就瞬间误报
            if !weekday_allowed(&rule.weekdays, &now)
                || !self.holiday_allowed(&rule, &now)
                || !hour_in_window(&rule.time_start, &rule.time_end, &now)
            {
                self.solo_since.remove(&rule.id);
                continue;
            }
            let ids: HashSet<i64> = if rule.zone_id == 0 {
                active_ids.clone()
            } else {
                occ.get(&rule.zone_id).cloned().unwrap_or_default()
            };
            if ids.len() != 1 {
                self.solo_since.remove(&rule.id);
                continue;
            }
            let tid = *ids.iter().next().unwrap();
            let started = match self.solo_since.get(&rule.id).copied() {
                Some((t, f)) if t == tid => f,
                _ => {
                    self.solo_since.insert(rule.id, (tid, self.frame_index));
                    self.frame_index
                }
            };
            let fps = self.camera.analysis_fps.max(1.0) as f64;
            let dwell_frames = self.frame_index.saturating_sub(started) as f64 / fps;
            let need_s = if rule.threshold > 0 {
                rule.threshold as f64
            } else {
                60.0 // 缺省 60 秒
            };
            if dwell_frames >= need_s {
                let where_ = if rule.zone_id == 0 {
                    "画面".to_string()
                } else {
                    format!("「{}」", self.zone_name(rule.zone_id))
                };
                let detail = format!(
                    "{where_}仅 1 人滞留已达 {:.0} 秒（非工作时段单人留守）",
                    dwell_frames
                );
                let zid = if rule.zone_id == 0 {
                    None
                } else {
                    Some(rule.zone_id)
                };
                self.try_fire_rule(
                    &rule,
                    zid,
                    "solo_after_hours",
                    tid,
                    &detail,
                    rule.level,
                    frame_ts,
                    &mut out,
                );
            }
        }

        if self.log_tracks {
            self.state_log.push(self.tracker.state_snapshot());
        }
        out
    }

    fn zone_name(&self, zid: i64) -> String {
        self.zones
            .iter()
            .find(|z| z.id == zid)
            .map(|z| z.name.clone())
            .unwrap_or_else(|| zid.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fire(
        &mut self,
        zone_id: Option<i64>,
        behavior: &str,
        track_id: i64,
        detail: &str,
        level_hint: i64,
        now: &DateTime,
        frame_ts: &str,
        out: &mut Vec<Candidate>,
    ) -> bool {
        let chosen: Option<RuleSpec> = self
            .rules
            .iter()
            .find(|r| {
                r.enabled
                    && r.behavior == behavior
                    && rule_zone_ok(r, behavior, zone_id)
                    && weekday_allowed(&r.weekdays, now)
                    && self.holiday_allowed(r, now)
                    && hour_in_window(&r.time_start, &r.time_end, now)
            })
            .cloned();
        let Some(rule) = chosen else {
            return false;
        };
        self.try_fire_rule(
            &rule, zone_id, behavior, track_id, detail, level_hint, frame_ts, out,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn try_fire_rule(
        &mut self,
        rule: &RuleSpec,
        zone_id: Option<i64>,
        behavior: &str,
        track_id: i64,
        detail: &str,
        level_hint: i64,
        frame_ts: &str,
        out: &mut Vec<Candidate>,
    ) -> bool {
        let key = (rule.id, track_id);
        // LS-043：cooldown_s 单位为秒，按 analysis_fps 换算为帧数（此前直接与 frame_index 比较缩短了 fps 倍）
        let cd_frames = if rule.cooldown_s > 0 {
            ((rule.cooldown_s as f64) * (self.camera.analysis_fps.max(1.0) as f64)).round() as u64
        } else {
            0
        };
        if let Some(last) = self.last_fire.get(&key).copied() {
            if self.frame_index.saturating_sub(last) < cd_frames {
                return false;
            }
        }
        // 定期清理过期冷却键，防止 7×24 长跑内存单调增长
        if self.last_fire.len() > 2048 {
            let fi = self.frame_index;
            let keep_window = (3600.0 * self.camera.analysis_fps.max(1.0) as f64) as u64;
            self.last_fire
                .retain(|_, &mut v| fi.saturating_sub(v) < keep_window);
        }
        self.last_fire.insert(key, self.frame_index);
        out.push(Candidate {
            camera_id: self.camera.id,
            zone_id,
            behavior: behavior.to_string(),
            level: if rule.level > 0 {
                rule.level
            } else {
                level_hint
            },
            track_id,
            detail: detail.to_string(),
            ts_iso: frame_ts.to_string(),
            evidence_key: format!("{}:{}:{}", self.camera.id, frame_ts, self.frame_index),
        });
        true
    }

    fn holiday_allowed(&self, rule: &RuleSpec, now: &DateTime) -> bool {
        if !rule.holiday_only {
            return true;
        }
        let day = ls_time::format_date(*now);
        self.calendar
            .get(&day)
            .map(|v| v == "holiday")
            .unwrap_or(false)
    }
}

/// T-325：本帧是否有 track "可能进场"（anchor 在区内且该区尚未记录其在内）。
/// 只用于决定是否触发整帧 PPE 推理（近似 Python `_analyze` 的惰性语义）。
fn needs_ppe(
    zones: &[ZoneSpec],
    zone_states: &HashMap<i64, ZoneState>,
    active: &[([f32; 4], i64)],
) -> bool {
    active.iter().any(|(bbox, tid)| {
        zones.iter().any(|z| {
            z.spatial.observe(&z.points, *bbox) == Some(true)
                && zone_states
                    .get(&z.id)
                    .map(|st| !st.is_inside(*tid))
                    .unwrap_or(true)
        })
    })
}

fn rule_zone_ok(rule: &RuleSpec, behavior: &str, zone_id: Option<i64>) -> bool {
    if behavior == "occupancy_over" {
        return match zone_id {
            Some(z) => rule.zone_id == 0 || rule.zone_id == z,
            None => rule.zone_id == 0,
        };
    }
    rule.zone_id == 0 || zone_id == Some(rule.zone_id)
}

pub fn rule_active_at(rule: &RuleSpec, frame_ts: &str, calendar: &HashMap<String, String>) -> bool {
    let now = parse_ts(frame_ts).unwrap_or_else(ls_time::local_now_civil);
    rule.enabled
        && weekday_allowed(&rule.weekdays, &now)
        && hour_in_window(&rule.time_start, &rule.time_end, &now)
        && (!rule.holiday_only
            || calendar
                .get(&ls_time::format_date(now))
                .is_some_and(|day| day == "holiday"))
}

/// "1-5" / "1,2,3" / 空=全部；非法串按不匹配（fail-closed，与 Python 口径一致）。
fn weekday_allowed(raw: &str, now: &DateTime) -> bool {
    let raw = raw.trim();
    if raw.is_empty() {
        return true;
    }
    let today = ls_time::weekday_iso(*now) as i64;
    for part in raw.split(',') {
        let p = part.trim();
        if p.is_empty() {
            continue;
        }
        if let Some((a, b)) = p.split_once('-') {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<i64>(), b.trim().parse::<i64>()) {
                if (a..=b).contains(&today) {
                    return true;
                }
            }
        } else if p.parse::<i64>().ok() == Some(today) {
            return true;
        }
    }
    false
}

fn hour_in_window(start: &str, end: &str, now: &DateTime) -> bool {
    let hhmm = ls_time::format_hm(*now);
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() || end.is_empty() {
        return true;
    }
    if start <= end {
        start <= hhmm.as_str() && hhmm.as_str() <= end
    } else {
        hhmm.as_str() >= start || hhmm.as_str() <= end // 跨午夜
    }
}

fn parse_ts(ts: &str) -> Option<DateTime> {
    ls_time::parse_local_datetime(ts)
}

/// 确定性帧时间（与 Python `_det_dt` 同基准 2026-01-01 + 帧序号换算的毫秒）。
/// 注：仅用于离线文件/黄金语料对齐，实时 RTSP/USB 流严禁使用此函数。
pub fn frame_ts_for(index: u64, analysis_fps: f32) -> String {
    let fps = if analysis_fps > 0.0 {
        analysis_fps as f64
    } else {
        5.0
    };
    ls_time::add_ms_iso(
        "2026-01-01T00:00:00",
        ((index as f64 / fps) * 1000.0) as i64,
    )
    .expect("固定基准时间合法")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn camera() -> CameraSpec {
        CameraSpec {
            id: 1,
            name: "cam".into(),
            source: "x.mp4".into(),
            type_: "file".into(),
            analysis_fps: 5.0,
            file_loop: false,
        }
    }

    fn zone() -> ZoneSpec {
        ZoneSpec {
            id: 10,
            camera_id: 1,
            name: "A 区".into(),
            points: vec![(0, 0), (1000, 0), (1000, 1000), (0, 1000)],
            spatial: ZoneSpatial::default(),
        }
    }

    fn rule(id: i64, behavior: &str, level: i64, cooldown: i64) -> RuleSpec {
        RuleSpec {
            id,
            camera_id: 1,
            zone_id: 10,
            behavior: behavior.into(),
            level,
            cooldown_s: cooldown,
            time_start: "00:00".into(),
            time_end: "23:59".into(),
            weekdays: String::new(),
            threshold: 0,
            enabled: true,
            holiday_only: false,
        }
    }

    fn det(box_: [f32; 4]) -> PersonDetection {
        PersonDetection {
            box_,
            score: 0.9,
            ppe: PpeStatus::Unknown,
            native_track_id: None,
        }
    }

    #[test]
    fn separation_restarts_occluded_tracks_without_ppe_history() {
        let ts = "2026-11-23T12:00:00";
        let mut pipeline = CameraPipeline::new(camera(), vec![], vec![], HashMap::new(), 1, 1);
        let overlapping = [
            PersonDetection {
                ppe: PpeStatus::Wearing,
                ..det([0., 0., 100., 180.])
            },
            det([30., 0., 130., 180.]),
        ];
        pipeline.process(&overlapping, ts);
        let previous: HashSet<_> = pipeline
            .last_tracks()
            .iter()
            .map(|track| track.id)
            .collect();
        assert_eq!(previous.len(), 2);
        assert!(pipeline
            .last_tracks()
            .iter()
            .all(|track| track.occluded && track.ppe == PpeStatus::Unknown));
        let separated = [det([0., 0., 100., 180.]), det([130., 0., 230., 180.])];
        pipeline.process(&separated, ts);
        pipeline.process(&separated, ts);
        assert_eq!(pipeline.last_tracks().len(), 2);
        assert!(pipeline.last_tracks().iter().all(|track| {
            !track.occluded && !previous.contains(&track.id) && track.ppe == PpeStatus::Unknown
        }));
    }

    #[test]
    fn solo_after_hours_triggers_after_dwell_and_resets_on_empty() {
        // 单人滞留 3 秒（fps=5 → 15 帧）触发；空帧/多人重新计时。
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![RuleSpec {
                threshold: 3,
                cooldown_s: 0,
                ..rule(11, "solo_after_hours", 2, 0)
            }],
            HashMap::new(),
            1,
            1,
        );
        let ts = "2026-01-01T22:00:00";
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        // fps=5，阈值 3s → 需帧序号差 ≥15，即第 16 帧触发（首帧起算）
        let mut fired = 0;
        for _ in 0..15 {
            fired += p
                .process(&d, ts)
                .iter()
                .filter(|c| c.behavior == "solo_after_hours")
                .count();
        }
        assert_eq!(fired, 0, "未达 3 秒不触发");
        let hit = p.process(&d, ts);
        assert_eq!(
            hit.iter()
                .filter(|c| c.behavior == "solo_after_hours")
                .count(),
            1
        );
        assert!(hit
            .iter()
            .any(|c| c.detail.contains("单人留守") || c.detail.contains("仅 1 人")));
        // 空帧清零后重新计时，再喂 15 帧不应触发
        p.process(&[], ts);
        for _ in 0..15 {
            assert!(p
                .process(&d, ts)
                .iter()
                .all(|c| c.behavior != "solo_after_hours"));
        }
    }

    #[test]
    fn solo_after_hours_ignores_multiple_people() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![RuleSpec {
                threshold: 1,
                ..rule(12, "solo_after_hours", 2, 0)
            }],
            HashMap::new(),
            1,
            1,
        );
        let ts = "2026-01-01T22:00:00";
        // 两个分离的人框 → 两个 track（距离足够远，ByteTrack 不会合并）
        let two = [
            det([10.0, 10.0, 60.0, 120.0]),
            det([500.0, 10.0, 560.0, 120.0]),
        ];
        for _ in 0..30 {
            assert!(p
                .process(&two, ts)
                .iter()
                .all(|c| c.behavior != "solo_after_hours"));
        }
    }

    #[test]
    fn enter_and_exit_respect_hysteresis() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![
                rule(1, "enter", 2, 0),
                rule(2, "exit", 2, 0),
                rule(3, "enter_no_ppe", 2, 0),
            ],
            HashMap::new(),
            2,
            3,
        );
        let ts = "2026-01-01T10:00:00";
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        // 第 1 帧：迟滞未达阈值，不产事件
        assert!(p.process(&d, ts).iter().all(|c| c.behavior != "enter"));
        let ev1 = p.process(&d, ts);
        assert_eq!(ev1.iter().filter(|c| c.behavior == "enter").count(), 1);
        // 无检出 2 帧：仍未达 exit 阈值（3）
        assert!(p.process(&[], ts).is_empty());
        assert!(p.process(&[], ts).is_empty());
        let ev3 = p.process(&[], ts);
        assert_eq!(ev3.len(), 1);
        assert_eq!(ev3[0].behavior, "exit");
        assert_eq!(ev3[0].detail, "离开安全区「A 区」");
    }

    #[test]
    fn occupancy_over_uses_unique_tracks_and_cooldown() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![RuleSpec {
                threshold: 2,
                level: 3,
                ..rule(9, "occupancy_over", 3, 5)
            }],
            HashMap::new(),
            2,
            3,
        );
        let ts = "2026-01-01T10:00:00";
        let three = [
            det([0.0, 0.0, 10.0, 100.0]),
            det([100.0, 0.0, 110.0, 100.0]),
            det([200.0, 0.0, 210.0, 100.0]),
        ];
        let first = p.process(&three, ts);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].behavior, "occupancy_over");
        assert!(first[0].detail.contains("在场人数 3 超过阈值 2"));
        // 冷却期内（5s * 5fps = 25 帧）不再触发
        for _ in 0..24 {
            assert!(p.process(&three, ts).is_empty());
        }
        assert_eq!(p.process(&three, ts).len(), 1);
    }

    #[test]
    fn time_window_and_weekday_filter() {
        let make = || {
            CameraPipeline::new(
                camera(),
                vec![zone()],
                vec![RuleSpec {
                    time_start: "08:00".into(),
                    time_end: "18:00".into(),
                    weekdays: "1-5".into(),
                    ..rule(1, "enter", 2, 0)
                }],
                HashMap::new(),
                1,
                1,
            )
        };
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        // 2026-01-03 是周六 → weekday 过滤
        assert!(make().process(&d, "2026-01-03T10:00:00").is_empty());
        // 2026-01-01 周四 20:00 → 时段外
        assert!(make().process(&d, "2026-01-01T20:00:00").is_empty());
        // 2026-01-01 周四 10:00 → 命中
        assert!(!make().process(&d, "2026-01-01T10:00:00").is_empty());
    }

    #[test]
    fn no_ppe_behavior_falls_back_to_enter_without_rule() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0)],
            HashMap::new(),
            1,
            1,
        );
        let d = [PersonDetection {
            box_: [10.0, 10.0, 100.0, 200.0],
            score: 0.9,
            ppe: PpeStatus::NoPpe,
            native_track_id: None,
        }];
        let ev = p.process(&d, "2026-01-01T10:00:00");
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].behavior, "enter");
        assert!(ev[0].detail.contains("未穿实验服"));
    }

    #[test]
    fn frame_ts_is_deterministic() {
        assert_eq!(frame_ts_for(0, 5.0), "2026-01-01T00:00:00");
        assert_eq!(frame_ts_for(5, 5.0), "2026-01-01T00:00:01");
        assert_eq!(frame_ts_for(10, 5.0), "2026-01-01T00:00:02");
    }

    struct FakePpe(PpeStatus);
    impl PpeRunner for FakePpe {
        fn statuses(
            &mut self,
            _bgr: &[u8],
            _w: u32,
            _h: u32,
            boxes: &[[f32; 4]],
        ) -> Vec<PpeStatus> {
            vec![self.0; boxes.len()]
        }
    }

    #[test]
    fn ppe_runner_no_coat_triggers_enter_no_ppe() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0), rule(2, "enter_no_ppe", 3, 0)],
            HashMap::new(),
            1,
            1,
        );
        p.set_ppe(Some(Box::new(FakePpe(PpeStatus::NoPpe))));
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        let frame = ([0u8; 12], 2u32, 2u32);
        let ev = p.process_with_frame(
            &d,
            "2026-01-01T10:00:00",
            Some((frame.0.as_slice(), frame.1, frame.2)),
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].behavior, "enter_no_ppe");
        assert_eq!(ev[0].level, 3);
        assert!(ev[0].detail.contains("未穿实验服"));
    }

    #[test]
    fn unmasked_person_does_not_trigger_coat_rule_without_coat_evidence() {
        struct Unmasked;
        impl PpeRunner for Unmasked {
            fn statuses(&mut self, _: &[u8], _: u32, _: u32, boxes: &[[f32; 4]]) -> Vec<PpeStatus> {
                vec![PpeStatus::Unknown; boxes.len()]
            }

            fn observations(
                &mut self,
                _: &[u8],
                _: u32,
                _: u32,
                boxes: &[[f32; 4]],
            ) -> Vec<PpeObservation> {
                vec![
                    PpeObservation {
                        coat: PpeStatus::Unknown,
                        mask: PpeStatus::NoPpe,
                        ..Default::default()
                    };
                    boxes.len()
                ]
            }
        }
        let mut pipe = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter_no_ppe", 2, 0), rule(2, "no_mask", 3, 15)],
            HashMap::new(),
            1,
            1,
        );
        let person = PersonDetection {
            box_: [10., 10., 60., 90.],
            score: 0.9,
            ppe: PpeStatus::Unknown,
            native_track_id: None,
        };
        assert!(pipe.process(&[person], "2026-11-23T12:00:00").is_empty());
        pipe.set_ppe(Some(Box::new(Unmasked)));
        let mut events = Vec::new();
        for frame in 1..=11 {
            events.extend(pipe.process_with_frame(
                &[person],
                &frame_ts_for(frame, 5.0),
                Some((&[0], 1, 1)),
            ));
        }
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].behavior, "no_mask");
        assert_eq!(events[0].level, 3);
    }

    #[test]
    fn ppe_runner_wearing_triggers_plain_enter() {
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0), rule(2, "enter_no_ppe", 3, 0)],
            HashMap::new(),
            1,
            1,
        );
        p.set_ppe(Some(Box::new(FakePpe(PpeStatus::Wearing))));
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        let ev = p.process_with_frame(
            &d,
            "2026-01-01T10:00:00",
            Some(([0u8; 12].as_slice(), 2, 2)),
        );
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].behavior, "enter");
        assert!(ev[0].detail.contains("已穿实验服"));
    }

    #[test]
    fn ppe_runner_not_called_when_all_inside() {
        // 已在区内（无进场候选）→ 不触发整帧 PPE 推理（惰性语义）
        let mut p = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0)],
            HashMap::new(),
            1,
            1,
        );
        struct CountingPpe(std::sync::Arc<std::sync::atomic::AtomicU32>);
        impl PpeRunner for CountingPpe {
            fn statuses(
                &mut self,
                _b: &[u8],
                _w: u32,
                _h: u32,
                boxes: &[[f32; 4]],
            ) -> Vec<PpeStatus> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                vec![PpeStatus::Unknown; boxes.len()]
            }
        }
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
        p.set_ppe(Some(Box::new(CountingPpe(calls.clone()))));
        let d = [det([10.0, 10.0, 100.0, 200.0])];
        let first = p.process_with_frame(
            &d,
            "2026-01-01T10:00:00",
            Some(([0u8; 12].as_slice(), 2, 2)),
        );
        assert_eq!(first.len(), 1);
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "进场帧必须跑一次 PPE"
        );
        assert!(p.ppe_elapsed().is_some());
        let second = p.process_with_frame(
            &d,
            "2026-01-01T10:00:01",
            Some(([0u8; 12].as_slice(), 2, 2)),
        );
        assert!(second.is_empty());
        assert!(p.ppe_elapsed().is_none());
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "已在区内不应重复推理（惰性）"
        );
    }

    #[test]
    fn native_tracks_bypass_bytetrack_and_trigger_same_zone_rules() {
        let mut pipe = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0), rule(2, "enter_no_ppe", 3, 0)],
            HashMap::new(),
            1,
            1,
        );
        let det = PersonDetection {
            box_: [10.0, 10.0, 100.0, 200.0],
            score: 0.95,
            ppe: PpeStatus::NoPpe,
            native_track_id: Some(77),
        };
        let events = pipe.process(&[det], "2026-12-07T10:00:00");
        assert_eq!(pipe.active_tracker(), "native");
        assert!(pipe.can_resume_track(77));
        assert_eq!(pipe.last_tracks().len(), 1);
        assert_eq!(pipe.last_tracks()[0].id, 77);
        let tracker_snap = pipe.tracker.state_snapshot();
        assert_eq!(tracker_snap.0.len(), 0);
        assert_eq!(tracker_snap.1.len(), 0);
        assert_eq!(tracker_snap.2.len(), 0);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].track_id, 77);
        assert_eq!(events[0].behavior, "enter_no_ppe");
    }

    #[test]
    fn box_only_detections_use_bytetrack_and_mode_switch_isolates_sessions() {
        let mut pipe = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0)],
            HashMap::new(),
            1,
            1,
        );
        let box_only = [det([10.0, 10.0, 100.0, 200.0])];
        let first_events = pipe.process(&box_only, "2026-12-07T10:00:00");
        assert_eq!(pipe.active_tracker(), "bytetrack");
        assert_eq!(first_events.len(), 1);
        assert_eq!(first_events[0].track_id, 1);

        let native = [PersonDetection {
            box_: [10.0, 10.0, 100.0, 200.0],
            score: 0.92,
            ppe: PpeStatus::Wearing,
            native_track_id: Some(5),
        }];
        let second_events = pipe.process(&native, "2026-12-07T10:00:01");
        assert_eq!(pipe.active_tracker(), "native");
        assert!(pipe.can_resume_track(100_005));
        assert_eq!(second_events.len(), 1);
        assert_eq!(second_events[0].track_id, 100_005);
        assert_eq!(pipe.tracker.state_snapshot().0.len(), 0);
    }

    #[test]
    fn ppe_failure_reports_error_without_polluting_compliance_unknown() {
        struct FailingPpe;
        impl PpeRunner for FailingPpe {
            fn last_error(&self) -> Option<&str> {
                Some("injected GPU PPE inference error")
            }
            fn statuses(&mut self, _: &[u8], _: u32, _: u32, boxes: &[[f32; 4]]) -> Vec<PpeStatus> {
                vec![PpeStatus::Unknown; boxes.len()]
            }
        }

        let mut pipe = CameraPipeline::new(
            camera(),
            vec![zone()],
            vec![rule(1, "enter", 2, 0)],
            HashMap::new(),
            1,
            1,
        );
        pipe.set_ppe(Some(Box::new(FailingPpe)));
        let _ = pipe.process_with_recheck(
            &[det([10.0, 10.0, 100.0, 200.0])],
            "2026-12-07T10:00:00",
            Some(([0u8; 12].as_slice(), 2, 2)),
            true,
            true,
        );
        assert_eq!(
            pipe.last_ppe_error(),
            Some("injected GPU PPE inference error")
        );
        assert!(!pipe.last_ppe_executed());
        assert_eq!(pipe.last_ppe_sample().unknown, 0);
        assert_eq!(pipe.last_ppe_sample().compliant, 0);
        assert_eq!(pipe.last_ppe_sample().violations, 0);
    }

    #[test]
    fn native_zero_and_one_ids_do_not_collide_and_survive_single_empty_frame() {
        let mut pipe = CameraPipeline::new(camera(), vec![zone()], vec![], HashMap::new(), 1, 1);
        let dets = [
            PersonDetection {
                box_: [10.0, 10.0, 90.0, 190.0],
                score: 0.9,
                ppe: PpeStatus::Unknown,
                native_track_id: Some(0),
            },
            PersonDetection {
                box_: [200.0, 10.0, 280.0, 190.0],
                score: 0.9,
                ppe: PpeStatus::Unknown,
                native_track_id: Some(1),
            },
            PersonDetection {
                box_: [400.0, 10.0, 480.0, 190.0],
                score: 0.9,
                ppe: PpeStatus::Unknown,
                native_track_id: Some(-1),
            },
        ];
        pipe.process(&dets, "2026-12-07T10:00:00");
        assert_eq!(pipe.last_tracks().len(), 3);
        let ids: HashSet<i64> = pipe.last_tracks().iter().map(|t| t.id).collect();
        assert_eq!(ids.len(), 3, "0, 1, -1 must map to distinct track IDs");
        assert!(ids.iter().all(|&id| id > 0 && pipe.can_resume_track(id)));

        // 单帧空检测不立刻清除原生轨迹恢复能力
        pipe.process(&[], "2026-12-07T10:00:01");
        assert!(ids.iter().all(|&id| pipe.can_resume_track(id)));

        // 超过 lost_track_buffer 后过期
        for _ in 0..=pipe.native_resume_window() {
            pipe.process(&[], "2026-12-07T10:00:02");
        }
        assert!(ids.iter().all(|&id| !pipe.can_resume_track(id)));
    }
}
