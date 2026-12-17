use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use ls_analyzer::evidence::{
    ActiveRec, Evidence, MAX_CONCURRENT_RECORDINGS, VIDEO_POST_S, VIDEO_PRE_S,
};
use ls_ingest::recording::{ClipCoverage, PendingClip, Recorder, RecordingError};
use ls_store::{EventRecording, Store};

use super::{EventSink, Shared};

const MAX_SERVER_RECORDINGS: usize = 8;

fn acquire_slot(st: &Shared) -> Option<tokio::sync::OwnedSemaphorePermit> {
    st.workers
        .recording_slots
        .get_or_init(|| Arc::new(tokio::sync::Semaphore::new(MAX_SERVER_RECORDINGS)))
        .clone()
        .try_acquire_owned()
        .ok()
}

#[derive(Default)]
pub(super) struct MotionRecording {
    previous: Option<[u8; 64 * 36]>,
    moving: bool,
    last_trigger: Option<Instant>,
}

impl MotionRecording {
    pub(super) fn observe(
        &mut self,
        frame: &ls_ingest::Frame,
        arrived: Instant,
        threshold: f32,
    ) -> bool {
        use ls_analyzer::motion::{downsample_gray, mean_abs_diff};
        let gray = downsample_gray(&frame.data, frame.width, frame.height);
        let moving = self
            .previous
            .replace(gray)
            .is_some_and(|prev| mean_abs_diff(&prev, &gray) >= threshold.max(2.0));
        let started = moving && !self.moving;
        self.moving = moving;
        if started
            && self.last_trigger.is_none_or(|last| {
                arrived.saturating_duration_since(last) >= Duration::from_secs(30)
            })
        {
            self.last_trigger = Some(arrived);
            true
        } else {
            false
        }
    }
}

pub(super) fn spawn_finalize(st: &Shared, evidence: &Arc<Evidence>, event: i64) {
    spawn_finalize_at(st, evidence, event, None, SystemTime::now());
}

pub(super) fn spawn_finalize_at(
    st: &Shared,
    evidence: &Arc<Evidence>,
    event: i64,
    recorder: Option<&Recorder>,
    at: SystemTime,
) {
    let Ok(store) = Store::open(&st.db_path) else {
        return;
    };
    match store.start_event_recording(event) {
        Ok(true) => {}
        Ok(false) => return,
        Err(error) => {
            crate::logger::warn(&format!("event#{event} 无法登记录像: {error}"));
            return;
        }
    }
    let Some(permit) = acquire_slot(st) else {
        let _ = store.event_recording_failed(event, "busy");
        return;
    };
    let raw = recorder.map(|source| {
        source.trigger(
            at,
            Duration::from_secs_f64(VIDEO_PRE_S),
            Duration::from_secs_f64(VIDEO_POST_S),
        )
    });
    // D3 = A：原编码 fMP4 触发成功时，跳过全环 JPEG 拷贝（零双轨内存复制）
    let decoded = if matches!(raw, Some(Ok(_))) {
        None
    } else {
        reserve_fallback(evidence)
    };
    if decoded.is_none() && !matches!(raw, Some(Ok(_))) {
        let _ = store.event_recording_failed(event, "busy");
        return;
    }
    let state = Arc::clone(st);
    let spawn = std::thread::Builder::new()
        .name(format!("ls-finalize-{event}"))
        .spawn(move || {
            let _permit = permit;
            let sink = EventSink::new(state);
            let result = finish(&sink, event, raw, decoded.as_ref());
            if let Err(reason) = result {
                if let Ok(store) = Store::open(&sink.st.db_path) {
                    let _ = store.event_recording_failed(event, reason);
                }
            }
        });
    if let Err(error) = spawn {
        crate::logger::warn(&format!("event#{event} 无法启动录像收尾: {error}"));
        let _ = store.event_recording_failed(event, "worker_start_failed");
    }
}

fn reserve_fallback(evidence: &Arc<Evidence>) -> Option<FallbackCapture> {
    let buffered = evidence
        .ring
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let ring = buffered.as_ref()?;
    let mut active = evidence
        .recs
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if active.len() >= MAX_CONCURRENT_RECORDINGS {
        return None;
    }
    let frames = ring
        .snapshot()
        .into_iter()
        .map(|frame| frame.data)
        .collect();
    let rec = Arc::new(ActiveRec::new(frames));
    active.push(Arc::clone(&rec));
    Some(FallbackCapture {
        evidence: Arc::clone(evidence),
        rec,
        fps: ring.out_fps(),
    })
}

struct FallbackCapture {
    evidence: Arc<Evidence>,
    rec: Arc<ActiveRec>,
    fps: f64,
}

impl Drop for FallbackCapture {
    fn drop(&mut self) {
        let mut active = self
            .evidence
            .recs
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        active.retain(|item| !Arc::ptr_eq(item, &self.rec));
    }
}

fn finish(
    sink: &EventSink,
    event: i64,
    raw: Option<Result<PendingClip, RecordingError>>,
    decoded: Option<&FallbackCapture>,
) -> Result<(), &'static str> {
    let path = sink.recording_path(event).map_err(|error| {
        crate::logger::warn(&format!("event#{event} 无法创建录像目录: {error}"));
        "write_failed"
    })?;
    let fallback_reason = match raw {
        Some(result) => match result.and_then(|pending| pending.wait(Duration::from_secs(8))) {
            Ok(clip) => {
                let size = clip.output_bytes();
                let reservation = crate::storage::reserve_evidence(&sink.st, &path, size..=size)?;
                match clip.write_mp4(&path) {
                    Ok(coverage) => {
                        reservation.commit(size);
                        return sink
                            .persist_original(event, &path, coverage)
                            .map_err(|error| {
                                crate::logger::warn(&format!(
                                    "event#{event} 无法登记录像: {error}"
                                ));
                                "database_failed"
                            });
                    }
                    Err(error) => {
                        crate::logger::warn(&format!("event#{event} 无法保存原编码录像: {error}"));
                        Some("write_failed")
                    }
                }
            }
            Err(error) => Some(error.as_str()),
        },
        None => None,
    };
    let decoded = decoded.ok_or(fallback_reason.unwrap_or("unavailable"))?;
    let rec = &decoded.rec;
    let deadline = Instant::now()
        + Duration::from_secs_f64((VIDEO_POST_S + 1.5 - rec.elapsed().as_secs_f64()).max(0.0));
    while !rec.done.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let mut frames = rec.frames.lock().unwrap_or_else(|error| error.into_inner());
    rec.done.store(true, Ordering::SeqCst);
    let reason = if rec.limited.load(Ordering::SeqCst) {
        Some("buffer_limit")
    } else {
        fallback_reason
    };
    let frames_to_encode = std::mem::take(&mut *frames);
    drop(frames);
    sink.finalize(event, &frames_to_encode, decoded.fps, reason)
}

impl EventSink {
    fn recording_path(&self, event: i64) -> std::io::Result<PathBuf> {
        std::fs::create_dir_all(&self.paths.videos)?;
        Ok(self.paths.videos.join(format!("ev_{event}.mp4")))
    }

    pub(super) fn finalize(
        &self,
        event: i64,
        frames: &[impl AsRef<[u8]> + Sync],
        fps: f64,
        reason: Option<&'static str>,
    ) -> Result<(), &'static str> {
        const MAX_CLIP_BYTES: u64 = 32 * 1024 * 1024;
        const MIN_CLIP_BYTES: u64 = 64 * 1024;
        if frames.is_empty() {
            return Err(reason.unwrap_or("encode_failed"));
        }
        let path = self.recording_path(event).map_err(|_| "write_failed")?;
        let reservation =
            crate::storage::reserve_evidence(&self.st, &path, MIN_CLIP_BYTES..=MAX_CLIP_BYTES)?;
        let mut temporary = tempfile::Builder::new()
            .prefix("ev-encoding-")
            .suffix(".part")
            .tempfile_in(&self.paths.videos)
            .map_err(|_| "write_failed")?;
        let written = ls_analyzer::evidence::encode_mp4(
            frames,
            fps,
            reservation.maximum(),
            temporary.as_file_mut(),
        )
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::FileTooLarge {
                reservation.note_denial("storage_clip_limit");
                return "storage_clip_limit";
            }
            crate::logger::warn(&format!("event#{event} 无法保存回退录像: {error}"));
            "encode_failed"
        })?;
        temporary.persist(&path).map_err(|_| "write_failed")?;
        reservation.commit(written);
        self.persist_recording(
            event,
            &path,
            &EventRecording {
                state: "reencoded".into(),
                codec: None,
                start_ts: None,
                end_ts: None,
                reason: reason.map(str::to_owned),
            },
            &[],
        )
        .map_err(|error| {
            crate::logger::warn(&format!("event#{event} 无法登记录像: {error}"));
            "database_failed"
        })
    }

    fn persist_original(
        &self,
        event: i64,
        path: &Path,
        coverage: ClipCoverage,
    ) -> Result<(), String> {
        use ls_core::time::format_system_time_local_iso as iso;
        let keyframes = coverage
            .keyframes
            .into_iter()
            .map(|keyframe| (iso(keyframe.timestamp), keyframe.offset as i64))
            .collect::<Vec<_>>();
        self.persist_recording(
            event,
            path,
            &EventRecording {
                state: "original".into(),
                codec: Some(coverage.codec.as_str().into()),
                start_ts: Some(iso(coverage.start)),
                end_ts: Some(iso(coverage.end)),
                reason: coverage.truncation.map(|reason| reason.as_str().into()),
            },
            &keyframes,
        )
    }

    fn persist_recording(
        &self,
        event: i64,
        path: &Path,
        info: &EventRecording,
        keyframes: &[(String, i64)],
    ) -> Result<(), String> {
        let result = Store::open(&self.st.db_path).and_then(|store| {
            let relative = path.strip_prefix(&self.st.data_dir).unwrap_or(path);
            let saved =
                store.save_event_recording(event, &relative.to_string_lossy(), info, keyframes)?;
            if saved {
                if let Ok(Some(row)) = store.event_by_id(event) {
                    let mut message = super::event_json(&row);
                    message["op"] = serde_json::json!("recording_update");
                    let _ = self.st.events_tx.send(message.to_string());
                }
            }
            Ok(saved)
        });
        match result {
            Ok(true) => Ok(()),
            other => {
                let _ = std::fs::remove_file(path);
                Err(match other {
                    Err(error) => error.to_string(),
                    _ => "事件已清理".into(),
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::helpers::{seed_schema, test_state_cfg_dir};

    #[test]
    fn global_recording_pressure_keeps_event_and_releases_slot_on_end() {
        if !ls_core::bin::available("ffmpeg") {
            eprintln!("skip: ffmpeg 不可用（可设 LS_FFMPEG 指向测试可执行文件）");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("events.db");
        seed_schema(&db);
        let db = db.to_str().unwrap();
        let st = test_state_cfg_dir(db, "", false, dir.path().to_str().unwrap());
        let store = Store::open(db).unwrap();
        let add_event = |name: &str| {
            let camera = store.conn_add_camera(name, "fixture.mp4", "file").unwrap();
            store
                .add_event(&ls_store::NewEvent {
                    camera_id: camera,
                    type_: "no_mask",
                    level: 2,
                    track_id: 1,
                    detail: "fixture",
                    snapshot: None,
                    ts: "2026-12-05T12:00:00",
                })
                .unwrap()
        };
        let blocked = add_event("first");
        let accepted = add_event("second");
        let evidence = Arc::new(Evidence::with_budget(st.workers.recording_memory.clone()));
        evidence.new_ring(5.0, 10.0);
        evidence.feed(1, || {
            ls_analyzer::evidence::encode_jpeg_bgr(&[110; 32 * 32 * 3], 32, 32).unwrap()
        });
        let mut permits: Vec<_> = (0..MAX_SERVER_RECORDINGS)
            .map(|_| acquire_slot(&st).unwrap())
            .collect();
        spawn_finalize(&st, &evidence, blocked);
        assert!(store.event_by_id(blocked).unwrap().is_some());
        let row = store.event_recording(blocked).unwrap().unwrap();
        assert_eq!(row.state, "unavailable");
        assert_eq!(row.reason.as_deref(), Some("busy"));
        drop(permits.pop());
        spawn_finalize(&st, &evidence, accepted);
        evidence.flush();
        let deadline = Instant::now() + Duration::from_secs(20);
        let persisted = loop {
            let row = store.event_recording(accepted).unwrap().unwrap();
            if row.state != "capturing" {
                break row;
            }
            assert!(Instant::now() < deadline, "test clip did not finish");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(persisted.state, "reencoded", "{persisted:?}");
        assert!(dir
            .path()
            .join(format!("videos/ev_{accepted}.mp4"))
            .is_file());
        while !evidence.recs.lock().unwrap().is_empty()
            || st
                .workers
                .recording_slots
                .get()
                .unwrap()
                .available_permits()
                == 0
        {
            assert!(Instant::now() < deadline, "clip did not release resources");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(acquire_slot(&st).is_some());
        println!("8 occupied slots: event kept with busy; one released: stop saved fallback clip and returned slot");
    }
}
