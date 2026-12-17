// Shared server state — lean single-host admin + lightweight mobile remote access.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use tokio::sync::broadcast;

pub struct AppState {
    pub db_path: String,
    pub pool: ls_store::StorePool,
    pub admin_token: String,
    pub(crate) remote: crate::remote_access::RemoteAccess,
    pub trusted_hosts: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub web_dist: String,
    pub data_dir: String,
    pub version: String,
    pub events_tx: broadcast::Sender<String>,
    pub jobs: Arc<ls_jobs::Jobs>,
    pub testing: bool,
    pub workers: crate::worker::Workers,
    pub mqtt: Option<Arc<ls_dispatch::mqtt::MqttBus>>,
    pub go2rtc: crate::go2rtc::SharedGo2rtc,
    pub(crate) detections: DetectionStreams,
    pub(crate) faces: crate::local_face::FaceRuntime,
    pub(crate) thermal: crate::handlers::telemetry::ThermalRuntime,
    pub(crate) local_vlm: crate::local_vlm::LocalVlm,
    pub(crate) semantic: crate::semantic::SemanticRuntime,
    pub(crate) storage: crate::storage::StorageRuntime,
    pub(crate) compute: crate::compute::ComputeRuntime,
}

#[derive(Default)]
pub(crate) struct DetectionStreams(Mutex<HashMap<i64, Weak<broadcast::Sender<String>>>>);

impl DetectionStreams {
    pub fn subscribe(&self, camera: i64) -> Arc<broadcast::Sender<String>> {
        let mut streams = self.0.lock().unwrap_or_else(|e| e.into_inner());
        streams.retain(|_, sender| sender.strong_count() > 0);
        if let Some(sender) = streams.get(&camera).and_then(Weak::upgrade) {
            return sender;
        }
        let sender = Arc::new(broadcast::Sender::new(4));
        streams.insert(camera, Arc::downgrade(&sender));
        sender
    }

    pub fn subscribed(&self, camera: i64) -> Option<Arc<broadcast::Sender<String>>> {
        let streams = self.0.lock().ok()?;
        streams
            .get(&camera)
            .and_then(Weak::upgrade)
            .filter(|sender| sender.receiver_count() > 0)
    }
}

pub type Shared = Arc<AppState>;
