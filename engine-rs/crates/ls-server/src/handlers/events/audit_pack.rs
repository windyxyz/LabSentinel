use std::collections::HashSet;
use std::fs::File;
use std::io::{Error, ErrorKind, Read};
use std::path::Path;

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::Response;
use serde_json::json;
use zip::write::SimpleFileOptions;

use super::{event_json, EventsQuery};
use crate::state::Shared;
use crate::util::{copy_sha256, csv_escape, detail_err, rooted_file, server_err};

const MAX_EVENTS: i64 = 2_000;
const MAX_BYTES: u64 = 256 * 1024 * 1024;
const SIZE_ERROR: &str = "audit pack size limit";

pub(crate) async fn export(State(st): State<Shared>, Query(query): Query<EventsQuery>) -> Response {
    let result = tokio::task::spawn_blocking(move || build(&st, &query)).await;
    match result {
        Ok(Ok(archive)) => archive
            .into_download("labsentinel-audit.zip")
            .unwrap_or_else(|error| crate::storage::archive_write_error(&error)),
        Ok(Err(error)) if error.to_string() == SIZE_ERROR => detail_err(
            StatusCode::PAYLOAD_TOO_LARGE,
            "审计包超过 2000 条，请缩小筛选范围",
        ),
        Ok(Err(error)) => crate::storage::archive_write_error(error.as_ref()),
        Err(_) => server_err(),
    }
}

type BuildResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn build(st: &Shared, query: &EventsQuery) -> BuildResult<crate::storage::StagedArchive> {
    let today = ls_core::time::local_today_iso();
    let rows = st.pool.with_read(|store| {
        store.events_query(&ls_store::EventsFilter {
            limit: MAX_EVENTS + 1,
            offset: 0,
            ..query.filter(&today)
        })
    })?;
    if rows.len() > MAX_EVENTS as usize {
        return Err(limit());
    }
    let mut archive = Archive {
        zip: zip::ZipWriter::new(std::io::BufWriter::new(crate::storage::StagedArchive::new(
            st, MAX_BYTES,
        )?)),
        manifest: String::new(),
    };
    let root = Path::new(&st.data_dir);
    let mut entries = Vec::with_capacity(rows.len());
    let mut archived_settings = HashSet::new();
    let mut csv = String::from("\u{feff}id,time,camera,type,level,status,detail\r\n");
    let mut html = String::from("<!doctype html><html lang=\"zh-CN\"><meta charset=\"utf-8\"><title>LabSentinel 审计包</title><h1>事件审计</h1><p><a href=\"events.csv\">CSV</a> · <a href=\"events.json\">JSON</a> · <a href=\"manifest.sha256\">SHA-256</a></p><table><thead><tr><th>事件</th><th>时间</th><th>机位</th><th>类型</th><th>内容</th><th>证据</th></tr></thead><tbody>");
    for event in rows {
        // Keep neither the database lease nor unbounded batches of provenance
        // snapshots while copying and hashing large evidence files.
        let (recording, provenance) = st.pool.with_read(|store| {
            Ok((
                store.event_recording(event.id)?,
                store.event_provenance(event.id)?,
            ))
        })?;
        // 只归档本应用留存的媒介。文件夹的用户原始文件留在原处。
        let mut media = json!({});
        let mut links = String::new();
        for (kind, stored, label) in [
            ("snapshot", event.snapshot.as_deref(), "截图"),
            ("video", event.video.as_deref(), "录像"),
        ] {
            let Some(stored) = stored else {
                media[kind] = json!({"state":"none"});
                continue;
            };
            let Some(path) = rooted_file(root, Path::new(stored)) else {
                media[kind] = json!({"state":"unavailable"});
                continue;
            };
            let extension = match (
                kind,
                path.extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase)
                    .as_deref(),
            ) {
                ("video", _) => "mp4",
                (_, Some("webp")) => "webp",
                (_, Some("png")) => "png",
                (_, Some("jpg" | "jpeg")) => "jpg",
                _ => "bin",
            };
            let name = format!("media/{}/{kind}.{extension}", event.id);
            let file = match File::open(path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    media[kind] = json!({"state":"unavailable"});
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let hash = archive.add(&name, file)?;
            let expected = (kind == "snapshot")
                .then_some(event.snapshot_sha256.as_deref())
                .flatten();
            let integrity = compare_hash(expected, &hash);
            media[kind] =
                json!({"state":"included","path":name,"sha256":hash,"integrity":integrity});
            if let Some(expected) = expected {
                media[kind]["recorded_sha256"] = json!(expected);
            }
            use std::fmt::Write as _;
            let _ = write!(links, "<a href=\"{name}\">{label}</a> ");
            if integrity == "mismatch" {
                links.push_str("（与存证校验值不符） ");
            }
        }
        let mut entry = event_json(&event);
        entry["media"] = media;
        entry["recording"] = json!(recording);
        entry["provenance_hash"] = json!(null);
        if let Some((recorded, settings)) = provenance {
            let sha = crate::util::sha256_hex(settings.as_bytes());
            let name = format!("provenance/{sha}.json");
            if archived_settings.insert(sha.clone()) {
                archive.add(&name, settings.as_bytes())?;
            }
            let integrity = compare_hash(Some(&recorded), &sha);
            entry["provenance_hash"] = json!(recorded);
            entry["provenance"] = json!({
                "path": name, "sha256": sha, "recorded_sha256": recorded, "integrity": integrity,
            });
            use std::fmt::Write as _;
            let _ = write!(links, "<a href=\"{name}\">规则与模型记录</a> ");
            if integrity == "mismatch" {
                links.push_str("（与存证校验值不符） ");
            }
        }
        entries.push(entry);
        use std::fmt::Write as _;
        let _ = writeln!(
            csv,
            "{},{},{},{},{},{},{}\r",
            event.id,
            cell(&event.ts),
            event.camera_id,
            cell(&event.type_),
            event.level,
            cell(&event.status),
            cell(&event.detail)
        );
        let _ = write!(
            html,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{links}</td></tr>",
            event.id,
            escape(&event.ts),
            event.camera_id,
            escape(&ls_dispatch::type_text(&event.type_)),
            escape(&event.detail)
        );
    }
    html.push_str("</tbody></table></html>");
    archive.add("index.html", html.as_bytes())?;
    archive.add("events.csv", csv.as_bytes())?;
    archive.add(
        "events.json",
        serde_json::to_vec(&json!({"events":entries,"exported_at":crate::util::iso_now()}))?
            .as_slice(),
    )?;
    let manifest = std::mem::take(&mut archive.manifest);
    archive.add("manifest.sha256", manifest.as_bytes())?;
    Ok(archive
        .zip
        .finish()?
        .into_inner()
        .map_err(|error| error.into_error())?)
}

struct Archive {
    zip: zip::ZipWriter<std::io::BufWriter<crate::storage::StagedArchive>>,
    manifest: String,
}

impl Archive {
    fn add(&mut self, name: &str, reader: impl Read) -> BuildResult<String> {
        self.zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
        )?;
        let hash = copy_sha256(reader, &mut self.zip)?;
        use std::fmt::Write as _;
        let _ = writeln!(self.manifest, "{hash}  {name}");
        Ok(hash)
    }
}

fn limit() -> Box<dyn std::error::Error + Send + Sync> {
    Error::other(SIZE_ERROR).into()
}

fn compare_hash(recorded: Option<&str>, archived: &str) -> &'static str {
    match recorded {
        None => "unrecorded",
        Some(expected) if expected.eq_ignore_ascii_case(archived) => "verified",
        Some(_) => "mismatch",
    }
}

fn escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn cell(value: &str) -> String {
    if value.starts_with(['\t', '\r', '\n']) || value.trim_start().starts_with(['=', '+', '-', '@'])
    {
        csv_escape(&format!("'{value}"))
    } else {
        csv_escape(value)
    }
}
