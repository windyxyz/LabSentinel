use std::collections::VecDeque;
use std::time::Duration;

use serde_json::{json, Value};

const SAMPLE_CAPACITY: usize = 1_200;
const PERSON_PPE_SAMPLE_INDEX: usize = 11;
/// LS-012：单帧推理持续慢推理默认阈值（毫秒）及连续触发帧数（仅显式健康告警，绝不静默切换 CPU）。
pub(crate) const DEFAULT_SLOW_INFERENCE_MS: f64 = 500.0;
pub(crate) const SLOW_INFERENCE_CONSECUTIVE_THRESHOLD: u32 = 5;

pub(crate) fn slow_inference_threshold_ms() -> f64 {
    std::env::var("LS_SLOW_INFERENCE_MS")
        .ok()
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|v| v.is_finite())
        .map(|v| v.clamp(50.0, 30_000.0))
        .unwrap_or(DEFAULT_SLOW_INFERENCE_MS)
}

#[derive(Default)]
pub(crate) struct FrameTiming {
    pub read_wait: Duration,
    pub queue_wait: Duration,
    pub analysis_age: Duration,
    pub overwritten: u64,
    pub jpeg: Duration,
    pub detection: Duration,
    pub rules: Duration,
    pub ort: Duration,
    pub directml_wait: Duration,
    pub vulkan: Option<Duration>,
    pub vulkan_first: Option<Duration>,
    pub vulkan_wait: Option<Duration>,
    pub gpu_queue: Option<Duration>,
    pub person_ppe: Option<Duration>,
    pub ppe: ls_analyzer::pipeline::PpeTimings,
    pub analysis: Duration,
    pub persistence: Option<Duration>,
    pub inferred: bool,
    pub directml_calls: u64,
    pub vulkan_calls: u64,
}

#[derive(Clone, Default)]
pub(crate) struct PerformanceWindow {
    samples: VecDeque<[u64; 19]>,
    frames: u64,
    overwritten: u64,
    inferred: u64,
    reconnects: u64,
    directml_calls: u64,
    vulkan_calls: u64,
    consecutive_slow_frames: u32,
    slow_events_total: u64,
    last_inference_ms: f64,
    pub input_kind: &'static str,
    pub capture_backend: &'static str,
}

impl PerformanceWindow {
    pub fn record(&mut self, sample: FrameTiming) {
        self.record_with_slow_threshold(sample, slow_inference_threshold_ms());
    }

    pub fn record_with_slow_threshold(&mut self, sample: FrameTiming, slow_threshold_ms: f64) {
        self.frames += 1;
        self.overwritten += sample.overwritten;
        self.inferred += u64::from(sample.inferred);
        self.directml_calls += sample.directml_calls;
        self.vulkan_calls += sample.vulkan_calls;
        if sample.inferred {
            let infer_ms = sample.person_ppe.unwrap_or(sample.detection).as_secs_f64() * 1_000.0;
            self.last_inference_ms = infer_ms;
            if infer_ms >= slow_threshold_ms {
                self.consecutive_slow_frames = self.consecutive_slow_frames.saturating_add(1);
                self.slow_events_total = self.slow_events_total.saturating_add(1);
            } else {
                self.consecutive_slow_frames = 0;
            }
        }
        if self.samples.len() == SAMPLE_CAPACITY {
            self.samples.pop_front();
        }
        let micros = |duration: Duration| duration.as_micros() as u64;
        self.samples.push_back([
            micros(sample.read_wait),
            micros(sample.jpeg),
            micros(sample.detection),
            micros(sample.rules),
            micros(sample.ort),
            micros(sample.directml_wait),
            micros(sample.analysis),
            sample.persistence.map_or(u64::MAX, micros),
            micros(sample.queue_wait),
            micros(sample.analysis_age),
            sample.vulkan.map_or(u64::MAX, micros),
            sample.person_ppe.map_or(u64::MAX, micros),
            sample.ppe.full_frame.map_or(u64::MAX, micros),
            sample.ppe.crops.map_or(u64::MAX, micros),
            sample.ppe.coat_confirmation.map_or(u64::MAX, micros),
            sample.ppe.close_mask.map_or(u64::MAX, micros),
            sample.vulkan_first.map_or(u64::MAX, micros),
            sample.vulkan_wait.map_or(u64::MAX, micros),
            sample.gpu_queue.map_or(u64::MAX, micros),
        ]);
    }

    pub fn reconnect(&mut self) {
        self.reconnects += 1;
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn reconnects(&self) -> u64 {
        self.reconnects
    }

    /// LS-012：计算当前相机是否处于持续慢推理健康告警态（仅可观测告警，不降级至 CPU）。
    pub fn slow_health(&self, threshold_ms: f64) -> Option<Value> {
        if self.consecutive_slow_frames < SLOW_INFERENCE_CONSECUTIVE_THRESHOLD {
            return None;
        }
        let mut samples: Vec<u64> = self
            .samples
            .iter()
            .map(|s| {
                if s[PERSON_PPE_SAMPLE_INDEX] != u64::MAX {
                    s[PERSON_PPE_SAMPLE_INDEX]
                } else {
                    s[2]
                }
            })
            .filter(|v| *v != u64::MAX && *v > 0)
            .collect();
        samples.sort_unstable();
        let p95_ms = if samples.is_empty() {
            self.last_inference_ms
        } else {
            let rank = (samples.len() * 95).div_ceil(100usize).saturating_sub(1);
            samples[rank] as f64 / 1_000.0
        };
        let detail = format!(
            "连续 {} 帧推理耗时超过 {:.0}ms（最近 {:.1}ms，P95 {:.1}ms）；仅显式健康告警，不会自动切换 CPU",
            self.consecutive_slow_frames, threshold_ms, self.last_inference_ms, p95_ms
        );
        Some(json!({
            "p95_ms": (p95_ms * 10.0).round() / 10.0,
            "last_ms": (self.last_inference_ms * 10.0).round() / 10.0,
            "consecutive_slow": self.consecutive_slow_frames,
            "slow_total": self.slow_events_total,
            "detail": detail,
        }))
    }

    pub fn summary(&self) -> Value {
        let labels = [
            "read_wait_ms",
            "jpeg_ms",
            "detection_ms",
            "rules_with_ppe_ms",
            "ort_run_ms",
            "directml_lock_wait_ms",
            "analysis_after_read_ms",
            "event_work_after_read_ms",
            "capture_queue_ms",
            "analysis_frame_age_ms",
            "vulkan_run_ms",
            "person_ppe_ms",
            "ppe_full_frame_ms",
            "ppe_crop_ms",
            "ppe_coat_confirmation_ms",
            "ppe_close_mask_ms",
            "vulkan_first_run_ms",
            "vulkan_lock_wait_ms",
            "gpu_queue_ms",
        ];
        let mut latency = serde_json::Map::new();
        let mut person_ppe_p95 = None;
        for (index, name) in labels.into_iter().enumerate() {
            let mut samples: Vec<_> = self
                .samples
                .iter()
                .map(|sample| sample[index])
                .filter(|value| *value != u64::MAX)
                .collect();
            samples.sort_unstable();
            latency.insert(
                name.into(),
                if samples.is_empty() {
                    Value::Null
                } else {
                    let percentile_us = |percent: usize| {
                        let rank = (samples.len() * percent)
                            .div_ceil(100usize)
                            .saturating_sub(1);
                        samples[rank]
                    };
                    let p95 = percentile_us(95);
                    if index == PERSON_PPE_SAMPLE_INDEX {
                        person_ppe_p95 = Some(p95);
                    }
                    json!({"p50": percentile_us(50) as f64 / 1_000.0, "p95": p95 as f64 / 1_000.0,
                    "p99": percentile_us(99) as f64 / 1_000.0, "samples": samples.len()})
                },
            );
        }
        // Use the first recorded frame at the PPE P95 rank, not independently
        // ranked per-stage values (they often originate from other frames).
        let person_ppe_p95_frame = person_ppe_p95
            .and_then(|target| {
                self.samples
                    .iter()
                    .find(|sample| sample[PERSON_PPE_SAMPLE_INDEX] == target)
            })
            .map(|frame| {
                [2, 9, 10, PERSON_PPE_SAMPLE_INDEX, 12, 13, 14, 15, 18]
                    .into_iter()
                    .map(|index| {
                        let micros = frame[index];
                        let ms = (micros != u64::MAX).then(|| micros as f64 / 1_000.0);
                        (labels[index].to_owned(), json!(ms))
                    })
                    .collect::<serde_json::Map<String, Value>>()
            });
        let slow_threshold = slow_inference_threshold_ms();
        let slow_alert = self.slow_health(slow_threshold);
        json!({"frames": self.frames, "capture_overwritten_frames": self.overwritten,
        "inferred": self.inferred, "reconnects": self.reconnects, "directml_calls": self.directml_calls,
        "vulkan_calls": self.vulkan_calls, "input": self.input_kind,
        "capture_backend": self.capture_backend,
        "sample_count": self.samples.len(), "latency": latency,
        "person_ppe_p95_frame": person_ppe_p95_frame,
        "slow_inference": {
            "active": slow_alert.is_some(),
            "threshold_ms": slow_threshold,
            "consecutive_slow": self.consecutive_slow_frames,
            "slow_total": self.slow_events_total,
            "detail": slow_alert.as_ref().and_then(|v| v["detail"].as_str()),
        }})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn visual_latency_uses_only_frames_that_ran_the_reported_stage() {
        let mut report = PerformanceWindow::default();
        for _ in 0..30 {
            report.record(FrameTiming {
                inferred: true,
                ..Default::default()
            });
        }
        let empty = report.summary();
        assert!(empty["latency"]["person_ppe_ms"].is_null());
        assert!(empty["latency"]["vulkan_run_ms"].is_null());
        assert!(empty["latency"]["gpu_queue_ms"].is_null());
        assert!(empty["person_ppe_p95_frame"].is_null());
        assert!(empty["latency"]["vulkan_first_run_ms"].is_null());
        report.record(FrameTiming {
            inferred: true,
            person_ppe: Some(Duration::from_millis(28)),
            ppe: ls_analyzer::pipeline::PpeTimings {
                full_frame: Some(Duration::from_millis(12)),
                coat_confirmation: Some(Duration::from_millis(6)),
                ..Default::default()
            },
            vulkan: Some(Duration::from_millis(21)),
            vulkan_first: Some(Duration::from_millis(16)),
            vulkan_wait: Some(Duration::from_millis(3)),
            gpu_queue: Some(Duration::from_millis(3)),
            vulkan_calls: 2,
            ..Default::default()
        });
        let summary = report.summary();
        assert_eq!(summary["inferred"], 31);
        assert_eq!(summary["vulkan_calls"], 2);
        assert_eq!(summary["latency"]["person_ppe_ms"]["p95"], 28.0);
        assert_eq!(summary["latency"]["vulkan_run_ms"]["p95"], 21.0);
        assert_eq!(summary["latency"]["vulkan_first_run_ms"]["p95"], 16.0);
        assert_eq!(summary["latency"]["vulkan_lock_wait_ms"]["p95"], 3.0);
        assert_eq!(summary["latency"]["gpu_queue_ms"]["p95"], 3.0);
        assert_eq!(summary["latency"]["person_ppe_ms"]["samples"], 1);
        assert_eq!(summary["latency"]["detection_ms"]["samples"], 31);
        assert_eq!(summary["latency"]["ppe_full_frame_ms"]["p95"], 12.0);
        assert_eq!(summary["latency"]["ppe_coat_confirmation_ms"]["samples"], 1);
        assert!(summary["latency"]["ppe_crop_ms"].is_null());
    }

    #[test]
    fn ppe_tail_frame_reports_wait_and_stages_from_one_record() {
        let mut report = PerformanceWindow::default();
        report.record(FrameTiming {
            detection: Duration::from_millis(35),
            person_ppe: Some(Duration::from_millis(90)),
            gpu_queue: Some(Duration::from_millis(12)),
            ppe: ls_analyzer::pipeline::PpeTimings {
                crops: Some(Duration::from_millis(21)),
                ..Default::default()
            },
            ..Default::default()
        });
        report.record(FrameTiming {
            detection: Duration::from_millis(44),
            person_ppe: Some(Duration::from_millis(65)),
            gpu_queue: Some(Duration::from_millis(40)),
            ..Default::default()
        });
        let result = report.summary();
        assert_eq!(result["latency"]["gpu_queue_ms"]["p95"], 40.0);
        let tail = &result["person_ppe_p95_frame"];
        assert_eq!(tail["person_ppe_ms"], 90.0);
        assert_eq!(tail["detection_ms"], 35.0);
        assert_eq!(tail["gpu_queue_ms"], 12.0);
        assert_eq!(tail["ppe_crop_ms"], 21.0);
        assert!(tail["ppe_coat_confirmation_ms"].is_null());
    }

    #[test]
    fn slow_inference_triggers_explicit_health_alert_and_recovers_on_fast_frame() {
        let mut win = PerformanceWindow::default();
        for _ in 0..4 {
            win.record_with_slow_threshold(
                FrameTiming {
                    inferred: true,
                    detection: Duration::from_millis(620),
                    ..Default::default()
                },
                500.0,
            );
        }
        assert!(
            win.slow_health(500.0).is_none(),
            "below consecutive threshold must not alert"
        );
        win.record_with_slow_threshold(
            FrameTiming {
                inferred: true,
                detection: Duration::from_millis(700),
                ..Default::default()
            },
            500.0,
        );
        let alert = win
            .slow_health(500.0)
            .expect("5 consecutive slow frames must alert");
        assert_eq!(alert["consecutive_slow"], 5);
        assert!(alert["detail"]
            .as_str()
            .unwrap()
            .contains("不会自动切换 CPU"));
        // Single normal frame clears active consecutive counter without mutating device policy
        win.record_with_slow_threshold(
            FrameTiming {
                inferred: true,
                detection: Duration::from_millis(45),
                ..Default::default()
            },
            500.0,
        );
        assert!(win.slow_health(500.0).is_none());
    }
}
