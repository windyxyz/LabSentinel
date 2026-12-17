use ort::session::Session;
use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Condvar, Mutex, OnceLock, Weak};
use std::time::SystemTime;

#[derive(Clone, Copy, Default)]
pub enum GpuPriority {
    Live,
    #[default]
    Normal,
    Background,
}

thread_local! {
    static PRIORITY: Cell<GpuPriority> = const { Cell::new(GpuPriority::Normal) };
}

/// Sets the priority for the analysis thread. Workers processing a live stream use Live.
pub fn set_thread_gpu_priority(priority: GpuPriority) {
    PRIORITY.set(priority);
}

type Job = Box<dyn FnOnce(&mut Sessions) + Send>;

#[derive(Default)]
struct Queue {
    lanes: [VecDeque<Job>; 3],
    turn: usize,
}

impl Queue {
    fn len(&self) -> usize {
        self.lanes.iter().map(VecDeque::len).sum()
    }

    fn next(&mut self) -> Option<Job> {
        const ORDER: [usize; 12] = [0, 0, 1, 0, 0, 1, 0, 0, 1, 0, 0, 2];
        for _ in ORDER {
            let lane = ORDER[self.turn];
            self.turn = (self.turn + 1) % ORDER.len();
            if let Some(job) = self.lanes[lane].pop_front() {
                return Some(job);
            }
        }
        None
    }
}

#[derive(Default)]
struct GpuScheduler {
    queue: Mutex<Queue>,
    ready: Condvar,
    space: Condvar,
}

impl GpuScheduler {
    fn process() -> Result<&'static Self, String> {
        static SCHEDULER: OnceLock<Result<Arc<GpuScheduler>, String>> = OnceLock::new();
        SCHEDULER
            .get_or_init(|| {
                let scheduler = Arc::new(Self::default());
                let worker = Arc::clone(&scheduler);
                std::thread::Builder::new()
                    .name("ls-dml-worker".into())
                    .spawn(move || worker.run())
                    .map_err(|error| format!("无法启动 DirectML 工作线程: {error}"))?;
                Ok(scheduler)
            })
            .as_deref()
            .map_err(Clone::clone)
    }

    fn run(&self) {
        let mut sessions = Sessions::default();
        loop {
            let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
            let job = loop {
                if let Some(job) = queue.next() {
                    break job;
                }
                queue = self
                    .ready
                    .wait(queue)
                    .unwrap_or_else(|error| error.into_inner());
            };
            self.space.notify_one();
            drop(queue);
            let _guard = dml_lock().lock().unwrap_or_else(|error| error.into_inner());
            // A failed request can release its session without terminating the DirectML worker.
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut sessions)));
        }
    }

    fn execute<T: Send + 'static>(
        &self,
        priority: GpuPriority,
        action: impl FnOnce(&mut Sessions) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        const LIMIT: usize = 64;
        let (send, receive) = mpsc::sync_channel(1);
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        while queue.len() >= LIMIT {
            queue = self
                .space
                .wait(queue)
                .unwrap_or_else(|error| error.into_inner());
        }
        queue.lanes[priority as usize].push_back(Box::new(move |sessions| {
            let _ = send.send(action(sessions));
        }));
        self.ready.notify_one();
        drop(queue);
        receive
            .recv()
            .map_err(|_| "DirectML 工作项异常结束".to_string())?
    }

    fn release(&self, id: u64) {
        let mut queue = self.queue.lock().unwrap_or_else(|error| error.into_inner());
        // A lease may be dropped by a job on this thread. Cleanup must never wait for queue space.
        queue.lanes[GpuPriority::Normal as usize].push_back(Box::new(move |state| {
            state.sessions.remove(&id);
            state.models.retain(|_, lease| lease.strong_count() > 0);
        }));
        self.ready.notify_one();
    }
}

#[derive(Default)]
struct Sessions {
    sessions: HashMap<u64, Session>,
    models: HashMap<ModelKey, Weak<GpuLease>>,
    last_id: u64,
}

#[derive(Eq, Hash, PartialEq)]
struct ModelKey {
    path: PathBuf,
    modified: Option<SystemTime>,
    length: u64,
    adapter: Option<i32>,
}

impl ModelKey {
    fn new(path: &Path, adapter: Option<i32>) -> Result<Self, String> {
        let path = path
            .canonicalize()
            .map_err(|error| format!("找不到模型: {error}"))?;
        let stat = path
            .metadata()
            .map_err(|error| format!("读取模型属性失败: {error}"))?;
        Ok(Self {
            path,
            modified: stat.modified().ok(),
            length: stat.len(),
            adapter,
        })
    }
}

pub(crate) struct GpuLease(u64);

impl Drop for GpuLease {
    fn drop(&mut self) {
        if let Ok(worker) = GpuScheduler::process() {
            worker.release(self.0);
        }
    }
}

pub(crate) enum OrtSession {
    Cpu(Box<Session>),
    Gpu(Arc<GpuLease>),
}

impl OrtSession {
    pub(crate) fn load(path: &Path, use_gpu: bool) -> Result<Self, String> {
        if use_gpu {
            return Self::load_directml(path, directml_adapter());
        }
        build(path, None, None).map(Box::new).map(Self::Cpu)
    }

    fn load_directml(path: &Path, adapter: Option<i32>) -> Result<Self, String> {
        let key = ModelKey::new(path, adapter)?;
        GpuScheduler::process()
            .and_then(|worker| {
                worker.execute(PRIORITY.get(), move |state| {
                    if let Some(lease) = state.models.get(&key).and_then(Weak::upgrade) {
                        return Ok(lease);
                    }
                    let session = build(&key.path, Some(key.adapter), None)?;
                    state.last_id += 1;
                    let lease = Arc::new(GpuLease(state.last_id));
                    state.sessions.insert(lease.0, session);
                    state.models.insert(key, Arc::downgrade(&lease));
                    Ok(lease)
                })
            })
            .map(Self::Gpu)
            .map_err(|error| format!("DirectML 初始化失败（适配器 {adapter:?}）: {error}"))
    }

    pub(crate) fn load_background_cpu(path: &Path) -> Result<Self, String> {
        build(path, None, Some(1)).map(Box::new).map(Self::Cpu)
    }

    pub(crate) fn is_gpu(&self) -> bool {
        matches!(self, Self::Gpu(_))
    }

    pub(crate) fn with<T: Send + 'static>(
        &mut self,
        priority: Option<GpuPriority>,
        action: impl FnOnce(&mut Session) -> Result<T, String> + Send + 'static,
    ) -> Result<T, String> {
        match self {
            Self::Cpu(session) => action(session),
            Self::Gpu(lease) => {
                let lease = Arc::clone(lease);
                GpuScheduler::process()?.execute(
                    priority.unwrap_or_else(|| PRIORITY.get()),
                    move |state| {
                        let session = state
                            .sessions
                            .get_mut(&lease.0)
                            .ok_or("DirectML 会话已释放")?;
                        action(session)
                    },
                )
            }
        }
    }
}

/// The adapter is the DXGI index, independent of the Vulkan enumeration order.
static ADAPTER: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(-1);

pub fn select_directml_adapter(adapter: Option<i32>) {
    ADAPTER.store(adapter.unwrap_or(-1), std::sync::atomic::Ordering::Relaxed);
}

pub fn directml_adapter() -> Option<i32> {
    let value = ADAPTER.load(std::sync::atomic::Ordering::Relaxed);
    (value >= 0).then_some(value)
}

pub fn dml_lock() -> &'static Mutex<()> {
    static LOCK: Mutex<()> = Mutex::new(());
    &LOCK
}

static ORT_CACHE_DIR: OnceLock<Mutex<Option<PathBuf>>> = OnceLock::new();
static ORT_CACHE_APP_VERSION: OnceLock<Mutex<String>> = OnceLock::new();

/// LS-012：配置受管 ORT 优化图缓存目录（`None` 表示关闭缓存）。
pub fn set_ort_cache_dir(dir: Option<PathBuf>) {
    let slot = ORT_CACHE_DIR.get_or_init(|| Mutex::new(None));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = dir;
}

/// LS-012：查询当前受管 ORT 优化图缓存目录。
pub fn ort_cache_dir() -> Option<PathBuf> {
    let slot = ORT_CACHE_DIR.get_or_init(|| Mutex::new(None));
    slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// LS-012：覆盖参与缓存键计算的应用版本号（默认取 `CARGO_PKG_VERSION`）。
pub fn set_ort_cache_app_version(version: impl Into<String>) {
    let slot =
        ORT_CACHE_APP_VERSION.get_or_init(|| Mutex::new(env!("CARGO_PKG_VERSION").to_string()));
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = version.into();
}

/// LS-012：读取参与缓存键计算的应用版本号。
pub fn ort_cache_app_version() -> String {
    let slot =
        ORT_CACHE_APP_VERSION.get_or_init(|| Mutex::new(env!("CARGO_PKG_VERSION").to_string()));
    slot.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// LS-012：计算受管 ORT 优化图缓存确定性 SHA-256 键。
/// 任一维度（应用版本 / 模型内容或标识 / EP 类型 / 适配器索引）变更均自动失效。
pub fn ort_cache_key(
    app_version: &str,
    model_identity: &str,
    ep_kind: &str,
    adapter_id: Option<i32>,
) -> String {
    let adapter = adapter_id.map_or_else(|| "default".to_string(), |id| id.to_string());
    let mut hasher = Sha256::new();
    for field in [
        "ort-graph-v1",
        app_version,
        model_identity,
        ep_kind,
        adapter.as_str(),
    ] {
        let bytes = field.as_bytes();
        hasher.update(&(bytes.len() as u32).to_be_bytes());
        hasher.update(bytes);
    }
    hasher.finalize_hex()
}

/// LS-012：返回受管 ORT 优化图缓存文件路径（`<dir>/ort-<sha256>.onnx`）。
pub fn ort_cache_file_path(
    dir: &Path,
    app_version: &str,
    model_identity: &str,
    ep_kind: &str,
    adapter_id: Option<i32>,
) -> PathBuf {
    let key = ort_cache_key(app_version, model_identity, ep_kind, adapter_id);
    dir.join(format!("ort-{key}.onnx"))
}

fn make_dml_builder(
    environment: &ort::environment::Environment,
    adapter: Option<i32>,
) -> Result<ort::session::builder::SessionBuilder, String> {
    let mut provider = ort::ep::DirectML::default();
    if let Some(adapter) = adapter {
        provider = provider.with_device_id(adapter);
    }
    Session::builder(environment)
        .map_err(|error| error.to_string())?
        .with_memory_pattern(false)
        .map_err(|error| error.to_string())?
        .with_parallel_execution(false)
        .map_err(|error| error.to_string())?
        .with_execution_providers([provider.build().error_on_failure()])
        .map_err(|error| error.to_string())
}

fn build_directml_with_cache(
    environment: &ort::environment::Environment,
    bytes: &[u8],
    adapter: Option<i32>,
) -> Result<Session, String> {
    if let Some(cache_dir) = ort_cache_dir() {
        let model_hash = sha256_hex(bytes);
        let app_ver = ort_cache_app_version();
        let cache_path =
            ort_cache_file_path(&cache_dir, &app_ver, &model_hash, "directml", adapter);
        // 缓存命中：直接加载已优化图，若缓存损坏则清理并平滑回退原始模型
        if cache_path
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
        {
            if let Ok(cached_bytes) = std::fs::read(&cache_path) {
                if let Ok(mut builder) = make_dml_builder(environment, adapter) {
                    if let Ok(session) = builder.commit_from_memory(&cached_bytes) {
                        return Ok(session);
                    }
                }
            }
            let _ = std::fs::remove_file(&cache_path);
        }
        // 缓存未命中：尝试写入临时优化图文件并原子落位，任何读写异常平滑降级为常规加载
        if std::fs::create_dir_all(&cache_dir).is_ok() {
            let pid = std::process::id();
            let key = ort_cache_key(&app_ver, &model_hash, "directml", adapter);
            let tmp_path = cache_dir.join(format!("ort-{key}.{pid}.tmp"));
            if let Ok(builder) = make_dml_builder(environment, adapter) {
                if let Ok(mut cached_builder) = builder.with_optimized_model_path(&tmp_path) {
                    match cached_builder.commit_from_memory(bytes) {
                        Ok(session) => {
                            if tmp_path
                                .metadata()
                                .is_ok_and(|meta| meta.is_file() && meta.len() > 0)
                            {
                                if std::fs::rename(&tmp_path, &cache_path).is_err() {
                                    let _ = std::fs::remove_file(&tmp_path);
                                }
                            } else {
                                let _ = std::fs::remove_file(&tmp_path);
                            }
                            return Ok(session);
                        }
                        Err(_) => {
                            let _ = std::fs::remove_file(&tmp_path);
                        }
                    }
                }
            }
        }
    }
    make_dml_builder(environment, adapter)?
        .commit_from_memory(bytes)
        .map_err(|error| format!("ORT 加载模型失败: {error}"))
}

fn build(path: &Path, dml: Option<Option<i32>>, threads: Option<usize>) -> Result<Session, String> {
    static ENVIRONMENT: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
    let environment = ENVIRONMENT
        .get_or_init(|| {
            ort::environment::init()
                .with_name("labsentinel")
                .build()
                .map_err(|error| format!("ORT 环境初始化失败: {error}（请检查 ORT_DYLIB_PATH）"))
        })
        .as_ref()
        .map_err(Clone::clone)?;
    let bytes = std::fs::read(path).map_err(|error| format!("读取模型失败: {error}"))?;
    if let Some(adapter) = dml {
        return build_directml_with_cache(environment, &bytes, adapter);
    }
    let mut builder = Session::builder(environment).map_err(|error| error.to_string())?;
    if let Some(threads) = threads {
        builder = builder
            .with_intra_threads(threads)
            .map_err(|error| error.to_string())?
            .with_parallel_execution(false)
            .map_err(|error| error.to_string())?;
    }
    builder
        .commit_from_memory(&bytes)
        .map_err(|error| format!("ORT 加载模型失败: {error}"))
}

/// 零依赖 FIPS 180-4 SHA-256（用于受管 ORT 缓存键与模型内容哈希，跨平台无额外 crate 依赖）。
struct Sha256 {
    state: [u32; 8],
    buf: [u8; 64],
    buf_len: usize,
    total_len: u64,
}

impl Sha256 {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn new() -> Self {
        Self {
            state: [
                0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
                0x5be0cd19,
            ],
            buf: [0u8; 64],
            buf_len: 0,
            total_len: 0,
        }
    }

    fn update(&mut self, mut data: &[u8]) {
        self.total_len = self.total_len.wrapping_add(data.len() as u64);
        if self.buf_len > 0 {
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 64 {
                let block = self.buf;
                self.compress(&block);
                self.buf_len = 0;
            }
        }
        while data.len() >= 64 {
            let mut block = [0u8; 64];
            block.copy_from_slice(&data[..64]);
            self.compress(&block);
            data = &data[64..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn compress(&mut self, block: &[u8; 64]) {
        let mut w = [0u32; 64];
        for (i, chunk) in block.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes(*chunk);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = self.state;
        for (&k, &word) in Self::K.iter().zip(w.iter()) {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = h
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(k)
                .wrapping_add(word);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        self.state[0] = self.state[0].wrapping_add(a);
        self.state[1] = self.state[1].wrapping_add(b);
        self.state[2] = self.state[2].wrapping_add(c);
        self.state[3] = self.state[3].wrapping_add(d);
        self.state[4] = self.state[4].wrapping_add(e);
        self.state[5] = self.state[5].wrapping_add(f);
        self.state[6] = self.state[6].wrapping_add(g);
        self.state[7] = self.state[7].wrapping_add(h);
    }

    fn finalize_hex(mut self) -> String {
        let bit_len = self.total_len.wrapping_mul(8);
        self.update(&[0x80]);
        let pad_len = if self.buf_len <= 56 {
            56 - self.buf_len
        } else {
            120 - self.buf_len
        };
        let zeros = [0u8; 64];
        let mut rem = pad_len;
        while rem > 0 {
            let n = rem.min(64);
            self.update(&zeros[..n]);
            rem -= n;
        }
        self.update(&bit_len.to_be_bytes());
        let mut out = String::with_capacity(64);
        for word in self.state {
            out.push_str(&format!("{word:08x}"));
        }
        out
    }
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize_hex()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheduler_uses_one_named_thread_for_all_priorities() {
        let ids: Vec<_> = (0..6)
            .map(|index| {
                std::thread::spawn(move || {
                    let priority = [
                        GpuPriority::Live,
                        GpuPriority::Normal,
                        GpuPriority::Background,
                    ][index % 3];
                    GpuScheduler::process()
                        .unwrap()
                        .execute(priority, |_| {
                            assert_eq!(std::thread::current().name(), Some("ls-dml-worker"));
                            Ok(std::thread::current().id())
                        })
                        .unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();
        assert!(ids.iter().all(|id| *id == ids[0]));
    }

    #[test]
    fn sha256_matches_nist_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn ort_cache_key_is_deterministic_and_invalidates_on_any_dimension_change() {
        let base = ort_cache_key("0.9.6", "model-hash-a", "directml", Some(0));
        let same = ort_cache_key("0.9.6", "model-hash-a", "directml", Some(0));
        assert_eq!(base, same);
        assert_eq!(base.len(), 64);
        assert!(base.bytes().all(|b| b.is_ascii_hexdigit()));

        let diff_ver = ort_cache_key("0.9.7", "model-hash-a", "directml", Some(0));
        let diff_model = ort_cache_key("0.9.6", "model-hash-b", "directml", Some(0));
        let diff_ep = ort_cache_key("0.9.6", "model-hash-a", "cuda", Some(0));
        let diff_adapter = ort_cache_key("0.9.6", "model-hash-a", "directml", Some(1));
        let default_adapter = ort_cache_key("0.9.6", "model-hash-a", "directml", None);

        assert_ne!(base, diff_ver);
        assert_ne!(base, diff_model);
        assert_ne!(base, diff_ep);
        assert_ne!(base, diff_adapter);
        assert_ne!(base, default_adapter);

        let path = ort_cache_file_path(
            Path::new("cache-root"),
            "0.9.6",
            "model-hash-a",
            "directml",
            Some(0),
        );
        let file_name = path.file_name().unwrap().to_str().unwrap();
        assert!(crate::is_ort_graph_cache_name(file_name));
        assert!(!crate::is_ort_graph_cache_name("yolo11n.onnx"));
        assert!(!crate::is_ort_graph_cache_name("ort-short.onnx"));
        assert!(!crate::is_ort_graph_cache_name(
            "ncnn-0000000000000000000000000000000000000000000000000000000000000000-pipelines-0.dpapi"
        ));
    }

    #[test]
    fn ort_cache_dir_and_version_roundtrip() {
        let prev_dir = ort_cache_dir();
        let prev_ver = ort_cache_app_version();

        set_ort_cache_dir(Some(PathBuf::from("ort-graph-cache-test")));
        assert_eq!(ort_cache_dir(), Some(PathBuf::from("ort-graph-cache-test")));
        set_ort_cache_app_version("1.0.0-rc1");
        assert_eq!(ort_cache_app_version(), "1.0.0-rc1");

        set_ort_cache_dir(prev_dir);
        set_ort_cache_app_version(prev_ver);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "uses the packaged ONNX Runtime and model; the adapter is deliberately invalid"]
    fn invalid_directml_adapter_does_not_open_cpu_session() {
        let path = std::path::PathBuf::from(std::env::var_os("LS_BENCH_PERSON_MODEL").unwrap());
        let adapter = i32::MAX;
        let error = OrtSession::load_directml(&path, Some(adapter))
            .err()
            .expect("an invalid DXGI adapter must not open a CPU session");
        assert!(error.contains("DirectML 初始化失败"), "{error}");
        assert!(error.contains(&adapter.to_string()), "{error}");
        assert!(!OrtSession::load(&path, false).unwrap().is_gpu());
        eprintln!("invalid DXGI adapter rejected: {error}");
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires a physical DirectML adapter and the packaged ONNX Runtime"]
    fn two_camera_leases_share_the_directml_session() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../Resources/dist/rust/labsentinel-server/models/yolo11n.onnx");
        let mut first = OrtSession::load(&path, true).unwrap();
        let second = OrtSession::load(&path, true).unwrap();
        let (OrtSession::Gpu(a), OrtSession::Gpu(b)) = (&first, &second) else {
            panic!("the model fell back to CPU");
        };
        assert!(Arc::ptr_eq(a, b));
        drop(second);
        first
            .with(None, |session| {
                let input =
                    ort::value::Tensor::from_array(([1, 3, 640, 640], vec![0f32; 3 * 640 * 640]))
                        .map_err(|error| error.to_string())?;
                let output = session
                    .run(ort::inputs![input])
                    .map_err(|error| error.to_string())?;
                assert!(output.iter().next().is_some());
                Ok(())
            })
            .unwrap();
    }
}
