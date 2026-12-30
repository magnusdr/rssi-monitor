//! Export folders containing the HTML report, a SQLite snapshot and an
//! LLM-oriented README, plus a small index page for viewing saved dumps.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusqlite::Connection;

use crate::store;
use crate::util::utc_now_ms;

const README_TEMPLATE: &str = include_str!("../../../assets/dump/README.md");
const DUMP_PREFIX: &str = "netquality-dump-";

struct DumpStats {
    sessions: i64,
    epochs: i64,
    probes: i64,
    links: i64,
    events: i64,
    from_ms: Option<i64>,
    to_ms: Option<i64>,
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn utc_parts(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    let secs = ms.div_euclid(1_000);
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    (
        y,
        m,
        d,
        (sod / 3_600) as u32,
        ((sod % 3_600) / 60) as u32,
        (sod % 60) as u32,
    )
}

fn folder_stamp(ms: i64) -> String {
    let (y, mo, d, h, mi, s) = utc_parts(ms);
    format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}")
}

fn iso_utc(ms: i64) -> String {
    let (y, mo, d, h, mi, s) = utc_parts(ms);
    format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}:{s:02} UTC")
}

fn unique_dump_dir(root: &Path, now_ms: i64) -> PathBuf {
    let base = format!("{DUMP_PREFIX}{}", folder_stamp(now_ms));
    let first = root.join(&base);
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let p = root.join(format!("{base}-{n}"));
        if !p.exists() {
            return p;
        }
    }
    root.join(format!("{base}-{}", now_ms % 100_000))
}

fn read_stats(db_path: &Path) -> Result<DumpStats> {
    let conn = Connection::open(db_path).context("open backup for stats")?;
    let count = |table: &str| -> Result<i64> {
        conn.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .with_context(|| format!("count {table}"))
    };
    let from_ms: Option<i64> = conn.query_row("SELECT MIN(ts_utc_ms) FROM probe_sample", [], |r| r.get(0))?;
    let to_ms: Option<i64> = conn.query_row("SELECT MAX(ts_utc_ms) FROM probe_sample", [], |r| r.get(0))?;
    Ok(DumpStats {
        sessions: count("session")?,
        epochs: count("route_epoch")?,
        probes: count("probe_sample")?,
        links: count("link_sample")?,
        events: count("monitor_event")?,
        from_ms,
        to_ms,
    })
}

fn render_readme(stats: &DumpStats, exported_ms: i64, app_version: &str) -> String {
    let from = stats.from_ms.map(iso_utc).unwrap_or_else(|| "n/a".into());
    let to = stats.to_ms.map(iso_utc).unwrap_or_else(|| "n/a".into());
    README_TEMPLATE
        .replace("{{EXPORTED_AT_UTC}}", &iso_utc(exported_ms))
        .replace("{{APP_VERSION}}", app_version)
        .replace("{{SCHEMA_VERSION}}", &store::SCHEMA_VERSION.to_string())
        .replace("{{SESSION_ROWS}}", &stats.sessions.to_string())
        .replace("{{EPOCH_ROWS}}", &stats.epochs.to_string())
        .replace("{{PROBE_ROWS}}", &stats.probes.to_string())
        .replace("{{LINK_ROWS}}", &stats.links.to_string())
        .replace("{{EVENT_ROWS}}", &stats.events.to_string())
        .replace("{{DATA_FROM_UTC}}", &from)
        .replace("{{DATA_TO_UTC}}", &to)
}

/// Export a dump folder. Returns the final dump directory path.
pub fn export_dump(
    dump_root: &Path,
    db_path: &Path,
    report_html: &[u8],
    app_version: &str,
) -> Result<PathBuf> {
    fs::create_dir_all(dump_root)
        .with_context(|| format!("create {}", dump_root.display()))?;
    let now_ms = utc_now_ms();
    let final_dir = unique_dump_dir(dump_root, now_ms);
    let name = final_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("netquality-dump");
    let tmp_dir = dump_root.join(format!(".{name}.tmp-{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(&tmp_dir).with_context(|| format!("create {}", tmp_dir.display()))?;

    let result = (|| -> Result<()> {
        fs::write(tmp_dir.join("report.html"), report_html).context("write report.html")?;
        let db_dest = tmp_dir.join("netquality.sqlite");
        store::backup_database(db_path, &db_dest).context("backup database")?;
        for suffix in ["-wal", "-shm"] {
            let _ = fs::remove_file(tmp_dir.join(format!("netquality.sqlite{suffix}")));
        }
        let stats = read_stats(&db_dest).context("read dump stats")?;
        fs::write(
            tmp_dir.join("README.md"),
            render_readme(&stats, now_ms, app_version),
        )
        .context("write README.md")?;
        fs::rename(&tmp_dir, &final_dir).context("finalize dump folder")?;
        Ok(())
    })();

    if let Err(e) = result {
        let _ = fs::remove_dir_all(&tmp_dir);
        return Err(e);
    }
    // Keep the overview page ready even if the user never opens it via the menu.
    let _ = write_index(dump_root);
    Ok(final_dir)
}

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

fn render_index(dump_root: &Path, dumps: &[String]) -> String {
    let mut cards = String::new();
    for name in dumps {
        let label = name.strip_prefix(DUMP_PREFIX).unwrap_or(name);
        let esc = html_escape(name);
        cards.push_str(&format!(
            "<div class=\"dump\"><div class=\"name\">{}</div>\
             <div class=\"links\">\
             <a class=\"btn primary\" href=\"{esc}/report.html\" target=\"_blank\" rel=\"noopener\">Open HTML report</a>\
             <a class=\"btn\" href=\"{esc}/README.md\" target=\"_blank\" rel=\"noopener\">README.md</a>\
             <a class=\"btn\" href=\"{esc}/netquality.sqlite\">netquality.sqlite</a>\
             </div><div class=\"path\">{}</div></div>",
            html_escape(label),
            html_escape(&format!("{}\\{}", dump_root.display(), name)),
        ));
    }
    if cards.is_empty() {
        cards.push_str(
            "<div class=\"empty\">No dumps yet. Use <b>Export Dump...</b> in the tray menu to create one.</div>",
        );
    }
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>Net Quality dumps</title><style>\
         :root{{color-scheme:dark}}*{{box-sizing:border-box}}\
         body{{margin:0;background:#0b1018;color:#e6edf7;font:14px/1.45 'Segoe UI',system-ui,sans-serif}}\
         header{{padding:26px 32px 18px;border-bottom:1px solid #243247;background:linear-gradient(180deg,#101a29,#0b1018)}}\
         h1{{margin:0 0 4px;font-size:24px}}p{{margin:0;color:#8da0bb}}\
         main{{max-width:1000px;margin:0 auto;padding:22px 24px 40px}}\
         .dump{{background:#121a26;border:1px solid #243247;border-radius:12px;padding:16px 18px;margin-bottom:12px}}\
         .name{{font-size:16px;font-weight:650;margin-bottom:10px}}\
         .links{{display:flex;flex-wrap:wrap;gap:8px}}.btn{{display:inline-block;text-decoration:none;color:#cfe0f7;background:#17263a;border:1px solid #2f4665;border-radius:8px;padding:7px 11px;font-size:12px;font-weight:600}}\
         .btn:hover{{background:#1f3350;border-color:#41628c}}.btn.primary{{background:#123c31;border-color:#1f5a49;color:#b6f3dc}}\
         .path{{margin-top:9px;color:#61738d;font-size:11px;word-break:break-all}}.empty{{color:#8da0bb;padding:24px 0}}\
         </style></head><body><header><h1>Net Quality dumps</h1>\
         <p>Each folder contains report.html, netquality.sqlite and README.md. Open two reports in separate tabs to compare.</p>\
         </header><main>{cards}</main></body></html>"
    )
}

/// Write/refresh the local dump overview page and return its path.
pub fn write_index(dump_root: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dump_root)
        .with_context(|| format!("create {}", dump_root.display()))?;
    let mut dumps: Vec<String> = Vec::new();
    if let Ok(rd) = fs::read_dir(dump_root) {
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            if name.starts_with(DUMP_PREFIX) {
                dumps.push(name.to_string());
            }
        }
    }
    dumps.sort_by(|a, b| b.cmp(a));
    let html = render_index(dump_root, &dumps);
    let path = dump_root.join("dumps.html");
    let tmp = dump_root.join(format!(".dumps.html.{}.tmp", std::process::id()));
    fs::write(&tmp, html).context("write dumps.html temp file")?;
    match fs::rename(&tmp, &path) {
        Ok(()) => Ok(path),
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e).with_context(|| format!("replace {}", path.display()))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_formatting_is_correct() {
        // 2026-12-30 14:05:09 UTC
        let ms = 1_798_639_509_000;
        assert_eq!(folder_stamp(ms), "20261230-140509");
        assert_eq!(iso_utc(ms), "2026-12-30 14:05:09 UTC");
        assert_eq!(utc_parts(0), (1970, 1, 1, 0, 0, 0));
    }

    #[test]
    fn export_creates_folder_with_report_db_and_readme() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "nq-dump-test-{}-{stamp}",
            std::process::id()
        ));
        let state = root.join("state");
        let dump_root = root.join("dumps");
        let db_path = state.join("netquality.db");
        let (conn, sid, _) = store::init_database(&db_path, "test", "cfg").unwrap();
        conn.execute(
            "INSERT INTO route_epoch(id, session_id, started_utc_ms, target_role, target_label, target_addr, if_index, if_alias, if_type)
             VALUES (1, ?1, ?2, 1, 'WAN', '1.1.1.1', 1, 'Test', 71)",
            rusqlite::params![sid, utc_now_ms()],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO probe_sample(target_role, route_epoch_id, ts_utc_ms, seq, outcome, rtt_us)
             VALUES (1, 1, ?1, 0, 0, 12000)",
            rusqlite::params![utc_now_ms()],
        )
        .unwrap();
        drop(conn);

        let out = export_dump(&dump_root, &db_path, b"<html>test</html>", "test-version").unwrap();
        assert!(out.join("report.html").exists());
        assert!(out.join("netquality.sqlite").exists());
        assert!(out.join("README.md").exists());
        let readme = std::fs::read_to_string(out.join("README.md")).unwrap();
        assert!(readme.contains("test-version"));
        assert!(!readme.contains("{{"));
        assert!(!out.join("netquality.sqlite-wal").exists());
        let conn = Connection::open(out.join("netquality.sqlite")).unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM probe_sample", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        drop(conn);
        let index = write_index(&dump_root).unwrap();
        assert!(std::fs::read_to_string(index)
            .unwrap()
            .contains("report.html"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
