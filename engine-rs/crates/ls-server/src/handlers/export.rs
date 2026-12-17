//! CSV 导出（已移除手写 330 行裸 PDF 生成器，月报 PDF 走前端打印版或 Markdown 导出；全字段经 csv_escape 防公式注入）。

use crate::state::Shared;
use crate::util::*;
use axum::extract::{Query, State};
use axum::http::header;
use axum::response::{IntoResponse, Response};

pub(crate) async fn export_events_csv(
    State(st): State<Shared>,
    Query(query): Query<super::events::EventsQuery>,
) -> Response {
    let today = ls_core::time::local_today_iso();
    let mut filter = query.filter(&today);
    let rolling_dates = query
        .days
        .map(|days| ls_store::DailyWindow::recent(days).dates());
    if filter.start_ts.is_none() && filter.end_ts.is_none() {
        if let Some((start, end)) = &rolling_dates {
            filter.start_ts = Some(start);
            filter.end_ts = Some(end);
        }
    }
    with_read_store(&st, |s| {
        let rows = s.events_query(&ls_store::EventsFilter {
            limit: 10_000,
            offset: 0,
            ..filter
        })?;
        let mut out = String::from("id,ts,camera_id,type,level,track_id,status,detail\n");
        for e in &rows {
            out.push_str(&format!(
                "{},{},{},{},{},{},{},{}\n",
                e.id,
                csv_escape(&e.ts),
                e.camera_id,
                csv_escape(&e.type_),
                e.level,
                e.track_id,
                csv_escape(&e.status),
                csv_escape(&e.detail)
            ));
        }
        Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], out).into_response())
    })
}

pub(crate) async fn export_stats_csv(
    State(st): State<Shared>,
    Query(query): Query<super::stats::DailyStatsQuery>,
) -> Response {
    let window = match query.window(30) {
        Ok(window) => window,
        Err(message) => return detail_err(axum::http::StatusCode::BAD_REQUEST, message),
    };
    with_read_store(&st, |s| {
        let rows = query.rows(s, window)?;
        let mut out = String::from("date,total,l1,l2,l3\n");
        for (d, row) in rows {
            let g = |k: &str| row.get(k).copied().unwrap_or(0);
            out.push_str(&format!(
                "{},{},{},{},{}\n",
                csv_escape(&d),
                g("total"),
                g("l1"),
                g("l2"),
                g("l3")
            ));
        }
        Ok(([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], out).into_response())
    })
}
