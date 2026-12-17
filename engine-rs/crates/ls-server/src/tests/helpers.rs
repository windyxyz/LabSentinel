// A4（2026-11-12）：从 main.rs 的 #[cfg(test)] mod tests 迁出。
// 根门面 re-export（handlers/state/util/router）+ 显式 axum/serde 类型导入。
use crate::*;
use axum::response::Response;
use axum::Router;
use serde_json::Value;
use tower::ServiceExt;
pub(crate) fn test_state(db: &str) -> Shared {
    test_state_cfg(db, "", false)
}

pub(crate) fn test_state_cfg(db: &str, admin_token: &str, read_protected: bool) -> Shared {
    test_state_cfg_dir(db, admin_token, read_protected, "D:/tmp")
}

pub(crate) fn test_state_cfg_dir(
    db: &str,
    admin_token: &str,
    read_protected: bool,
    data_dir: &str,
) -> Shared {
    test_state_custom(db, admin_token, read_protected, data_dir, true, "")
}

/// 变体：可指定 testing（R2-108 回归用——生产态 testserver 必须被拒）与
/// web_dist（静态服务回归用）；空串 = 不挂载静态服务。
pub(crate) fn test_state_custom(
    db: &str,
    admin_token: &str,
    _read_protected: bool,
    data_dir: &str,
    testing: bool,
    web_dist: &str,
) -> Shared {
    let pool = ls_store::StorePool::open(db).unwrap();
    let remote = pool
        .with_read(|store| {
            Ok(crate::remote_access::RemoteAccess::load(
                store,
                std::path::Path::new(data_dir),
            ))
        })
        .unwrap();
    Arc::new(AppState {
        db_path: db.into(),
        pool,
        admin_token: admin_token.into(),
        remote,
        trusted_hosts: vec!["127.0.0.1".into(), "localhost".into()],
        allowed_origins: vec![],
        web_dist: web_dist.into(),
        data_dir: data_dir.into(),
        version: "1.0.0".into(),
        events_tx: broadcast::channel(16).0,
        jobs: Arc::new(ls_jobs::Jobs::new(
            std::path::PathBuf::from(db),
            ls_jobs::JobsConfig::default_for_db(std::path::Path::new(db)),
        )),
        testing,
        workers: crate::worker::Workers::default(),
        mqtt: None,
        go2rtc: Arc::new(crate::go2rtc::Go2rtcSupervisor::new(false)),
        detections: Default::default(),
        faces: Default::default(),
        thermal: Default::default(),
        local_vlm: Default::default(),
        semantic: Default::default(),
        storage: Default::default(),
        compute: Default::default(),
    })
}

pub(crate) async fn body_json(resp: Response) -> Value {
    let b = http_body_util::BodyExt::collect(resp.into_body())
        .await
        .unwrap()
        .to_bytes();
    serde_json::from_slice(&b).unwrap()
}

/// 路由与服务测试使用产品当前结构；历史迁移由 ls-store 的迁移测试覆盖。
pub(crate) fn seed_schema(path: &std::path::Path) {
    let store = ls_store::Store::open(path.to_str().unwrap()).unwrap();
    store.ensure_schema().unwrap();
    store.migrate().unwrap();
}

/// 构造请求并直接经 router 发送（oneshot），返回响应。
pub(crate) async fn req(app: &Router, method: &str, uri: &str, body: Option<Value>) -> Response {
    req_hdr(app, method, uri, body, &[]).await
}

/// 同 req，但可附带额外请求头（令牌测试用）。
pub(crate) async fn req_hdr(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
    headers: &[(&str, &str)],
) -> Response {
    let b = axum::http::Request::builder()
        .method(method)
        .uri(uri)
        .header("host", "127.0.0.1");
    let b = headers.iter().fold(b, |acc, (k, v)| acc.header(*k, *v));
    let request = if let Some(v) = &body {
        b.header("content-type", "application/json")
            .body(axum::body::Body::from(v.to_string()))
            .unwrap()
    } else {
        b.body(axum::body::Body::empty()).unwrap()
    };
    app.clone().oneshot(request).await.unwrap()
}

pub(crate) struct HeldReadPool {
    stop: Vec<std::sync::mpsc::Sender<()>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl HeldReadPool {
    pub(crate) fn fill(st: &crate::state::Shared) -> Self {
        use std::{
            sync::mpsc,
            thread,
            time::{Duration, Instant},
        };
        let (ready, entered) = mpsc::channel();
        let mut pool = Self {
            stop: Vec::new(),
            threads: Vec::new(),
        };
        for _ in 0..4 {
            let readers = st.pool.clone();
            let ready = ready.clone();
            let (stop, release) = mpsc::channel();
            pool.stop.push(stop);
            pool.threads.push(thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    match readers.with_read(|_| {
                        ready.send(()).unwrap();
                        let _ = release.recv_timeout(Duration::from_secs(8));
                        Ok(())
                    }) {
                        Ok(()) => return,
                        Err(error)
                            if ls_store::pool::is_read_pool_busy(&error)
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(5))
                        }
                        Err(error) => panic!("could not fill read pool: {error}"),
                    }
                }
            }));
        }
        drop(ready);
        for _ in 0..4 {
            entered.recv_timeout(Duration::from_secs(4)).unwrap();
        }
        pool
    }
}

impl Drop for HeldReadPool {
    fn drop(&mut self) {
        self.stop.clear();
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }
}
