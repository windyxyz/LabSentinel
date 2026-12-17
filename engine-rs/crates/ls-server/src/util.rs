// 2026-11-12 batch A split (util). No self-glob here.
use crate::state::Shared;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use serde_json::json;

pub(crate) fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn copy_sha256(
    mut input: impl std::io::Read,
    output: &mut impl std::io::Write,
) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    let mut hash = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        output.write_all(&buffer[..n])?;
        hash.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

/// 本地 ISO 秒时间戳（统一走 `ls_core::time` 本地时区，与 Python datetime.now() 同口径）
pub(crate) fn iso_now() -> String {
    ls_core::time::local_now_iso()
}

/// 本地 ISO 日期（days 天前）
pub(crate) fn iso_days_ago(days: i64) -> String {
    ls_core::time::local_days_ago_date(days)
}

pub(crate) fn rooted_file(
    base: &std::path::Path,
    path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    let base = base.canonicalize().ok()?;
    let path = base.join(path).canonicalize().ok()?;
    (path.starts_with(base) && path.is_file()).then_some(path)
}

/// 拒绝 UNC / 网络共享及设备命名空间路径（含 `\\server\...`、`//server/...`、`\\?\UNC\...`、`\\.\...`），
/// 但放行 Windows 本地 verbatim 盘符路径 `\\?\C:\...`。
pub(crate) fn is_unc_path(raw: &str) -> bool {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        let is_local_drive = b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/');
        return !is_local_drive;
    }
    trimmed.starts_with("\\\\") || trimmed.starts_with("//")
}

/// 剥离 Windows `canonicalize()` 产生的本地 `\\?\` 前缀（绝不剥离 `\\?\UNC\...`），
/// 避免持久化路径再次提交时被 UNC 拦截规则误杀。
pub(crate) fn strip_windows_verbatim(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    if let Some(rest) = s.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 3
            && b[0].is_ascii_alphabetic()
            && b[1] == b':'
            && matches!(b[2], b'\\' | b'/')
        {
            return rest.to_string();
        }
    }
    s.into_owned()
}

/// Send the checked file without a full-image buffer or a second open for MIME sniffing.
pub(crate) async fn stream_image(
    path: &std::path::Path,
    private_cache: bool,
) -> std::io::Result<Response> {
    use axum::http::header::{self, HeaderValue};
    use std::io::SeekFrom;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    use tokio_util::io::ReaderStream;

    let mut file = tokio::fs::File::open(path).await?;
    let metadata = file.metadata().await?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::NotFound.into());
    }
    let size = metadata.len();
    let mut magic = [0_u8; 16];
    let prefix = size.min(magic.len() as u64) as usize;
    file.read_exact(&mut magic[..prefix]).await?;
    file.seek(SeekFrom::Start(0)).await?;
    let content_type = match image::guess_format(&magic[..prefix]) {
        Ok(image::ImageFormat::Png) => "image/png",
        Ok(image::ImageFormat::WebP) => "image/webp",
        Ok(image::ImageFormat::Bmp) => "image/bmp",
        Ok(image::ImageFormat::Tiff) => "image/tiff",
        _ => "image/jpeg",
    };
    let body =
        axum::body::Body::from_stream(ReaderStream::with_capacity(file.take(size), 64 * 1024));
    let mut response = ([(header::CONTENT_TYPE, content_type)], body).into_response();
    let headers = response.headers_mut();
    headers.insert(header::CONTENT_LENGTH, HeaderValue::from(size));
    if private_cache {
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("private, max-age=3600"),
        );
    }
    Ok(response)
}

/// secrets.token_urlsafe(32) 等价：32 系统熵字节 → base64url（无 padding）
pub(crate) fn random_token() -> String {
    let mut buf = [0u8; 32];
    getrandom::getrandom(&mut buf).expect("system entropy");
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    // 6-bit 打包：43 字符承载 258 bit >= 256 bit
    let mut out = String::with_capacity(43);
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for &b in buf.iter() {
        acc = (acc << 8) | b as u32;
        bits += 8;
        while bits >= 6 {
            bits -= 6;
            out.push(ALPHABET[((acc >> bits) & 0x3f) as usize] as char);
        }
    }
    out
}

pub(crate) fn uuid_like() -> String {
    let mut seed = [0u8; 16];
    let _ = getrandom::getrandom(&mut seed);
    format!("{:032x}", u128::from_le_bytes(seed))
}

// ---- handlers ----

pub(crate) fn with_store<F, R>(st: &Shared, f: F) -> Response
where
    F: FnOnce(&ls_store::Store) -> rusqlite::Result<R>,
    R: IntoResponse,
{
    match st.pool.with_write(f) {
        Ok(v) => v.into_response(),
        Err(_) => server_err(),
    }
}

pub(crate) fn with_read_store<F, R>(st: &Shared, f: F) -> Response
where
    F: FnOnce(&ls_store::Store) -> rusqlite::Result<R>,
    R: IntoResponse,
{
    match st.pool.with_read(f) {
        Ok(v) => v.into_response(),
        Err(error) => read_store_err(error),
    }
}

pub(crate) fn read_store_err(error: rusqlite::Error) -> Response {
    if ls_store::pool::is_read_pool_busy(&error) {
        return read_pool_busy_response();
    }
    server_err()
}

pub(crate) fn read_pool_busy_response() -> Response {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        [(axum::http::header::RETRY_AFTER, "1")],
        Json(json!({"detail": "数据库读取繁忙，请稍后重试", "code": "read_pool_busy"})),
    )
        .into_response()
}

pub(crate) fn csv_escape(s: &str) -> String {
    let safe = if matches!(
        s.as_bytes().first(),
        Some(b'=' | b'+' | b'-' | b'@' | b'\t' | b'\r')
    ) {
        format!("'{s}")
    } else {
        s.to_string()
    };
    if safe.contains(',') || safe.contains('"') || safe.contains('\n') || safe.contains('\r') {
        format!("\"{}\"", safe.replace('"', "\"\""))
    } else {
        safe
    }
}

/// Python `_RTSP_CRED` 同款：rtsp://user:pass@ → rtsp://user:***:***@
pub(crate) fn mask_rtsp_creds(source: &str) -> String {
    // 简单可靠的做法：找到 "://" 后第一个 @，把其中的 "pass:" 部分掩掉
    let Some(idx) = source.find("://") else {
        return source.to_string();
    };
    let (scheme, rest) = source.split_at(idx + 3);
    match rest.find('@') {
        Some(at) if !rest[..at].is_empty() => {
            let cred = &rest[..at];
            let masked = match cred.split_once(':') {
                Some((user, _)) => format!("{user}:***:***@"),
                None => "***:***@".to_string(),
            };
            format!("{scheme}{masked}{}", &rest[at + 1..])
        }
        _ => source.to_string(),
    }
}

/// 统一 4xx/5xx JSON 错误体（`{"detail": msg}`）——2026-11-12 深审：手写
/// `detail_err(StatusCode::X, "...").into_response()` 样板在
/// 全文件出现约 70 次（纯字面量形态），收敛到此 helper（带 code 的复合错误体
/// 与动态 msg 保留原写法）。
pub(crate) fn detail_err(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({"detail": msg}))).into_response()
}

pub(crate) fn server_err() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"detail": "服务器内部错误", "code": "internal_error"})),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn unc_path_guard_allows_local_verbatim_and_rejects_network_shares() {
        assert!(is_unc_path(r"\\evil\share\m.onnx"));
        assert!(is_unc_path("//evil/share/m.onnx"));
        assert!(is_unc_path(r"\\?\UNC\evil\share\m.onnx"));
        assert!(is_unc_path(r"\\.\pipe\demo"));
        assert!(!is_unc_path(r"\\?\D:\models\yolo11n.onnx"));
        assert!(!is_unc_path(r"D:\models\yolo11n.onnx"));
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\D:\models\yolo11n.onnx")),
            r"D:\models\yolo11n.onnx"
        );
        assert_eq!(
            strip_windows_verbatim(Path::new(r"\\?\UNC\evil\share\m.onnx")),
            r"\\?\UNC\evil\share\m.onnx"
        );
    }
}
