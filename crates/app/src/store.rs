//! SQLite persistence: one writer thread, read-only report queries.
#![allow(clippy::items_after_test_module)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};

use netquality_core::model::{
    LinkSample, LinkSource, MonitorEvent, Outcome, ProbeSample, RouteEpochRow, TargetRole,
};
use netquality_core::rollup::{LinkRollup, SmallHist, TargetRollup};
use netquality_core::score::TargetMetrics;
use netquality_core::stats::DurationHist;

use crate::util::utc_now_ms;

pub const SCHEMA_VERSION: i32 = 2;

#[derive(Clone, Debug, Default)]
pub struct StoreBatch {
    pub epochs: Vec<RouteEpochRow>,
    pub verified_epochs: Vec<i64>,
    pub probes: Vec<ProbeSample>,
    pub links: Vec<LinkSample>,
    pub target_rollups: Vec<TargetRollup>,
    pub link_rollups: Vec<LinkRollup>,
    pub events: Vec<MonitorEvent>,
}

impl StoreBatch {
    pub fn is_empty(&self) -> bool {
        self.epochs.is_empty()
            && self.verified_epochs.is_empty()
            && self.probes.is_empty()
            && self.links.is_empty()
            && self.target_rollups.is_empty()
            && self.link_rollups.is_empty()
            && self.events.is_empty()
    }
}

pub enum StoreMsg {
    Batch(StoreBatch),
    #[allow(dead_code)]
    EndSession,
    /// Delete all telemetry/history, create a fresh session, and reply with its id.
    Clear {
        app_version: String,
        config_hash: String,
        reply: std::sync::mpsc::Sender<Result<i64, String>>,
    },
    Shutdown,
}

const SQL_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS session (
  id             INTEGER PRIMARY KEY,
  started_utc_ms INTEGER NOT NULL,
  ended_utc_ms   INTEGER,
  app_version    TEXT NOT NULL,
  config_hash    TEXT NOT NULL
) STRICT;

CREATE TABLE IF NOT EXISTS route_epoch (
  id             INTEGER PRIMARY KEY,
  session_id     INTEGER NOT NULL REFERENCES session(id),
  started_utc_ms INTEGER NOT NULL,
  ended_utc_ms   INTEGER,
  target_role    INTEGER NOT NULL,
  target_label   TEXT NOT NULL,
  target_addr    TEXT NOT NULL,
  next_hop       TEXT,
  src_addr       TEXT,
  if_index       INTEGER NOT NULL,
  if_alias       TEXT NOT NULL,
  if_type        INTEGER NOT NULL,
  verified       INTEGER NOT NULL DEFAULT 0,
  end_reason     TEXT
) STRICT;

CREATE TABLE IF NOT EXISTS probe_sample (
  id             INTEGER PRIMARY KEY,
  target_role    INTEGER NOT NULL,
  route_epoch_id INTEGER NOT NULL REFERENCES route_epoch(id),
  ts_utc_ms      INTEGER NOT NULL,
  seq            INTEGER NOT NULL,
  outcome        INTEGER NOT NULL,
  rtt_us         INTEGER,
  UNIQUE (route_epoch_id, target_role, seq)
) STRICT;
CREATE INDEX IF NOT EXISTS idx_probe_role_ts ON probe_sample(target_role, ts_utc_ms);

CREATE TABLE IF NOT EXISTS link_sample (
  id               INTEGER PRIMARY KEY,
  ts_utc_ms        INTEGER NOT NULL,
  source           INTEGER NOT NULL,
  if_guid          TEXT,
  connected        INTEGER NOT NULL,
  ssid             TEXT,
  bssid            TEXT,
  band             TEXT,
  channel          INTEGER,
  width_mhz        INTEGER,
  phy_type         TEXT,
  rssi_dbm         INTEGER,
  quality_pct      INTEGER,
  snr_db           REAL,
  noise_dbm        REAL,
  tx_rate_kbps     INTEGER,
  rx_rate_kbps     INTEGER,
  retry_delta      INTEGER,
  tx_frames_delta  INTEGER,
  channel_busy_pct REAL,
  source_mask      INTEGER NOT NULL,
  underlay_wifi    INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX IF NOT EXISTS idx_link_ts ON link_sample(ts_utc_ms);

CREATE TABLE IF NOT EXISTS monitor_event (
  id        INTEGER PRIMARY KEY,
  ts_utc_ms INTEGER NOT NULL,
  kind      TEXT NOT NULL,
  detail    TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS idx_event_ts ON monitor_event(ts_utc_ms);

CREATE TABLE IF NOT EXISTS rollup_10s (
  bucket_utc_ms  INTEGER NOT NULL,
  target_role    INTEGER NOT NULL,
  route_epoch_id INTEGER NOT NULL REFERENCES route_epoch(id),
  interval_ms    INTEGER NOT NULL,
  replies        INTEGER NOT NULL,
  lost           INTEGER NOT NULL,
  gaps           INTEGER NOT NULL,
  longest_burst  INTEGER NOT NULL,
  prefix_burst   INTEGER NOT NULL,
  suffix_burst   INTEGER NOT NULL,
  rtt_hist       BLOB NOT NULL,
  jitter_hist    BLOB NOT NULL,
  rfc3550_jitter_us INTEGER,
  PRIMARY KEY (bucket_utc_ms, target_role, route_epoch_id)
) WITHOUT ROWID, STRICT;

CREATE TABLE IF NOT EXISTS link_rollup_10s (
  bucket_utc_ms    INTEGER PRIMARY KEY,
  underlay_wifi    INTEGER NOT NULL,
  samples          INTEGER NOT NULL,
  connected        INTEGER NOT NULL,
  rssi_hist        BLOB,
  snr_hist         BLOB,
  busy_hist        BLOB,
  retry_delta      INTEGER NOT NULL DEFAULT 0,
  tx_frames_delta  INTEGER NOT NULL DEFAULT 0,
  disconnect_count INTEGER NOT NULL DEFAULT 0,
  roam_count       INTEGER NOT NULL DEFAULT 0,
  tx_rate_avg_kbps INTEGER,
  rx_rate_avg_kbps INTEGER
) STRICT;
"#;

fn configure(conn: &Connection) -> Result<()> {
    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .context("set WAL")?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(anyhow!("SQLite refused WAL mode (got {mode})"));
    }
    conn.execute_batch(
        "PRAGMA synchronous=NORMAL;
         PRAGMA foreign_keys=ON;
         PRAGMA busy_timeout=2000;
         PRAGMA cache_size=-2048;
         PRAGMA temp_store=MEMORY;
         PRAGMA mmap_size=0;
         PRAGMA wal_autocheckpoint=1000;
         PRAGMA journal_size_limit=16777216;",
    )?;
    Ok(())
}

fn quick_check(conn: &Connection) -> Result<()> {
    let result: String = conn
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .context("quick_check")?;
    if result.eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        Err(anyhow!("quick_check failed: {result}"))
    }
}

fn open_fresh(path: &Path, app_version: &str, config_hash: &str) -> Result<(Connection, i64)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("create state dir")?;
    }
    let conn = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    configure(&conn)?;
    quick_check(&conn)?;
    let existed: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='session')",
            [],
            |r| r.get(0),
        )
        .unwrap_or(false);
    conn.execute_batch("PRAGMA auto_vacuum=INCREMENTAL;")?;
    conn.execute_batch(SQL_SCHEMA).context("create schema")?;
    let mut version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if version > SCHEMA_VERSION {
        return Err(anyhow!(
            "database schema v{version} is newer than supported v{SCHEMA_VERSION}"
        ));
    }
    if !existed && version == 0 {
        let _ = conn.execute_batch(&format!("PRAGMA user_version={SCHEMA_VERSION};"));
        // Apply auto_vacuum on a brand-new database.
        let _ = conn.execute_batch("VACUUM;");
        version = SCHEMA_VERSION;
    }
    if version == 1 {
        migrate_rollups_v1_to_v2(&conn).context("migrate rollups to 10s buckets")?;
    }
    // Mark stale sessions ended at their last sample, not at startup.
    conn.execute(
        "UPDATE session SET ended_utc_ms = COALESCE((
             SELECT MAX(p.ts_utc_ms) FROM probe_sample p
             JOIN route_epoch e ON e.id = p.route_epoch_id
             WHERE e.session_id = session.id
         ), started_utc_ms)
         WHERE ended_utc_ms IS NULL",
        [],
    )?;
    conn.execute(
        "UPDATE route_epoch SET ended_utc_ms = COALESCE(ended_utc_ms, started_utc_ms), end_reason = COALESCE(end_reason, 'app_stopped')
         WHERE ended_utc_ms IS NULL",
        [],
    )?;
    let started = utc_now_ms();
    conn.execute(
        "INSERT INTO session(started_utc_ms, app_version, config_hash) VALUES (?1, ?2, ?3)",
        params![started, app_version, config_hash],
    )?;
    let session_id = conn.last_insert_rowid();
    Ok((conn, session_id))
}

/// Move v1 one-minute rollups into the 10-second tables. Each old minute row
/// becomes a single 10-second bucket ending at that minute's end, so recent
/// history stays visible at coarse precision until new 10-second buckets fill in.
fn migrate_rollups_v1_to_v2(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "BEGIN IMMEDIATE;
         INSERT OR IGNORE INTO rollup_10s(
             bucket_utc_ms, target_role, route_epoch_id, interval_ms, replies, lost, gaps,
             longest_burst, prefix_burst, suffix_burst, rtt_hist, jitter_hist, rfc3550_jitter_us)
         SELECT bucket_utc_ms + 50000, target_role, route_epoch_id, interval_ms, replies, lost, gaps,
             longest_burst, prefix_burst, suffix_burst, rtt_hist, jitter_hist, rfc3550_jitter_us
         FROM rollup_1m;
         INSERT OR IGNORE INTO link_rollup_10s(
             bucket_utc_ms, underlay_wifi, samples, connected, rssi_hist, snr_hist, busy_hist,
             retry_delta, tx_frames_delta, disconnect_count, roam_count, tx_rate_avg_kbps, rx_rate_avg_kbps)
         SELECT bucket_utc_ms + 50000, underlay_wifi, samples, connected, rssi_hist, snr_hist, busy_hist,
             retry_delta, tx_frames_delta, disconnect_count, roam_count, tx_rate_avg_kbps, rx_rate_avg_kbps
         FROM link_rollup_1m;
         DROP TABLE rollup_1m;
         DROP TABLE link_rollup_1m;
         PRAGMA user_version=2;
         COMMIT;",
    )?;
    Ok(())
}

fn corrupt_rename(path: &Path) -> Result<()> {
    let stamp = utc_now_ms();
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let stem = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("netquality.db");
    let new_base = format!("{stem}.corrupt-{stamp}");
    for suffix in ["", "-wal", "-shm"] {
        let src = PathBuf::from(format!("{}{}", path.display(), suffix));
        if src.exists() {
            let dst = parent.join(format!("{new_base}{suffix}"));
            let _ = fs::rename(&src, &dst);
        }
    }
    Ok(())
}

/// Open and initialize the DB. If an existing file is corrupt, move it aside
/// and create a fresh one; return a flag indicating recovery happened.
pub fn init_database(
    path: &Path,
    app_version: &str,
    config_hash: &str,
) -> Result<(Connection, i64, bool)> {
    match open_fresh(path, app_version, config_hash) {
        Ok((conn, sid)) => Ok((conn, sid, false)),
        Err(first_err) => {
            let msg = format!("{first_err:#}").to_ascii_lowercase();
            let looks_corrupt = msg.contains("quick_check")
                || msg.contains("malformed")
                || msg.contains("not a database")
                || msg.contains("corrupt");
            if path.exists() && looks_corrupt {
                corrupt_rename(path)?;
                match open_fresh(path, app_version, config_hash) {
                    Ok((conn, sid)) => Ok((conn, sid, true)),
                    Err(second) => Err(anyhow!(
                        "database open failed: {first_err:#}; retry after moving aside failed: {second:#}"
                    )),
                }
            } else {
                // Schema-too-new, permissions, sharing violations, etc. must never
                // rename or destroy a valid user database.
                Err(first_err)
            }
        }
    }
}

pub fn spawn_writer(
    conn: Connection,
    session_id: i64,
    retention_hours: u32,
) -> (SyncSender<StoreMsg>, JoinHandle<()>) {
    let (tx, rx) = sync_channel::<StoreMsg>(32);
    let handle = thread::Builder::new()
        .name("nq-store".into())
        .spawn(move || writer_loop(conn, session_id, retention_hours, rx))
        .expect("spawn store writer");
    (tx, handle)
}

/// Apply one writer-thread message. Returns true when the writer should shut down.
fn process_store_msg(conn: &Connection, session_id: &mut i64, msg: StoreMsg) -> bool {
    match msg {
        StoreMsg::Batch(batch) => {
            if let Err(e) = apply_batch(conn, &batch) {
                eprintln!("netquality: store batch failed: {e:#}");
            }
            false
        }
        StoreMsg::Clear {
            app_version,
            config_hash,
            reply,
        } => {
            let result = clear_all(conn, session_id, &app_version, &config_hash)
                .map_err(|e| format!("{e:#}"));
            let cleared = result.is_ok();
            let _ = reply.send(result);
            if cleared {
                // Reclaim file space after acknowledging; a concurrent report read can make
                // VACUUM fail, in which case the data is still cleared and later pruning catches up.
                let _ = conn.execute_batch("VACUUM;");
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            }
            false
        }
        StoreMsg::EndSession => false,
        StoreMsg::Shutdown => true,
    }
}

fn writer_loop(conn: Connection, session_id: i64, retention_hours: u32, rx: Receiver<StoreMsg>) {
    let mut session_id = session_id;
    let mut last_prune = Instant::now() - Duration::from_secs(600);
    let mut last_checkpoint = Instant::now() - Duration::from_secs(3600);
    let retention_ms = (retention_hours.max(1) as i64) * 3_600_000;
    loop {
        let mut shutdown = false;
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(msg) => {
                shutdown = process_store_msg(&conn, &mut session_id, msg);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                shutdown = true;
            }
        }
        // Process anything already queued (batches, clear requests, or the shutdown marker).
        if !shutdown {
            while let Ok(msg) = rx.try_recv() {
                if process_store_msg(&conn, &mut session_id, msg) {
                    shutdown = true;
                    break;
                }
            }
        }
        if shutdown {
            // Flush any batches that were queued behind the last receive.
            while let Ok(msg) = rx.try_recv() {
                if let StoreMsg::Batch(batch) = msg {
                    if let Err(e) = apply_batch(&conn, &batch) {
                        eprintln!("netquality: store batch failed during shutdown: {e:#}");
                    }
                }
            }
            let _ = conn.execute(
                "UPDATE session SET ended_utc_ms=?1 WHERE id=?2 AND ended_utc_ms IS NULL",
                params![utc_now_ms(), session_id],
            );
            let _ = conn.execute(
                "UPDATE route_epoch SET ended_utc_ms=?1, end_reason=COALESCE(end_reason,'app_stopped') WHERE ended_utc_ms IS NULL",
                params![utc_now_ms()],
            );
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            break;
        }

        let now = Instant::now();
        if last_prune.elapsed() >= Duration::from_secs(300) {
            let now_ms = utc_now_ms();
            if let Err(e) = prune(&conn, now_ms, retention_ms) {
                eprintln!("netquality: prune failed: {e:#}");
            } else {
                last_prune = now;
            }
        }
        if last_checkpoint.elapsed() >= Duration::from_secs(3600) {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
            last_checkpoint = now;
        }
    }
}

/// Delete every history row, then start a fresh session. Child tables go first
/// so foreign keys remain valid. The caller must have stopped telemetry and
/// joined the aggregator, so no writer-queued batches can reference old epochs.
fn clear_all(
    conn: &Connection,
    session_id: &mut i64,
    app_version: &str,
    config_hash: &str,
) -> Result<i64> {
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<i64> {
        conn.execute("DELETE FROM probe_sample", [])?;
        conn.execute("DELETE FROM rollup_10s", [])?;
        conn.execute("DELETE FROM link_rollup_10s", [])?;
        conn.execute("DELETE FROM link_sample", [])?;
        conn.execute("DELETE FROM monitor_event", [])?;
        conn.execute("DELETE FROM route_epoch", [])?;
        conn.execute("DELETE FROM session", [])?;
        conn.execute(
            "INSERT INTO session(started_utc_ms, app_version, config_hash) VALUES (?1, ?2, ?3)",
            params![utc_now_ms(), app_version, config_hash],
        )?;
        Ok(conn.last_insert_rowid())
    })();
    let new_session = match result {
        Ok(id) => {
            conn.execute_batch("COMMIT")?;
            id
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    };
    *session_id = new_session;
    Ok(new_session)
}

pub(crate) fn apply_batch(conn: &Connection, batch: &StoreBatch) -> Result<()> {
    if batch.is_empty() {
        return Ok(());
    }
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let res = (|| -> Result<()> {
        for e in &batch.epochs {
            conn.execute(
                "INSERT OR IGNORE INTO route_epoch(
                    id, session_id, started_utc_ms, ended_utc_ms, target_role, target_label,
                    target_addr, next_hop, src_addr, if_index, if_alias, if_type, verified, end_reason
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)",
                params![
                    e.id,
                    e.session_id,
                    e.started_utc_ms,
                    Option::<i64>::None,
                    e.target.as_i64(),
                    e.target_label,
                    e.target_addr,
                    e.next_hop,
                    e.src_addr,
                    e.if_index,
                    e.if_alias,
                    e.if_type,
                    if e.verified { 1 } else { 0 },
                    Option::<String>::None
                ],
            )?;
        }
        for id in &batch.verified_epochs {
            conn.execute("UPDATE route_epoch SET verified=1 WHERE id=?1", params![id])?;
        }
        for p in &batch.probes {
            conn.execute(
                "INSERT OR IGNORE INTO probe_sample(target_role, route_epoch_id, ts_utc_ms, seq, outcome, rtt_us)
                 VALUES (?1,?2,?3,?4,?5,?6)",
                params![
                    p.target.as_i64(),
                    p.route_epoch_id,
                    p.ts_utc_ms,
                    p.seq as i64,
                    p.outcome.as_i64(),
                    p.rtt_us.map(|v| v as i64)
                ],
            )?;
        }
        for l in &batch.links {
            insert_link(conn, l)?;
        }
        for r in &batch.target_rollups {
            let rfc = r.rfc3550_jitter_us.map(|v| v as i64);
            conn.execute(
                "INSERT OR IGNORE INTO rollup_10s(
                    bucket_utc_ms, target_role, route_epoch_id, interval_ms, replies, lost, gaps,
                    longest_burst, prefix_burst, suffix_burst, rtt_hist, jitter_hist, rfc3550_jitter_us
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    r.bucket_utc_ms,
                    r.target.as_i64(),
                    r.route_epoch_id,
                    r.interval_ms as i64,
                    r.replies as i64,
                    r.lost as i64,
                    r.gaps as i64,
                    r.longest_burst as i64,
                    r.prefix_burst as i64,
                    r.suffix_burst as i64,
                    r.rtt_hist.to_bytes(),
                    r.jitter_hist.to_bytes(),
                    rfc
                ],
            )?;
        }
        for r in &batch.link_rollups {
            conn.execute(
                "INSERT OR IGNORE INTO link_rollup_10s(
                    bucket_utc_ms, underlay_wifi, samples, connected, rssi_hist, snr_hist, busy_hist,
                    retry_delta, tx_frames_delta, disconnect_count, roam_count, tx_rate_avg_kbps, rx_rate_avg_kbps
                 ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    r.bucket_utc_ms,
                    if r.underlay_wifi { 1 } else { 0 },
                    r.samples as i64,
                    r.connected as i64,
                    r.rssi_hist.as_ref().map(|h| h.to_bytes()),
                    r.snr_hist.as_ref().map(|h| h.to_bytes()),
                    r.busy_hist.as_ref().map(|h| h.to_bytes()),
                    r.retry_delta as i64,
                    r.tx_frames_delta as i64,
                    r.disconnect_count as i64,
                    r.roam_count as i64,
                    r.tx_rate_avg_kbps.map(|v| v as i64),
                    r.rx_rate_avg_kbps.map(|v| v as i64)
                ],
            )?;
        }
        for ev in &batch.events {
            conn.execute(
                "INSERT INTO monitor_event(ts_utc_ms, kind, detail) VALUES (?1,?2,?3)",
                params![ev.ts_utc_ms, ev.kind, ev.detail],
            )?;
        }
        Ok(())
    })();
    match res {
        Ok(()) => {
            conn.execute_batch("COMMIT")?;
            Ok(())
        }
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            Err(e)
        }
    }
}

fn insert_link(conn: &Connection, l: &LinkSample) -> Result<()> {
    conn.execute(
        "INSERT INTO link_sample(
            ts_utc_ms, source, if_guid, connected, ssid, bssid, band, channel, width_mhz, phy_type,
            rssi_dbm, quality_pct, snr_db, noise_dbm, tx_rate_kbps, rx_rate_kbps, retry_delta,
            tx_frames_delta, channel_busy_pct, source_mask, underlay_wifi
         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21)",
        params![
            l.ts_utc_ms,
            l.source.map(|s| s.as_i64()).unwrap_or(0),
            l.if_guid,
            if l.connected { 1 } else { 0 },
            l.ssid,
            l.bssid,
            l.band,
            l.channel.map(|v| v as i64),
            l.width_mhz.map(|v| v as i64),
            l.phy_type,
            l.rssi_dbm.map(|v| v as i64),
            l.quality_pct.map(|v| v as i64),
            l.snr_db.map(|v| v as f64),
            l.noise_dbm.map(|v| v as f64),
            l.tx_rate_kbps.map(|v| v as i64),
            l.rx_rate_kbps.map(|v| v as i64),
            l.retry_delta.map(|v| v as i64),
            l.tx_frames_delta.map(|v| v as i64),
            l.channel_busy_pct.map(|v| v as f64),
            l.source_mask as i64,
            if l.underlay_wifi { 1 } else { 0 }
        ],
    )?;
    Ok(())
}

fn prune(conn: &Connection, now_ms: i64, retention_ms: i64) -> Result<()> {
    let raw_cut = now_ms - retention_ms - 300_000;
    let roll_cut = now_ms - retention_ms - 600_000;
    loop {
        let mut deleted = 0usize;
        for role in [0i64, 1] {
            deleted += conn.execute(
                "DELETE FROM probe_sample WHERE id IN (
                    SELECT id FROM probe_sample WHERE target_role=?1 AND ts_utc_ms < ?2 LIMIT 10000
                 )",
                params![role, raw_cut],
            )?;
        }
        deleted += conn.execute(
            "DELETE FROM link_sample WHERE id IN (SELECT id FROM link_sample WHERE ts_utc_ms < ?1 LIMIT 10000)",
            params![raw_cut],
        )?;
        deleted += conn.execute(
            "DELETE FROM monitor_event WHERE id IN (SELECT id FROM monitor_event WHERE ts_utc_ms < ?1 LIMIT 10000)",
            params![raw_cut],
        )?;
        deleted += conn.execute(
            "DELETE FROM rollup_10s WHERE bucket_utc_ms < ?1",
            params![roll_cut],
        )?;
        deleted += conn.execute(
            "DELETE FROM link_rollup_10s WHERE bucket_utc_ms < ?1",
            params![roll_cut],
        )?;
        if deleted == 0 {
            break;
        }
    }
    let _ = conn.execute(
        "DELETE FROM route_epoch WHERE started_utc_ms < ?1
           AND id NOT IN (SELECT DISTINCT route_epoch_id FROM probe_sample)
           AND id NOT IN (SELECT DISTINCT route_epoch_id FROM rollup_10s)",
        params![roll_cut],
    );
    let _ = conn.execute(
        "DELETE FROM session WHERE started_utc_ms < ?1
           AND id NOT IN (SELECT DISTINCT session_id FROM route_epoch)",
        params![roll_cut],
    );
    // Bounded incremental vacuum and passive checkpoint keep I/O spikes small.
    let _ = conn.execute_batch("PRAGMA incremental_vacuum(256);");
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(())
}

/// Create a consistent standalone copy of the live database using the SQLite
/// online backup API. The source may be actively written in WAL mode.
pub fn backup_database(source_path: &Path, dest_path: &Path) -> Result<()> {
    let src = open_reader(source_path)?;
    if dest_path.exists() {
        fs::remove_file(dest_path)
            .with_context(|| format!("remove existing backup {}", dest_path.display()))?;
    }
    let mut dst = Connection::open(dest_path)
        .with_context(|| format!("create backup {}", dest_path.display()))?;
    {
        let backup = rusqlite::backup::Backup::new(&src, &mut dst)?;
        backup.run_to_completion(100, Duration::from_millis(10), None)?;
    }
    // Make the dump a single rollback-journal file with no -wal/-shm sidecars.
    let _: String = dst.query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))?;
    let _ = dst.execute_batch("PRAGMA optimize;");
    let check: String = dst.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(anyhow!("backup quick_check failed: {check}"));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Reader helpers (open their own read-only connections)

pub fn open_reader(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("open reader {}", path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout=2000; PRAGMA query_only=ON; PRAGMA cache_size=-2048;")?;
    Ok(conn)
}

fn role_from_i64(v: i64) -> TargetRole {
    TargetRole::from_i64(v).unwrap_or(TargetRole::Gateway)
}

pub fn load_target_rollups(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<TargetRollup>> {
    let mut stmt = conn.prepare(
        "SELECT bucket_utc_ms, target_role, route_epoch_id, interval_ms, replies, lost, gaps,
                longest_burst, prefix_burst, suffix_burst, rtt_hist, jitter_hist, rfc3550_jitter_us
         FROM rollup_10s WHERE bucket_utc_ms >= ?1 AND bucket_utc_ms < ?2
         ORDER BY bucket_utc_ms, target_role",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        let role: i64 = r.get(1)?;
        let rh: Vec<u8> = r.get(10)?;
        let jh: Vec<u8> = r.get(11)?;
        Ok((
            r.get::<_, i64>(0)?,
            role,
            r.get::<_, i64>(2)?,
            r.get::<_, i64>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, i64>(5)?,
            r.get::<_, i64>(6)?,
            r.get::<_, i64>(7)?,
            r.get::<_, i64>(8)?,
            r.get::<_, i64>(9)?,
            rh,
            jh,
            r.get::<_, Option<i64>>(12)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (b, role, epoch, interval, replies, lost, gaps, longest, prefix, suffix, rh, jh, rfc) =
            row?;
        let Some(rtt_hist) = DurationHist::from_bytes(&rh) else {
            continue;
        };
        let Some(jitter_hist) = DurationHist::from_bytes(&jh) else {
            continue;
        };
        out.push(TargetRollup {
            bucket_utc_ms: b,
            target: role_from_i64(role),
            route_epoch_id: epoch,
            interval_ms: interval.max(1) as u32,
            replies: replies.max(0) as u32,
            lost: lost.max(0) as u32,
            gaps: gaps.max(0) as u32,
            longest_burst: longest.max(0) as u32,
            prefix_burst: prefix.max(0) as u32,
            suffix_burst: suffix.max(0) as u32,
            rtt_hist,
            jitter_hist,
            rfc3550_jitter_us: rfc.map(|v| v.max(0) as u32),
        });
    }
    Ok(out)
}

pub fn load_link_rollups(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<Vec<LinkRollup>> {
    let mut stmt = conn.prepare(
        "SELECT bucket_utc_ms, underlay_wifi, samples, connected, rssi_hist, snr_hist, busy_hist,
                retry_delta, tx_frames_delta, disconnect_count, roam_count, tx_rate_avg_kbps, rx_rate_avg_kbps
         FROM link_rollup_10s WHERE bucket_utc_ms >= ?1 AND bucket_utc_ms < ?2 ORDER BY bucket_utc_ms",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        Ok(LinkRollup {
            bucket_utc_ms: r.get(0)?,
            underlay_wifi: r.get::<_, i64>(1)? != 0,
            samples: r.get::<_, i64>(2)?.max(0) as u32,
            connected: r.get::<_, i64>(3)?.max(0) as u32,
            rssi_hist: r
                .get::<_, Option<Vec<u8>>>(4)?
                .and_then(|b| SmallHist::from_bytes(&b, -100, -29, 72)),
            snr_hist: r
                .get::<_, Option<Vec<u8>>>(5)?
                .and_then(|b| SmallHist::from_bytes(&b, 0, 50, 51)),
            busy_hist: r
                .get::<_, Option<Vec<u8>>>(6)?
                .and_then(|b| SmallHist::from_bytes(&b, 0, 100, 51)),
            retry_delta: r.get::<_, i64>(7)?.max(0) as u64,
            tx_frames_delta: r.get::<_, i64>(8)?.max(0) as u64,
            disconnect_count: r.get::<_, i64>(9)?.max(0) as u32,
            roam_count: r.get::<_, i64>(10)?.max(0) as u32,
            tx_rate_avg_kbps: r.get::<_, Option<i64>>(11)?.map(|v| v.max(0) as u32),
            rx_rate_avg_kbps: r.get::<_, Option<i64>>(12)?.map(|v| v.max(0) as u32),
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn load_link_samples_between(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<LinkSample>> {
    let mut stmt = conn.prepare(
        "SELECT ts_utc_ms, source, if_guid, connected, ssid, bssid, band, channel, width_mhz, phy_type,
                rssi_dbm, quality_pct, snr_db, noise_dbm, tx_rate_kbps, rx_rate_kbps, retry_delta,
                tx_frames_delta, channel_busy_pct, source_mask, underlay_wifi
         FROM link_sample WHERE ts_utc_ms >= ?1 AND ts_utc_ms <= ?2 ORDER BY ts_utc_ms",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        let source: i64 = r.get(1)?;
        Ok(LinkSample {
            ts_utc_ms: r.get(0)?,
            source: Some(match source {
                0 => LinkSource::WlanApi,
                1 => LinkSource::Unifi,
                2 => LinkSource::OpenWrt,
                3 => LinkSource::Snmp,
                _ => LinkSource::Cli,
            }),
            if_guid: r.get(2)?,
            connected: r.get::<_, i64>(3)? != 0,
            ssid: r.get(4)?,
            bssid: r.get(5)?,
            band: r.get(6)?,
            channel: r.get::<_, Option<i64>>(7)?.map(|v| v.max(0) as u32),
            width_mhz: r.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u32),
            phy_type: r.get(9)?,
            rssi_dbm: r.get::<_, Option<i64>>(10)?.map(|v| v as i16),
            quality_pct: r.get::<_, Option<i64>>(11)?.map(|v| v.clamp(0, 100) as u8),
            snr_db: r.get::<_, Option<f64>>(12)?.map(|v| v as f32),
            noise_dbm: r.get::<_, Option<f64>>(13)?.map(|v| v as f32),
            tx_rate_kbps: r.get::<_, Option<i64>>(14)?.map(|v| v.max(0) as u32),
            rx_rate_kbps: r.get::<_, Option<i64>>(15)?.map(|v| v.max(0) as u32),
            retry_delta: r.get::<_, Option<i64>>(16)?.map(|v| v.max(0) as u32),
            tx_frames_delta: r.get::<_, Option<i64>>(17)?.map(|v| v.max(0) as u32),
            channel_busy_pct: r.get::<_, Option<f64>>(18)?.map(|v| v as f32),
            source_mask: r.get::<_, i64>(19)?.max(0) as u32,
            underlay_wifi: r.get::<_, i64>(20)? != 0,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn load_probe_samples_between(
    conn: &Connection,
    from_ms: i64,
    to_ms: i64,
) -> Result<Vec<ProbeSample>> {
    let mut stmt = conn.prepare(
        "SELECT target_role, route_epoch_id, ts_utc_ms, seq, outcome, rtt_us
         FROM probe_sample WHERE ts_utc_ms >= ?1 AND ts_utc_ms <= ?2 ORDER BY ts_utc_ms, target_role, seq",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        let role: i64 = r.get(0)?;
        let outcome: i64 = r.get(4)?;
        Ok(ProbeSample {
            target: role_from_i64(role),
            route_epoch_id: r.get(1)?,
            seq: r.get::<_, i64>(3)?.max(0) as u64,
            ts_utc_ms: r.get(2)?,
            sent_mono_us: r.get::<_, i64>(2)?.max(0) as u64 * 1000,
            rtt_us: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u32),
            outcome: Outcome::from_i64(outcome).unwrap_or(Outcome::LocalError),
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

/// Exact per-target 24h summary from raw probes. Unverified WAN epochs are excluded.
pub fn raw_summary(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<[TargetMetrics; 2]> {
    let mut out: [TargetMetrics; 2] = Default::default();
    for role in TargetRole::ALL {
        let mut stmt = conn.prepare(
            "SELECT p.outcome, p.rtt_us, p.route_epoch_id
             FROM probe_sample p JOIN route_epoch e ON e.id = p.route_epoch_id
             WHERE p.target_role = ?1 AND p.ts_utc_ms >= ?2 AND p.ts_utc_ms <= ?3
               AND e.verified = 1
             ORDER BY p.ts_utc_ms, p.id",
        )?;
        let rows = stmt.query_map(params![role.as_i64(), from_ms, to_ms], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        let mut rtts: Vec<u32> = Vec::new();
        let mut replies = 0u32;
        let mut lost = 0u32;
        let mut gaps = 0u32;
        let mut longest_burst = 0u32;
        let mut cur_burst = 0u32;
        let mut interval_ms = 1000u32;
        let mut last_epoch = None;
        for row in rows {
            let (o, rtt, epoch) = row?;
            if last_epoch != Some(epoch) {
                cur_burst = 0;
                last_epoch = Some(epoch);
            }
            match Outcome::from_i64(o).unwrap_or(Outcome::LocalError) {
                Outcome::Reply => {
                    replies += 1;
                    cur_burst = 0;
                    if let Some(r) = rtt {
                        rtts.push(r.max(0) as u32);
                    }
                }
                o if o.is_lost() => {
                    lost += 1;
                    cur_burst += 1;
                    longest_burst = longest_burst.max(cur_burst);
                }
                _ => {
                    gaps += 1;
                    cur_burst = 0;
                }
            }
        }
        let attempts = replies + lost + gaps;
        let denom = replies + lost;
        rtts.sort_unstable();
        let q = |p: f64| -> Option<u32> {
            if rtts.is_empty() {
                None
            } else {
                let n = rtts.len();
                let rank = ((p * n as f64).ceil() as usize).clamp(1, n);
                Some(rtts[rank - 1])
            }
        };
        // Use the latest epoch's cadence when available; the monitor's configured
        // cadence is otherwise the best estimate for outage duration.
        if let Ok(v) = conn.query_row(
            "SELECT interval_ms FROM rollup_10s WHERE target_role=?1 ORDER BY bucket_utc_ms DESC LIMIT 1",
            params![role.as_i64()],
            |r| r.get::<_, i64>(0),
        ) {
            interval_ms = v.max(1) as u32;
        }
        out[role.index()] = TargetMetrics {
            attempts,
            replies,
            lost,
            gaps,
            rtt_p50_us: q(0.50),
            rtt_p95_us: q(0.95),
            rtt_p99_us: q(0.99),
            rtt_p999_us: q(0.999),
            tail_jitter_p95_us: None,
            rfc3550_jitter_us: None,
            longest_burst,
            interval_ms,
            loss_fraction: (denom > 0).then(|| lost as f64 / denom as f64),
            longest_outage_ms: longest_burst as f64 * interval_ms as f64,
        };
    }
    Ok(out)
}

pub fn load_events(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<Vec<MonitorEvent>> {
    let mut stmt = conn.prepare(
        "SELECT ts_utc_ms, kind, detail FROM monitor_event
         WHERE ts_utc_ms >= ?1 AND ts_utc_ms <= ?2 ORDER BY ts_utc_ms, id",
    )?;
    let rows = stmt.query_map(params![from_ms, to_ms], |r| {
        Ok(MonitorEvent {
            ts_utc_ms: r.get(0)?,
            kind: r.get(1)?,
            detail: r.get(2)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use netquality_core::rollup::TargetAccumulator;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_db(tag: &str) -> PathBuf {
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("nq-store-test-{tag}-{}-{n}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("netquality.db")
    }

    fn cleanup(path: &Path) {
        let _ = std::fs::remove_file(path);
        for s in ["-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{}", path.display(), s));
        }
        if let Some(dir) = path.parent() {
            let _ = std::fs::remove_dir(dir);
        }
    }

    #[test]
    fn schema_roundtrip_rollup_and_raw_summary() {
        let path = temp_db("roundtrip");
        let (conn, sid, recovered) = init_database(&path, "test", "cfg").unwrap();
        assert!(!recovered);
        let base = (utc_now_ms() / 60_000) * 60_000;
        let epoch = RouteEpochRow {
            id: 10,
            session_id: sid,
            started_utc_ms: base,
            target: TargetRole::Wan,
            target_label: "WAN".into(),
            target_addr: "1.1.1.1".into(),
            next_hop: Some("192.168.1.1".into()),
            src_addr: Some("192.168.1.20".into()),
            if_index: 5,
            if_alias: "Wi-Fi".into(),
            if_type: 71,
            verified: false,
        };
        let mut acc = TargetAccumulator::new(base, TargetRole::Wan, 10, 1000);
        let mut batch = StoreBatch::default();
        batch.epochs.push(epoch);
        batch.verified_epochs.push(10);
        for seq in 0..3u64 {
            let s = ProbeSample {
                target: TargetRole::Wan,
                route_epoch_id: 10,
                seq,
                ts_utc_ms: base + seq as i64 * 1000,
                sent_mono_us: seq * 1_000_000,
                rtt_us: Some(10_000 + seq as u32 * 2_000),
                outcome: Outcome::Reply,
            };
            acc.push(&s);
            batch.probes.push(s);
        }
        batch.target_rollups.push(acc.finish());
        apply_batch(&conn, &batch).unwrap();

        let summary = raw_summary(&conn, base - 1000, base + 10_000).unwrap();
        let wan = &summary[TargetRole::Wan.index()];
        assert_eq!(wan.replies, 3);
        assert_eq!(wan.lost, 0);
        assert_eq!(wan.rtt_p99_us, Some(14_000));
        let rolls = load_target_rollups(&conn, base, base + 60_000).unwrap();
        assert_eq!(rolls.len(), 1);
        assert_eq!(rolls[0].replies, 3);
        assert_eq!(rolls[0].rtt_hist.count(), 3);
        let live = last_epoch_for(&conn, TargetRole::Wan).unwrap().unwrap();
        assert!(live.verified);
        assert_eq!(live.id, 10);
        drop(conn);
        cleanup(&path);
    }

    #[test]
    fn prune_removes_old_rows_and_keeps_recent() {
        let path = temp_db("prune");
        let (conn, sid, _) = init_database(&path, "test", "cfg").unwrap();
        let now = utc_now_ms();
        let old = now - 26 * 3_600_000;
        let mut batch = StoreBatch::default();
        batch.epochs.push(RouteEpochRow {
            id: 77,
            session_id: sid,
            started_utc_ms: old,
            target: TargetRole::Wan,
            target_label: "WAN".into(),
            target_addr: "1.1.1.1".into(),
            ..Default::default()
        });
        batch.probes.push(ProbeSample {
            target: TargetRole::Wan,
            route_epoch_id: 77,
            seq: 0,
            ts_utc_ms: old,
            sent_mono_us: 0,
            rtt_us: Some(12_000),
            outcome: Outcome::Reply,
        });
        batch.events.push(MonitorEvent {
            ts_utc_ms: old,
            kind: "test".into(),
            detail: None,
        });
        apply_batch(&conn, &batch).unwrap();
        prune(&conn, now, 24 * 3_600_000).unwrap();
        let probes: i64 = conn
            .query_row("SELECT COUNT(*) FROM probe_sample", [], |r| r.get(0))
            .unwrap();
        let events: i64 = conn
            .query_row("SELECT COUNT(*) FROM monitor_event", [], |r| r.get(0))
            .unwrap();
        let epochs: i64 = conn
            .query_row("SELECT COUNT(*) FROM route_epoch", [], |r| r.get(0))
            .unwrap();
        assert_eq!((probes, events, epochs), (0, 0, 0));
        drop(conn);
        cleanup(&path);
    }

    #[test]
    fn clear_all_wipes_history_and_returns_fresh_session() {
        let path = temp_db("clear");
        let (conn, sid, _) = init_database(&path, "test", "cfg-old").unwrap();
        let now = utc_now_ms();
        let mut batch = StoreBatch::default();
        batch.epochs.push(RouteEpochRow {
            id: 55,
            session_id: sid,
            started_utc_ms: now,
            target: TargetRole::Wan,
            target_label: "WAN".into(),
            target_addr: "1.1.1.1".into(),
            ..Default::default()
        });
        batch.probes.push(ProbeSample {
            target: TargetRole::Wan,
            route_epoch_id: 55,
            seq: 0,
            ts_utc_ms: now,
            sent_mono_us: 0,
            rtt_us: Some(12_000),
            outcome: Outcome::Reply,
        });
        batch.events.push(MonitorEvent {
            ts_utc_ms: now,
            kind: "test".into(),
            detail: None,
        });
        apply_batch(&conn, &batch).unwrap();

        let mut session_id = sid;
        let new_sid = clear_all(&conn, &mut session_id, "test", "cfg-new").unwrap();
        assert_eq!(session_id, new_sid);
        let active_session: i64 = conn
            .query_row(
                "SELECT id FROM session WHERE ended_utc_ms IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(active_session, new_sid);

        for table in [
            "probe_sample",
            "rollup_10s",
            "link_rollup_10s",
            "link_sample",
            "monitor_event",
            "route_epoch",
        ] {
            let n: i64 = conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} should be empty after clear");
        }
        let sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM session", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sessions, 1);
        let (version, hash): (String, String) = conn
            .query_row(
                "SELECT app_version, config_hash FROM session WHERE id=?1",
                params![new_sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((version.as_str(), hash.as_str()), ("test", "cfg-new"));
        drop(conn);
        cleanup(&path);
    }

    #[test]
    fn migrates_v1_minute_rollups_to_ten_second_buckets() {
        let path = temp_db("migrate");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE rollup_1m (
                bucket_utc_ms INTEGER NOT NULL,
                target_role INTEGER NOT NULL,
                route_epoch_id INTEGER NOT NULL,
                interval_ms INTEGER NOT NULL,
                replies INTEGER NOT NULL,
                lost INTEGER NOT NULL,
                gaps INTEGER NOT NULL,
                longest_burst INTEGER NOT NULL,
                prefix_burst INTEGER NOT NULL,
                suffix_burst INTEGER NOT NULL,
                rtt_hist BLOB NOT NULL,
                jitter_hist BLOB NOT NULL,
                rfc3550_jitter_us INTEGER
             );
             CREATE TABLE link_rollup_1m (
                bucket_utc_ms INTEGER PRIMARY KEY,
                underlay_wifi INTEGER NOT NULL,
                samples INTEGER NOT NULL,
                connected INTEGER NOT NULL,
                rssi_hist BLOB,
                snr_hist BLOB,
                busy_hist BLOB,
                retry_delta INTEGER NOT NULL DEFAULT 0,
                tx_frames_delta INTEGER NOT NULL DEFAULT 0,
                disconnect_count INTEGER NOT NULL DEFAULT 0,
                roam_count INTEGER NOT NULL DEFAULT 0,
                tx_rate_avg_kbps INTEGER,
                rx_rate_avg_kbps INTEGER
             );",
        )
        .unwrap();
        conn.execute_batch(SQL_SCHEMA).unwrap();
        conn.execute_batch("PRAGMA foreign_keys=OFF;").unwrap();
        let hist = DurationHist::new().to_bytes();
        conn.execute(
            "INSERT INTO rollup_1m VALUES (60000, 1, 10, 1000, 3, 0, 0, 0, 0, 0, ?1, ?1, NULL)",
            params![hist],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO link_rollup_1m VALUES (60000, 1, 5, 5, NULL, NULL, NULL, 0, 0, 0, 0, NULL, NULL)",
            [],
        )
        .unwrap();

        migrate_rollups_v1_to_v2(&conn).unwrap();

        let target_bucket: i64 = conn
            .query_row("SELECT bucket_utc_ms FROM rollup_10s", [], |r| r.get(0))
            .unwrap();
        let link_bucket: i64 = conn
            .query_row("SELECT bucket_utc_ms FROM link_rollup_10s", [], |r| r.get(0))
            .unwrap();
        assert_eq!(target_bucket, 110_000);
        assert_eq!(link_bucket, 110_000);
        let old_tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name IN ('rollup_1m','link_rollup_1m')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(old_tables, 0);
        drop(conn);
        cleanup(&path);
    }
}

pub fn last_epoch_for(conn: &Connection, role: TargetRole) -> Result<Option<RouteEpochRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, session_id, started_utc_ms, target_role, target_label, target_addr,
                next_hop, src_addr, if_index, if_alias, if_type, verified
         FROM route_epoch WHERE target_role=?1 ORDER BY id DESC LIMIT 1",
    )?;
    let v = stmt
        .query_row(params![role.as_i64()], |r| {
            Ok(RouteEpochRow {
                id: r.get(0)?,
                session_id: r.get(1)?,
                started_utc_ms: r.get(2)?,
                target: role,
                target_label: r.get(4)?,
                target_addr: r.get(5)?,
                next_hop: r.get(6)?,
                src_addr: r.get(7)?,
                if_index: r.get::<_, i64>(8)?.max(0) as u32,
                if_alias: r.get(10 - 1)?,
                if_type: r.get::<_, i64>(11 - 1)?.max(0) as u32,
                verified: r.get::<_, i64>(11)? != 0,
            })
        })
        .optional()?;
    Ok(v)
}
