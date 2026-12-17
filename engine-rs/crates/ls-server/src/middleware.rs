//! 极简统一中间件：Host 白名单 / 回环免登 + 移动端远程令牌 Cookie / 安全头 / 请求 ID / 精准审计。

use crate::remote_access::{cookie_value, is_local_console, ClientAccess, COOKIE_NAME};
use crate::state::Shared;
use crate::util::*;
use axum::extract::{ConnectInfo, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

pub(crate) async fn static_cache_policy(req: axum::extract::Request, next: Next) -> Response {
    let is_asset = req.uri().path().starts_with("/assets/");
    let mut resp = next.run(req).await;
    if resp.status().is_success() {
        let v = if is_asset {
            HeaderValue::from_static("public, max-age=31536000, immutable")
        } else {
            HeaderValue::from_static("no-cache")
        };
        resp.headers_mut().insert(header::CACHE_CONTROL, v);
    }
    resp
}

#[derive(Clone)]
pub(crate) struct RequestActor(pub String);

pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    use subtle::ConstantTimeEq;
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn provided_bearer(headers: &HeaderMap) -> Option<String> {
    if let Some(v) = headers.get("x-admin-token").and_then(|v| v.to_str().ok()) {
        if !v.trim().is_empty() {
            return Some(v.trim().to_string());
        }
    }
    if let Some(v) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(tok) = v
            .strip_prefix("Bearer ")
            .or_else(|| v.strip_prefix("bearer "))
        {
            if !tok.trim().is_empty() {
                return Some(tok.trim().to_string());
            }
        }
    }
    None
}

pub(crate) async fn guard_middleware(
    State(st): State<Shared>,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    let path = req.uri().path().to_string();
    if path == crate::mcp::ENDPOINT {
        return next.run(req).await;
    }
    let method = req.method().clone();
    let headers = req.headers().clone();
    let authority = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<axum::http::uri::Authority>().ok());
    let host = authority
        .as_ref()
        .map(|a| a.host().trim_matches(['[', ']']))
        .unwrap_or("");
    if !st
        .trusted_hosts
        .iter()
        .any(|h| h.eq_ignore_ascii_case(host))
        && !(st.testing && host == "testserver")
    {
        return detail_err(StatusCode::BAD_REQUEST, "host not allowed").into_response();
    }

    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    let is_loopback = is_local_console(host, peer, st.testing, &headers);
    let is_api = path.starts_with("/api/");
    let is_socket = path.starts_with("/ws/");
    let unsafe_m = matches!(
        method,
        axum::http::Method::POST
            | axum::http::Method::PUT
            | axum::http::Method::PATCH
            | axum::http::Method::DELETE
    );

    // 鉴权模型（极简第一性原理）：
    // 1. 本机回环 = 单主机管理员，零登录门槛；
    // 2. 非回环 = 移动端远程访问，需开启 remote.enabled 且通过 ls_remote Cookie 或 Bearer 令牌认证；
    //    认证后完整保留移动端实时查看、AI 安全助手与远程控制能力。
    let mut client = ClientAccess {
        is_remote: !is_loopback,
        authenticated: is_loopback,
    };
    if !is_loopback {
        let public_remote = matches!(
            path.as_str(),
            "/api/health/live"
                | "/api/remote/auth"
                | "/api/remote/login"
                | "/api/remote/logout"
                | "/api/remote/config"
        );
        let cookie_ok =
            cookie_value(&headers, COOKIE_NAME).is_some_and(|h| st.remote.verify_cookie_hash(&h));
        let bearer_ok =
            provided_bearer(&headers).is_some_and(|tok| st.remote.accept_token(&tok).is_some());
        client.authenticated = cookie_ok || bearer_ok;

        if (is_api || is_socket) && !public_remote {
            if !st.remote.is_enabled() && !bearer_ok {
                return detail_err(
                    StatusCode::FORBIDDEN,
                    "本机未开启远程访问，请在本机控制台开启后再使用手机连接",
                )
                .into_response();
            }
            if !client.authenticated {
                return detail_err(
                    StatusCode::UNAUTHORIZED,
                    "需要远程访问令牌，请扫描本机二维码或输入访问码",
                )
                .into_response();
            }
        }
    }

    // 跨站 CSRF 基础防线（非回环或带 Origin 写请求校验同源/可信 Origin）
    if unsafe_m && is_api {
        if let Some(origin) = headers.get(header::ORIGIN).and_then(|v| v.to_str().ok()) {
            let origin_host = crate::url::host_of(origin).unwrap_or_default();
            let same_host = !origin_host.is_empty() && origin_host.eq_ignore_ascii_case(host);
            let allowed = st
                .allowed_origins
                .iter()
                .any(|o| o.eq_ignore_ascii_case(origin));
            if !same_host && !allowed && !(st.testing && host == "testserver") {
                return detail_err(StatusCode::FORBIDDEN, "cross-origin write rejected")
                    .into_response();
            }
        }
    }

    let actor = if is_loopback {
        "host".to_string()
    } else {
        "mobile".to_string()
    };
    let req_id = headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|s| !s.is_empty() && s.len() <= 64)
        .map(String::from)
        .unwrap_or_else(uuid_like);

    req.extensions_mut().insert(client);
    req.extensions_mut().insert(RequestActor(actor.clone()));

    // Windows loopback 上，若客户端分片写入小请求头与请求体（如 Python http.client 对无体接口
    // 发送 "{}"），而无体 handler 提前回包并关闭连接，内核可能向未排空的 socket 发 TCP RST
    // （WinError 10053）；在此预先排空小请求体并重包装，避免提前 closesocket 触发连接中止。
    const SMALL_BODY_DRAIN_LIMIT: usize = 64 * 1024;
    let is_upgrade = headers.contains_key(header::UPGRADE);
    let small_content_len = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<usize>().ok())
        .is_some_and(|n| (1..=SMALL_BODY_DRAIN_LIMIT).contains(&n));
    if is_api && !is_socket && !is_upgrade && small_content_len {
        let (parts, body) = req.into_parts();
        match tokio::time::timeout(
            std::time::Duration::from_secs(10),
            axum::body::to_bytes(body, SMALL_BODY_DRAIN_LIMIT),
        )
        .await
        {
            Ok(Ok(bytes)) => {
                req = axum::extract::Request::from_parts(parts, axum::body::Body::from(bytes));
            }
            Ok(Err(_)) => {
                return detail_err(StatusCode::BAD_REQUEST, "请求体读取失败").into_response();
            }
            Err(_) => {
                return detail_err(StatusCode::REQUEST_TIMEOUT, "读取请求体超时").into_response();
            }
        }
    }

    let mut resp = next.run(req).await;
    let status_code = resp.status().as_u16() as i64;
    if let Ok(v) = HeaderValue::from_str(&req_id) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-request-id"), v);
    }
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-frame-options"),
        HeaderValue::from_static("SAMEORIGIN"),
    );
    resp.headers_mut().insert(
        header::HeaderName::from_static("referrer-policy"),
        HeaderValue::from_static("same-origin"),
    );

    // 写操作审计落库（修复原 extract_target 对 /events/:id/status 恒为 NULL 的 Bug）
    if unsafe_m && is_api {
        let action = format!("{method} {path}");
        let target = extract_target(&path);
        let _ = st.pool.with_write(|store| {
            let _ = store.audit_add(
                &iso_now(),
                &req_id,
                &actor,
                &action,
                target.as_deref(),
                status_code,
            );
            Ok(())
        });
    }
    resp
}

/// 从任意动作路径中精准提取首个数字资源 ID（如 /api/events/42/status -> Some("42")）。
pub(crate) fn extract_target(path: &str) -> Option<String> {
    path.split('/')
        .find(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit()))
        .map(String::from)
}

#[cfg(test)]
mod tests {
    use crate::build_router;
    use crate::tests::helpers::{seed_schema, test_state_cfg_dir};
    use std::net::SocketAddr;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_test_server(dir: &std::path::Path) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let db = dir.join("test.db");
        seed_schema(&db);
        let st = test_state_cfg_dir(db.to_str().unwrap(), "", false, dir.to_str().unwrap());
        let app = build_router(st);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await;
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn split_write_small_body_on_bodyless_delete_does_not_reset_connection() {
        let tmp = tempfile::tempdir().unwrap();
        let (addr, server_task) = spawn_test_server(tmp.path()).await;

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let head = format!(
            "DELETE /api/rules/999999 HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n",
            addr.port()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        // 复现 CPython http.client 在 headers 与 body 之间的短暂发送间隔。
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        stream.write_all(b"{}").await.unwrap();
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream
            .read_to_end(&mut raw)
            .await
            .expect("排空小请求体后不应触发 TCP RST / ConnectionAborted");
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("HTTP/1.1 404 "),
            "预期返回 404 响应，实际: {text}"
        );

        server_task.abort();
    }

    #[tokio::test]
    async fn drained_small_json_body_still_reaches_downstream_handler() {
        let tmp = tempfile::tempdir().unwrap();
        let source_dir = tmp.path().join("cam_src");
        std::fs::create_dir_all(&source_dir).unwrap();
        let (addr, server_task) = spawn_test_server(tmp.path()).await;

        let body = serde_json::json!({
            "name": "drain-forward-check",
            "type": "folder",
            "source": source_dir.to_str().unwrap(),
            "autostart": false,
        })
        .to_string();

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "POST /api/cameras HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            addr.port(),
            body.len(),
            body
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).await.unwrap();
        let text = String::from_utf8_lossy(&raw);
        assert!(
            text.starts_with("HTTP/1.1 200 ") || text.starts_with("HTTP/1.1 201 "),
            "预期创建成功响应，实际: {text}"
        );
        assert!(
            text.contains("drain-forward-check"),
            "预期响应包含透传的相机名，实际: {text}"
        );

        server_task.abort();
    }
}
