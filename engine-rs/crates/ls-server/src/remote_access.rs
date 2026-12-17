//! 极简单主机 + 移动端远程访问控制（取代原 access + pairing + devices + share_links 四套重型体系）。
//!
//! - 本机回环（127.0.0.1 / ::1 / localhost）：单管理员免登录全权操作；
//! - 非回环（手机/局域网）：默认拒绝（403）；开启远程访问后，扫码或持单一 `remote_token`
//!   换取 `ls_remote` HttpOnly Cookie，即可在移动端查看状态、实时画面、事件、使用 AI 安全助手并操作控制；
//! - 本机可随时一键关闭或重置令牌（旧手机立即失效）。

use std::net::IpAddr;
use std::path::Path;
use std::sync::Mutex;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::fernet::Fernet;
use crate::middleware::ct_eq;
use crate::state::Shared;
use crate::util::{detail_err, sha256_hex};

pub(crate) const COOKIE_NAME: &str = "ls_remote";
const KEY_ENABLED: &str = "remote.enabled";
const KEY_TOKEN_HASH: &str = "remote.token_hash";
const KEY_TOKEN_ENC: &str = "remote.token_enc";

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ClientAccess {
    pub is_remote: bool,
    pub authenticated: bool,
}

#[derive(Clone, Default)]
struct CachedRemote {
    enabled: bool,
    token_hash: String,
    token_plain: Option<String>,
}

pub(crate) struct RemoteAccess {
    state: Mutex<CachedRemote>,
}

impl RemoteAccess {
    pub fn load(store: &ls_store::Store, data_dir: &Path) -> Self {
        let enabled = store
            .setting_get(KEY_ENABLED)
            .ok()
            .flatten()
            .is_some_and(|v| matches!(v.trim(), "1" | "true" | "yes"));
        let token_hash = store
            .setting_get(KEY_TOKEN_HASH)
            .ok()
            .flatten()
            .unwrap_or_default();
        let token_plain = store
            .setting_get(KEY_TOKEN_ENC)
            .ok()
            .flatten()
            .and_then(|enc| {
                let f = Fernet::load_or_create(data_dir)?;
                let raw = f.decrypt(&enc)?;
                String::from_utf8(raw).ok()
            });
        Self {
            state: Mutex::new(CachedRemote {
                enabled,
                token_hash,
                token_plain,
            }),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).enabled
    }

    pub fn accept_token(&self, raw: &str) -> Option<String> {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.enabled || g.token_hash.is_empty() || raw.is_empty() {
            return None;
        }
        let h = sha256_hex(raw.as_bytes());
        // Return the credential just validated, not a newer one read after a concurrent rotation.
        ct_eq(&h, &g.token_hash).then_some(h)
    }

    pub fn verify_cookie_hash(&self, cookie_val: &str) -> bool {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !g.enabled || g.token_hash.is_empty() || cookie_val.is_empty() {
            return false;
        }
        ct_eq(cookie_val, &g.token_hash)
    }

    pub fn snapshot(&self) -> (bool, Option<String>) {
        let g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (g.enabled, g.token_plain.clone())
    }

    pub fn set_enabled(
        &self,
        store: &ls_store::Store,
        data_dir: &Path,
        enabled: bool,
    ) -> Result<(bool, Option<String>), String> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if enabled && g.token_hash.is_empty() {
            let (plain, hash, enc) = generate_token(data_dir)?;
            store
                .settings_set(&[
                    (KEY_TOKEN_HASH, &hash),
                    (KEY_TOKEN_ENC, &enc),
                    (KEY_ENABLED, "1"),
                ])
                .map_err(|e| e.to_string())?;
            g.token_hash = hash;
            g.token_plain = Some(plain);
        } else {
            store
                .setting_set(KEY_ENABLED, if enabled { "1" } else { "0" })
                .map_err(|e| e.to_string())?;
        }
        g.enabled = enabled;
        Ok((g.enabled, g.token_plain.clone()))
    }

    pub fn rotate(&self, store: &ls_store::Store, data_dir: &Path) -> Result<String, String> {
        let mut g = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (plain, hash, enc) = generate_token(data_dir)?;
        store
            .settings_set(&[(KEY_TOKEN_HASH, &hash), (KEY_TOKEN_ENC, &enc)])
            .map_err(|e| e.to_string())?;
        g.token_hash = hash;
        g.token_plain = Some(plain.clone());
        Ok(plain)
    }
}

fn generate_token(data_dir: &Path) -> Result<(String, String, String), String> {
    let mut bytes = [0u8; 24];
    getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
    let plain: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let hash = sha256_hex(plain.as_bytes());
    let f = Fernet::load_or_create(data_dir).ok_or("无法初始化密钥")?;
    let enc = f.encrypt(plain.as_bytes());
    Ok((plain, hash, enc))
}

pub(crate) fn is_local_console(
    host: &str,
    peer: Option<IpAddr>,
    testing: bool,
    headers: &HeaderMap,
) -> bool {
    let named_local = (!host.is_empty() && crate::is_loopback_host(host))
        || (testing && host.eq_ignore_ascii_case("testserver"));
    named_local
        && peer.map_or(testing, |ip| ip.to_canonical().is_loopback())
        && !headers.contains_key("forwarded")
        && !headers.contains_key("x-forwarded-for")
}

pub(crate) fn cookie_value(headers: &HeaderMap, name: &str) -> Option<String> {
    let raw = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=') {
            if k.trim() == name && !v.trim().is_empty() {
                return Some(v.trim().to_string());
            }
        }
    }
    None
}

fn set_remote_cookie(resp: &mut Response, hash: &str) {
    let val = format!("{COOKIE_NAME}={hash}; Path=/; HttpOnly; SameSite=Lax; Max-Age=2592000");
    if let Ok(hv) = HeaderValue::from_str(&val) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
}

fn clear_remote_cookie(resp: &mut Response) {
    let val = format!("{COOKIE_NAME}=; Path=/; HttpOnly; SameSite=Lax; Max-Age=0");
    if let Ok(hv) = HeaderValue::from_str(&val) {
        resp.headers_mut().append(header::SET_COOKIE, hv);
    }
}

fn current_port() -> u16 {
    std::env::var("LS_PORT")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(8000)
}

pub(crate) async fn remote_config_get(
    State(st): State<Shared>,
    axum::Extension(client): axum::Extension<ClientAccess>,
) -> Response {
    let (enabled, token) = st.remote.snapshot();
    let lan_ips = crate::discovery::lan_addresses();
    let port = current_port();
    let lan_urls: Vec<String> = lan_ips
        .iter()
        .map(|ip| format!("http://{ip}:{port}"))
        .collect();
    if client.is_remote {
        return Json(json!({
            "enabled": enabled,
            "is_remote": true,
            "authenticated": client.authenticated,
        }))
        .into_response();
    }
    let mobile_url = token.as_ref().and_then(|t| {
        lan_urls
            .first()
            .map(|base| format!("{base}/api/remote/auth?token={t}"))
    });
    Json(json!({
        "enabled": enabled,
        "is_remote": false,
        "authenticated": true,
        "lan_urls": lan_urls,
        "token": token,
        "mobile_url": mobile_url,
    }))
    .into_response()
}

#[derive(Deserialize)]
pub(crate) struct RemoteConfigPut {
    enabled: bool,
}

pub(crate) async fn remote_config_put(
    State(st): State<Shared>,
    axum::Extension(client): axum::Extension<ClientAccess>,
    Json(body): Json<RemoteConfigPut>,
) -> Response {
    if client.is_remote {
        return detail_err(StatusCode::FORBIDDEN, "仅本机控制台可修改远程访问开关");
    }
    let data_dir = Path::new(&st.data_dir);
    let res = st
        .pool
        .with_write(|store| Ok(st.remote.set_enabled(store, data_dir, body.enabled)));
    match res {
        Ok(Ok((enabled, token))) => {
            let lan_ips = crate::discovery::lan_addresses();
            let port = current_port();
            let lan_urls: Vec<String> = lan_ips
                .iter()
                .map(|ip| format!("http://{ip}:{port}"))
                .collect();
            let mobile_url = token.as_ref().and_then(|t| {
                lan_urls
                    .first()
                    .map(|base| format!("{base}/api/remote/auth?token={t}"))
            });
            Json(json!({
                "enabled": enabled,
                "lan_urls": lan_urls,
                "token": token,
                "mobile_url": mobile_url,
            }))
            .into_response()
        }
        Ok(Err(msg)) => detail_err(StatusCode::INTERNAL_SERVER_ERROR, &msg),
        Err(e) => detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

pub(crate) async fn remote_rotate(
    State(st): State<Shared>,
    axum::Extension(client): axum::Extension<ClientAccess>,
) -> Response {
    if client.is_remote {
        return detail_err(StatusCode::FORBIDDEN, "仅本机控制台可重置远程访问令牌");
    }
    let data_dir = Path::new(&st.data_dir);
    let res = st
        .pool
        .with_write(|store| Ok(st.remote.rotate(store, data_dir)));
    match res {
        Ok(Ok(token)) => {
            let lan_ips = crate::discovery::lan_addresses();
            let port = current_port();
            let mobile_url = lan_ips
                .first()
                .map(|ip| format!("http://{ip}:{port}/api/remote/auth?token={token}"));
            Json(json!({ "ok": true, "token": token, "mobile_url": mobile_url })).into_response()
        }
        Ok(Err(msg)) => detail_err(StatusCode::INTERNAL_SERVER_ERROR, &msg),
        Err(e) => detail_err(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

#[derive(Deserialize)]
pub(crate) struct RemoteAuthQuery {
    token: Option<String>,
}

pub(crate) async fn remote_auth_redirect(
    State(st): State<Shared>,
    Query(q): Query<RemoteAuthQuery>,
) -> Response {
    let token = q.token.unwrap_or_default();
    let Some(cookie) = st.remote.accept_token(token.trim()) else {
        return detail_err(StatusCode::UNAUTHORIZED, "远程访问令牌无效或未开启远程访问");
    };
    let mut resp = Redirect::temporary("/").into_response();
    set_remote_cookie(&mut resp, &cookie);
    resp
}

#[derive(Deserialize)]
pub(crate) struct RemoteLoginBody {
    token: String,
}

pub(crate) async fn remote_login(
    State(st): State<Shared>,
    Json(body): Json<RemoteLoginBody>,
) -> Response {
    let Some(cookie) = st.remote.accept_token(body.token.trim()) else {
        return detail_err(StatusCode::UNAUTHORIZED, "远程访问令牌无效或未开启远程访问");
    };
    let mut resp = Json(json!({ "ok": true })).into_response();
    set_remote_cookie(&mut resp, &cookie);
    resp
}

pub(crate) async fn remote_logout() -> Response {
    let mut resp = Json(json!({ "ok": true })).into_response();
    clear_remote_cookie(&mut resp);
    resp
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_console_requires_transport_metadata_in_production() {
        let mut headers = HeaderMap::new();
        let ip = |s: &str| s.parse::<IpAddr>().ok();
        assert!(is_local_console(
            "127.0.0.1",
            ip("127.0.0.1"),
            false,
            &headers
        ));
        assert!(is_local_console("::1", ip("::1"), false, &headers));
        assert!(!is_local_console(
            "desktop.test",
            ip("127.0.0.1"),
            false,
            &headers
        ));
        assert!(!is_local_console("127.0.0.1", None, false, &headers));
        headers.insert("forwarded", HeaderValue::from_static("for=192.0.2.11"));
        assert!(!is_local_console(
            "localhost",
            ip("127.0.0.1"),
            false,
            &headers
        ));
    }

    #[test]
    fn remote_token_rotation_revokes_only_the_previous_credential() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("remote.db");
        let store = ls_store::Store::open(db.to_str().unwrap()).unwrap();
        store.ensure_schema().unwrap();
        let access = RemoteAccess::load(&store, dir.path());
        let (_, old) = access.set_enabled(&store, dir.path(), true).unwrap();
        let old = old.unwrap();
        let first = access.accept_token(&old).unwrap();
        assert!(access.verify_cookie_hash(&first));
        let new = access.rotate(&store, dir.path()).unwrap();
        assert!(access.accept_token(&old).is_none());
        assert!(!access.verify_cookie_hash(&first));
        assert!(access.accept_token(&new).is_some());
        let reloaded = RemoteAccess::load(&store, dir.path());
        assert!(reloaded.accept_token(&new).is_some());
        access.set_enabled(&store, dir.path(), false).unwrap();
        assert!(access.accept_token(&new).is_none());
    }
}
