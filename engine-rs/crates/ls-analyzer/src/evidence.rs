//! 预览与事件转码复用按帧率抽取的 JPEG；每份保留数据只占用一次内存预算。
//! 触发后收集短片所需帧，FFmpeg 在后台输出 fMP4，空闲不写录像。

use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use ls_ingest::recording::{BufferBudget, BufferLease};

pub const VIDEO_PRE_S: f64 = 2.0;
pub const VIDEO_POST_S: f64 = 2.0;
/// Limit pending fallback clips for one source as well as the server-wide limit.
pub const MAX_CONCURRENT_RECORDINGS: usize = 3;
const MAX_FALLBACK_FRAMES: usize = 512;

#[derive(Clone)]
pub struct EvidenceFrame {
    /// 源帧序号（诊断/测试断言用；写盘只消费 data）
    #[allow(dead_code)]
    pub index: u64,
    pub data: Bytes,
}

/// 每路证据环形缓冲（数据面单线程写、RPC 线程读——Mutex 足够）。
pub struct EvidenceRing {
    q: VecDeque<EvidenceFrame>,
    stride_cnt: u64,
    stride: u64,
    cap: usize,
    /// 写盘帧率 = 实际喂帧率 min(efps, in_fps)（视频播放速度正确）
    out_fps: f64,
}

impl EvidenceRing {
    pub fn new(in_fps: f64, efps: f64) -> Self {
        let efps = efps.max(1.0);
        let in_fps = in_fps.max(0.1);
        let stride = ((in_fps / efps).round() as u64).max(1);
        let cap_fps = efps.min(in_fps);
        EvidenceRing {
            q: VecDeque::new(),
            stride_cnt: 0,
            stride,
            cap: ((cap_fps * VIDEO_PRE_S) as usize)
                .saturating_add(10)
                .min(MAX_FALLBACK_FRAMES),
            out_fps: cap_fps,
        }
    }

    /// 本帧是否命中抽帧（逐帧调用；与 Python _ring_count 步进口径一致）
    pub fn hit(&mut self) -> bool {
        let h = self.stride_cnt.is_multiple_of(self.stride);
        self.stride_cnt += 1;
        h
    }

    pub fn push(&mut self, index: u64, jpeg: impl Into<Bytes>) {
        while self.q.len() >= self.cap {
            self.q.pop_front();
        }
        self.q.push_back(EvidenceFrame {
            index,
            data: jpeg.into(),
        });
    }

    /// 全量快照（≈pre_s 秒；事件帧应已在队尾）
    pub fn snapshot(&self) -> Vec<EvidenceFrame> {
        self.q.iter().cloned().collect()
    }

    pub fn latest(&self) -> Option<&EvidenceFrame> {
        self.q.back()
    }

    pub fn out_fps(&self) -> f64 {
        self.out_fps
    }
}

/// 一次事件录像：从环形缓冲共享触发前的帧，触发后由数据面继续补齐。
pub struct ActiveRec {
    /// Mutex：测试可回拨起点（Arc 共享下 DerefMut 不可用）
    pub start: Mutex<Instant>,
    pub frames: Mutex<Vec<Bytes>>,
    pub done: AtomicBool,
    pub limited: AtomicBool,
}

impl ActiveRec {
    pub fn new(pre: Vec<Bytes>) -> Self {
        ActiveRec {
            start: Mutex::new(Instant::now()),
            frames: Mutex::new(pre),
            done: AtomicBool::new(false),
            limited: AtomicBool::new(false),
        }
    }

    pub fn elapsed(&self) -> Duration {
        self.start
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

/// 每路共享存证状态（数据面写、录像收尾读取）。
#[derive(Default)]
pub struct Evidence {
    pub ring: Mutex<Option<EvidenceRing>>,
    pub recs: Mutex<Vec<Arc<ActiveRec>>>,
    budget: BufferBudget,
}

struct BufferedJpeg {
    jpeg: Vec<u8>,
    _lease: BufferLease,
}

impl AsRef<[u8]> for BufferedJpeg {
    fn as_ref(&self) -> &[u8] {
        &self.jpeg
    }
}

impl Evidence {
    pub fn with_budget(budget: BufferBudget) -> Self {
        Self {
            ring: Mutex::default(),
            recs: Mutex::default(),
            budget,
        }
    }

    pub fn new_ring(&self, in_fps: f64, efps: f64) {
        *self.ring.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(EvidenceRing::new(in_fps, efps));
    }

    /// 数据面逐帧喂入：命中抽帧则编码入环并补进活动录像；录像到期置 done。
    /// 返回本帧 JPEG（仅命中抽帧时；事件帧快照由调用方直接编码，
    /// 录像只消费 stride 帧，与 Python `_feed_recordings` 同口径）。
    pub fn feed(&self, frame_index: u64, encode: impl FnOnce() -> Vec<u8>) -> Option<Bytes> {
        // 收尾检查每帧都跑（done 时刻比 Python 的 stride 量化更精确，无害）
        {
            let recs = self.recs.lock().unwrap_or_else(|e| e.into_inner());
            let post_window = Duration::from_secs_f64(VIDEO_POST_S + 0.5);
            for rec in recs.iter() {
                if !rec.done.load(Ordering::SeqCst) && rec.elapsed() >= post_window {
                    rec.done.store(true, Ordering::SeqCst);
                }
            }
        }
        let should_encode = {
            let mut ring_guard = self.ring.lock().unwrap_or_else(|e| e.into_inner());
            ring_guard.as_mut().is_some_and(EvidenceRing::hit)
        };
        if !should_encode {
            return None;
        }
        // 在 ring 锁外完成 CPU 密集型 JPEG 编码，避免阻塞并发预览读取。
        let jpeg = encode();
        if jpeg.is_empty() {
            return None;
        }
        let mut ring_guard = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ring) = ring_guard.as_mut() else {
            return Some(Bytes::from(jpeg));
        };
        while ring.q.len() >= ring.cap {
            ring.q.pop_front();
        }
        let lease = loop {
            if let Some(lease) = self.budget.try_reserve(jpeg.capacity()) {
                break Some(lease);
            }
            // References already pinned by a clip still count; don't evict another source.
            if ring.q.pop_front().is_none() {
                break None;
            }
        };
        let recs = self.recs.lock().unwrap_or_else(|e| e.into_inner());
        let Some(lease) = lease else {
            for rec in recs.iter().filter(|rec| !rec.done.load(Ordering::SeqCst)) {
                rec.limited.store(true, Ordering::SeqCst);
                rec.done.store(true, Ordering::SeqCst);
            }
            // The current JPEG is still available for a snapshot or preview, not retained as video.
            return Some(Bytes::from(jpeg));
        };
        let jpeg = Bytes::from_owner(BufferedJpeg {
            jpeg,
            _lease: lease,
        });
        ring.push(frame_index, jpeg.clone());
        for rec in recs.iter() {
            let mut frames = rec.frames.lock().unwrap_or_else(|e| e.into_inner());
            if rec.done.load(Ordering::SeqCst) {
                continue;
            }
            if frames.len() >= MAX_FALLBACK_FRAMES {
                rec.limited.store(true, Ordering::SeqCst);
                rec.done.store(true, Ordering::SeqCst);
            } else {
                frames.push(jpeg.clone());
            }
        }
        Some(jpeg)
    }

    /// 数据面退出时收尾：未补齐的录像立即置 done（帧数不足也落盘，有比没有强）。
    pub fn flush(&self) {
        let mut ring = self.ring.lock().unwrap_or_else(|e| e.into_inner());
        *ring = None;
        for rec in self.recs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            rec.done.store(true, Ordering::SeqCst);
        }
    }
}

/// 原始 BGR 帧直接送入 JPEG 编码器，质量 82（D1-A）。
pub fn encode_jpeg_bgr(data: &[u8], width: u32, height: u32) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity((data.len() / 16).max(32 * 1024));
    let enc = jpeg_encoder::Encoder::new(&mut out, 82);
    enc.encode(
        data,
        width as u16,
        height as u16,
        jpeg_encoder::ColorType::Bgr,
    )
    .map_err(|e| format!("jpeg encode: {e}"))?;
    Ok(out)
}

/// Stream fMP4 into a staging sink. Never write more than the byte limit; on
/// failure the caller must discard the staging sink. Retry a different codec
/// only if the primary process exited before producing any data.
pub fn encode_mp4(
    frames: &[impl AsRef<[u8]> + Sync],
    fps: f64,
    limit: u64,
    output: &mut (impl Write + Send),
) -> io::Result<u64> {
    if frames.is_empty() || !fps.is_finite() || fps <= 0.0 || limit == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "无有效录像输入或空间",
        ));
    }
    match encode_mp4_with(
        frames,
        fps,
        limit,
        output,
        &["libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p"],
    ) {
        Err(error) if error.kind() == io::ErrorKind::Unsupported => {
            encode_mp4_with(frames, fps, limit, output, &["mpeg4", "-q:v", "5"])
        }
        result => result,
    }
}

fn encode_mp4_with(
    frames: &[impl AsRef<[u8]> + Sync],
    fps: f64,
    limit: u64,
    output: &mut (impl Write + Send),
    codec: &[&str],
) -> io::Result<u64> {
    const TIMEOUT: Duration = Duration::from_secs(20);
    let mut cmd = std::process::Command::new(ls_core::bin::find("ffmpeg"));
    cmd.args([
        "-hide_banner",
        "-v",
        "error",
        "-f",
        "image2pipe",
        "-c:v",
        "mjpeg",
        "-framerate",
        &format!("{fps:.3}"),
        "-i",
        "pipe:0",
    ])
    .arg("-c:v")
    .args(codec)
    .args([
        "-movflags",
        "+empty_moov+default_base_moof+frag_keyframe",
        "-f",
        "mp4",
        "pipe:1",
    ]);
    let (mut child, mut input, mut stream) =
        ls_ingest::child_guard::ChildGuard::spawn_piped(cmd).map_err(io::Error::other)?;
    let deadline = Instant::now() + TIMEOUT;
    std::thread::scope(|scope| {
        let feed = std::thread::Builder::new().spawn_scoped(scope, move || {
            frames
                .iter()
                .try_for_each(|frame| input.write_all(frame.as_ref()))
        })?;
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if let Err(error) = std::thread::Builder::new().spawn_scoped(scope, move || {
            let result = copy_mp4_with_limit(&mut stream, output, limit);
            let _ = tx.send(result);
        }) {
            child.stop();
            return Err(error);
        }
        let written = match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Ok(written)) => written,
            Ok(Err(error)) => {
                child.stop(); // Also wakes the scoped input writer on a closed pipe.
                return Err(error);
            }
            Err(_) => {
                child.stop();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "FFmpeg 视频编码未完成",
                ));
            }
        };
        loop {
            let status = match child.exit_status() {
                Ok(status) => status,
                Err(error) => {
                    child.stop();
                    return Err(error);
                }
            };
            if let Some(status) = status {
                child.wait()?;
                if !status.success() {
                    let kind = if written == 0 {
                        io::ErrorKind::Unsupported
                    } else {
                        io::ErrorKind::InvalidData
                    };
                    return Err(io::Error::new(
                        kind,
                        format!("FFmpeg {}: {status}", codec[0]),
                    ));
                }
                feed.join()
                    .map_err(|_| io::Error::other("FFmpeg 输入线程异常"))??;
                return if written > 0 {
                    Ok(written)
                } else {
                    Err(io::ErrorKind::UnexpectedEof.into())
                };
            }
            if Instant::now() >= deadline {
                child.stop();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "FFmpeg 编码进程未退出",
                ));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    })
}

fn copy_mp4_with_limit(
    stream: &mut impl Read,
    output: &mut impl Write,
    limit: u64,
) -> io::Result<u64> {
    let written = io::copy(&mut stream.take(limit), output)?;
    if written == limit {
        // Look ahead without writing the extra byte. A partial clip is not success.
        let mut extra = [0; 1];
        if stream.read(&mut extra)? != 0 {
            return Err(io::Error::new(
                io::ErrorKind::FileTooLarge,
                "视频超过写入字节预算",
            ));
        }
    }
    Ok(written)
}

/// 视频目录相对 data_dir 的 relpath（proto：video_relpath 相对 data_dir）。
pub fn video_relpath(video_dir: &Path, data_dir: Option<&Path>, file: &str) -> String {
    let base = match data_dir {
        Some(d) if video_dir.strip_prefix(d).is_ok() => {
            video_dir.strip_prefix(d).unwrap_or(video_dir)
        }
        _ => video_dir,
    };
    let mut p = base.to_path_buf();
    p.push(file);
    p.to_string_lossy().replace('\\', "/")
}

/// 环形单元测试：stride/容量/snapshot 语义。
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_stride_and_cap() {
        // 30fps 源、10fps 抽帧：stride=3、out_fps=10、cap=10*2+10=30
        let mut r = EvidenceRing::new(30.0, 10.0);
        assert_eq!(r.out_fps(), 10.0);
        let mut pushed = 0;
        for i in 0..90u64 {
            if r.hit() {
                r.push(i, vec![i as u8]);
                pushed += 1;
            }
        }
        assert_eq!(pushed, 30); // 90 帧 ÷ stride3
        assert_eq!(r.snapshot().len(), 30); // 容量截断
        assert_eq!(r.latest().unwrap().index, 87); // 命中帧 = 0,3,...,87
                                                   // 低帧率源：in_fps < efps → stride=1、cap 按源计
        let mut r = EvidenceRing::new(5.0, 10.0);
        assert_eq!(r.out_fps(), 5.0);
        for i in 0..25u64 {
            if r.hit() {
                r.push(i, vec![0]);
            }
        }
        assert_eq!(r.snapshot().len(), 20); // 5*2+10
    }

    #[test]
    fn one_jpeg_allocation_is_shared_and_stream_end_releases_prebuffer() {
        let ev = Evidence::default();
        ev.new_ring(5.0, 10.0);
        let rec = std::sync::Arc::new(ActiveRec::new(Vec::new()));
        ev.recs.lock().unwrap().push(std::sync::Arc::clone(&rec));
        let preview = ev.feed(1, || vec![1, 2, 3]).unwrap();
        let guard = ev.ring.lock().unwrap();
        let ring = guard.as_ref().unwrap();
        assert_eq!(ring.latest().unwrap().data.as_ptr(), preview.as_ptr());
        assert_eq!(ring.snapshot()[0].data.as_ptr(), preview.as_ptr());
        assert_eq!(rec.frames.lock().unwrap()[0].as_ptr(), preview.as_ptr());
        drop(guard);
        ev.flush();
        assert!(ev.ring.lock().unwrap().is_none());
        assert!(rec.done.load(Ordering::SeqCst));
        assert_eq!(rec.frames.lock().unwrap()[0].as_ref(), &[1, 2, 3]);
    }

    #[test]
    fn camera_budgets_count_pinned_jpegs_and_allow_current_preview_on_pressure() {
        let budget = BufferBudget::new(3);
        let first = Evidence::with_budget(budget.clone());
        let second = Evidence::with_budget(budget.clone());
        first.new_ring(5.0, 10.0);
        second.new_ring(5.0, 10.0);
        let held = first.feed(1, || vec![1, 2, 3]).unwrap();
        first.flush();
        assert!(
            budget.try_reserve(1).is_none(),
            "preview still retains charged memory"
        );
        let preview = second.feed(1, || vec![4, 5, 6]).unwrap();
        assert_eq!(preview.as_ref(), &[4, 5, 6]);
        assert!(second
            .ring
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .latest()
            .is_none());
        drop(held);
        let retained = second.feed(2, || vec![7, 8, 9]).unwrap();
        assert_eq!(
            second
                .ring
                .lock()
                .unwrap()
                .as_ref()
                .unwrap()
                .latest()
                .unwrap()
                .data
                .as_ptr(),
            retained.as_ptr()
        );
        second.flush();
        drop(retained);
        assert!(budget.try_reserve(3).is_some());
        println!("shared JPEG lease held after stop by preview, recovered after final reference");
    }

    #[test]
    fn feed_records_done() {
        let ev = Evidence::default();
        ev.new_ring(5.0, 10.0);
        let rec = Arc::new(ActiveRec::new(vec![
            Bytes::from_static(&[1]),
            Bytes::from_static(&[2]),
        ]));
        ev.recs.lock().unwrap().push(std::sync::Arc::clone(&rec));
        // in_fps=5 → stride=1 → 每帧命中；首帧未到期
        let j = ev.feed(1, || vec![3]);
        assert!(j.is_some());
        assert_eq!(rec.frames.lock().unwrap().len(), 3);
        assert!(!rec.done.load(Ordering::SeqCst));
        // 回拨 start 模拟到期（post 窗口 2.5s）
        *rec.start.lock().unwrap() = Instant::now() - Duration::from_secs_f64(3.0);
        ev.feed(2, || vec![4]);
        assert!(rec.done.load(Ordering::SeqCst));
    }

    #[test]
    fn relpath_handling() {
        assert_eq!(
            video_relpath(
                Path::new("D:/data/videos"),
                Some(Path::new("D:/data")),
                "ev_1.mp4"
            ),
            "videos/ev_1.mp4"
        );
        assert_eq!(
            video_relpath(Path::new("D:/vids"), None, "ev_1.mp4"),
            "D:/vids/ev_1.mp4"
        );
    }

    #[test]
    fn encode_mp4_integration() {
        // R2-302: portable lookup; ffmpeg 可用时**必须**通过（不再静默吞失败）。
        if !ls_core::bin::available("ffmpeg") {
            eprintln!("skip: ffmpeg 不可用");
            return;
        }
        let (w, h) = (64u32, 48u32);
        let mut frames = vec![];
        for i in 0..20u32 {
            let mut bgr = Vec::with_capacity((w * h * 3) as usize);
            for y in 0..h {
                for x in 0..w {
                    bgr.push((x * 4 % 256) as u8);
                    bgr.push((y * 4 % 256) as u8);
                    bgr.push((i * 12 % 256) as u8);
                }
            }
            frames.push(encode_jpeg_bgr(&bgr, w, h).unwrap());
        }
        let mut too_short = Vec::new();
        assert_eq!(
            encode_mp4(&frames, 10.0, 256, &mut too_short)
                .unwrap_err()
                .kind(),
            io::ErrorKind::FileTooLarge
        );
        assert_eq!(too_short.len(), 256);
        let mut mp4 = Vec::new();
        let size = encode_mp4(&frames, 10.0, 1024 * 1024, &mut mp4).expect("encode");
        assert_eq!(mp4.len() as u64, size);
        assert_eq!(&mp4[4..8], b"ftyp");
        let mut cmd = std::process::Command::new(ls_core::bin::find("ffmpeg"));
        cmd.args([
            "-v", "error", "-xerror", "-i", "pipe:0", "-f", "rawvideo", "-pix_fmt", "gray",
            "pipe:1",
        ]);
        let (mut decoder, mut input, mut output) =
            ls_ingest::child_guard::ChildGuard::spawn_piped(cmd).unwrap();
        let decoded = std::thread::scope(|scope| {
            let feed = scope.spawn(move || input.write_all(&mp4).unwrap());
            let mut decoded = Vec::new();
            output.read_to_end(&mut decoded).unwrap();
            feed.join().unwrap();
            decoded
        });
        assert!(decoder.wait().unwrap().success());
        assert_eq!(decoded.len(), (w * h) as usize * frames.len());
        println!(
            "capped at 256; complete clip {size} bytes, decoded {} frames",
            frames.len()
        );
    }

    #[test]
    fn encode_jpeg_bgr_720p_produces_valid_jpeg() {
        let (w, h) = (1280u32, 720u32);
        let bgr = vec![128u8; (w * h * 3) as usize];
        let started = Instant::now();
        let jpeg = encode_jpeg_bgr(&bgr, w, h).expect("encode 720p jpeg");
        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
        assert!(jpeg.len() > 256);
        assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
        assert_eq!(&jpeg[jpeg.len() - 2..], &[0xFF, 0xD9]);
        println!(
            "encode_jpeg_bgr 1280x720 q82: {} bytes in {:.2} ms",
            jpeg.len(),
            elapsed_ms
        );
    }
}
