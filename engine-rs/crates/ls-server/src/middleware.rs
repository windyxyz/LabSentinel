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
