# Net Quality (`rssi-monitor`) data dump

This folder is a self-contained, point-in-time export from the Windows Net Quality monitor.

| File | Purpose |
|---|---|
| `report.html` | Frozen, self-contained 24-hour HTML report (human view). Its chart data lives in `<script id="report-data" type="application/json">`; it does **not** contain raw probe rows. |
| `netquality.sqlite` | Consistent SQLite snapshot of the monitoring database at export time. This is the authoritative source for analysis. |
| `README.md` | This guide. |

Export metadata:

- Exported at (UTC): {{EXPORTED_AT_UTC}}
- Application version: {{APP_VERSION}}
- Database schema version: {{SCHEMA_VERSION}}
- Session rows: {{SESSION_ROWS}}; route epochs: {{EPOCH_ROWS}}; probe samples: {{PROBE_ROWS}}; link samples: {{LINK_ROWS}}; monitor events: {{EVENT_ROWS}}
- Probe data time span (UTC): {{DATA_FROM_UTC}} to {{DATA_TO_UTC}}

## Quick start for an LLM / analyst

Open `netquality.sqlite` read-only. Python's built-in `sqlite3` works, as do the `sqlite3` CLI, DuckDB, or any SQLite library.

```python
import sqlite3
con = sqlite3.connect("netquality.sqlite")
con.row_factory = sqlite3.Row

print([r[0] for r in con.execute(
    "SELECT name FROM sqlite_master WHERE type='table' ORDER BY name")])

# Loss and latency summary per target over the whole dump
for row in con.execute("""
    SELECT target_role,
           SUM(outcome = 0) AS replies,
           SUM(outcome IN (1,2,3)) AS lost,
           SUM(outcome = 4) AS gaps,
           ROUND(AVG(CASE WHEN outcome = 0 THEN rtt_us / 1000.0 END), 3) AS avg_rtt_ms
    FROM probe_sample
    GROUP BY target_role
"""):
    print(dict(row))
```

```sql
-- sqlite3 CLI equivalent: inspect recent WAN RTT
SELECT datetime(ts_utc_ms / 1000, 'unixepoch') AS utc,
       outcome, ROUND(rtt_us / 1000.0, 2) AS rtt_ms
FROM probe_sample
WHERE target_role = 1
ORDER BY ts_utc_ms DESC
LIMIT 100;
```

Important rules:

1. **All timestamps are UTC Unix epoch milliseconds** in columns named `*_utc_ms`. Use `datetime(ts_utc_ms / 1000, 'unixepoch')` for readable UTC.
2. **`probe_sample` and `link_sample` are raw observations.** Use them for detailed analysis and recomputation. `rollup_10s` / `link_rollup_10s` are pre-aggregated 10-second buckets (useful, but the two histogram columns are binary blobs).
3. **`report.html` is a chart/report snapshot, not a raw data export.** For exact questions, query the SQLite file.
4. The monitor keeps a **rolling window** (default 24 hours, configurable up to 72 hours). A dump contains only what was still retained when it was exported; older dumps must be exported separately.
5. `netquality.sqlite` was copied with SQLite's online backup API and switched to rollback-journal mode. It needs no `-wal`/`-shm` sidecar.

## Tables

The schema is `STRICT` SQLite (declared types are enforced). Foreign keys are meaningful even if the dump is opened read-only.

### `session`

One row per monitor runtime (a fresh session is created at startup and when history is cleared).

| Column | Meaning |
|---|---|
| `id` | Session id. |
| `started_utc_ms`, `ended_utc_ms` | UTC epoch ms; `ended_utc_ms` is the last sample/stop time for old sessions, NULL for the session active at export. |
| `app_version` | Binary version that created the session. |
| `config_hash` | Hash of the configuration used for that session (not the config itself). |

### `route_epoch`

A route/interface epoch groups probe samples taken while the gateway/WAN route was stable. A new epoch starts on route, interface, or target changes (and after pauses/restarts as applicable). Foreign keys from `probe_sample.route_epoch_id` and `rollup_10s.route_epoch_id` point here.

| Column | Meaning |
|---|---|
| `id` | Epoch id. |
| `session_id` | Owning session. |
| `started_utc_ms`, `ended_utc_ms` | Epoch boundaries (UTC epoch ms). |
| `target_role` | `0` = Gateway, `1` = WAN/remote target. |
| `target_label`, `target_addr` | Configured label and resolved IP/host target. |
| `next_hop`, `src_addr` | Resolved next-hop and local source address, when available. |
| `if_index`, `if_alias`, `if_type` | Windows interface index, friendly alias, and Windows `IF_TYPE` number (e.g. `71` = IEEE 802.11 Wi-Fi, `23` = PPP/VPN-ish, `131` = tunnel). |
| `verified` | `1` if the target has answered at least one probe in this epoch. Unverified WAN epochs are excluded from scores. |
| `end_reason` | Why the epoch ended, when known (e.g. `app_stopped`). |

### `probe_sample`

Raw ICMP echo observations. One row per probe, per target.

| Column | Meaning |
|---|---|
| `id` | Row id. |
| `target_role` | `0` = Gateway, `1` = WAN/remote target. |
| `route_epoch_id` | Route epoch this probe belongs to. |
| `ts_utc_ms` | Probe timestamp, UTC epoch ms. |
| `seq` | Monotonic probe sequence within the epoch/target. |
| `outcome` | `0` = Reply, `1` = Timeout, `2` = Unreachable, `3` = NoRoute, `4` = LocalError (local probe error / skipped tick = a **gap**, not packet loss). |
| `rtt_us` | Round-trip time in **microseconds** for replies; NULL otherwise. |

`UNIQUE(route_epoch_id, target_role, seq)` prevents duplicate probes. Index: `(target_role, ts_utc_ms)`.

### `link_sample`

Raw Wi-Fi link observations (default every 2 s; configured by `monitor.wifi_poll_ms`).

| Column | Meaning |
|---|---|
| `id` | Row id. |
| `ts_utc_ms` | Sample time, UTC epoch ms. |
| `source` | `0` = wlanapi, `1` = unifi, `2` = openwrt, `3` = snmp, `4` = netsh/cli. |
| `if_guid` | Interface GUID when available. |
| `connected` | 1/0. |
| `ssid`, `bssid` | Current network identity when Windows exposes it (may be NULL/location-gated). |
| `band`, `channel`, `width_mhz`, `phy_type` | Radio/link descriptors when available. |
| `rssi_dbm` | Signal strength in dBm (negative; closer to 0 is stronger). May be derived from quality for some drivers — see `source_mask`. |
| `quality_pct` | Driver-reported signal quality 0–100, when available. |
| `snr_db`, `noise_dbm` | Usually NULL on Windows public WLAN API; populated only by an external source if present. |
| `tx_rate_kbps`, `rx_rate_kbps` | PHY link rate in kbps, when available. |
| `retry_delta`, `tx_frames_delta` | Per-poll deltas of PHY retry/transmit frame counters. Retry fraction is a ratio of sums over a window, only meaningful when the sum of `tx_frames_delta` is large (the report requires ≥ 50). Counter resets produce no data or are rejected. |
| `channel_busy_pct` | External AP/controller channel utilization, if configured; otherwise NULL. |
| `source_mask` | Bitmask describing provenance/derivation: bit 0 (`1`) RSSI derived from quality; bit 1 (`2`) width derived; bit 2 (`4`) retry derived; bit 3 (`8`) SNR external; bit 4 (`16`) busy external; bit 5 (`32`) identity location-gated. |
| `underlay_wifi` | 1 when this Wi-Fi interface is the physical underlay of the active egress route. Wi-Fi metrics are excluded from scoring when 0. |

### `monitor_event`

Sparse lifecycle/route events (e.g. pause/resume, route changes, verification notes).

| Column | Meaning |
|---|---|
| `id` | Row id. |
| `ts_utc_ms` | UTC epoch ms. |
| `kind` | Short machine-readable event kind. |
| `detail` | Optional human-readable detail. |

### `rollup_10s`

Pre-aggregated 10-second buckets for probe targets. **Primary key** `(bucket_utc_ms, target_role, route_epoch_id)`. `bucket_utc_ms` is the start of the 10-second bucket (UTC epoch ms). Only buckets with observations exist; a missing bucket is a gap, not zero loss.

| Column | Meaning |
|---|---|
| `bucket_utc_ms` | Bucket start, UTC epoch ms (aligned to 10 s). |
| `target_role` | `0` Gateway, `1` WAN. |
| `route_epoch_id`, `interval_ms` | Owning epoch and probe cadence (`sample_interval_ms`). |
| `replies`, `lost`, `gaps` | Counts in the bucket (`lost` = outcomes 1/2/3; `gaps` = outcome 4). |
| `longest_burst`, `prefix_burst`, `suffix_burst` | Consecutive-loss runs in probe counts; prefix/suffix let adjacent buckets be merged without losing a burst that crosses a boundary. |
| `rfc3550_jitter_us` | RFC 3550-style smoothed jitter using |ΔRTT| (microseconds), NULL if not computed. |
| `rtt_hist`, `jitter_hist` | **Binary blobs**: 192 little-endian `u32` counts each (768 bytes). Log-ish duration bins; see decoding below. |

### `link_rollup_10s`

Pre-aggregated 10-second Wi-Fi buckets. **Primary key** `bucket_utc_ms` (bucket start).

| Column | Meaning |
|---|---|
| `bucket_utc_ms` | Bucket start, UTC epoch ms (aligned to 10 s). |
| `underlay_wifi` | 1 if Wi-Fi was the underlay in this bucket. |
| `samples`, `connected` | Total vs connected link samples. |
| `rssi_hist`, `snr_hist`, `busy_hist` | Optional binary blobs: `u32` counts with 4-byte little-endian bins. RSSI: 72 bins over −100..−29 dBm (1 dBm bins). SNR: 51 bins over 0..50 dB. Busy: 51 bins over 0..100% (2% bins). |
| `retry_delta`, `tx_frames_delta` | Sums of the per-sample deltas. |
| `disconnect_count`, `roam_count` | Detected transitions (connected→disconnected, BSSID change). |
| `tx_rate_avg_kbps`, `rx_rate_avg_kbps` | Connected-sample averages. |

## Decoding the histogram blobs

If you need the rollup tables' percentiles, decode the blobs as little-endian `u32` counts:

- `DurationHist` (`rtt_hist`, `jitter_hist`): 192 bins. Bin `b` covers `[lower(b), lower(b+1))` microseconds where

  `lower(b) = 1000 * ((1 + 10000) ** (b / 192) - 1)` microseconds.

  Multiply the counts by `1`. A nearest-rank `p` quantile takes rank `ceil(p * N)` (clamped to `1..N`) and interpolates linearly inside the selected bin; for most analysis you can approximate with the bin lower bound or midpoint.
- `SmallHist` (RSSI/SNR/busy): bins are uniform over the ranges above. Approximate value = `lo + (bin_index + bin_fraction) * span / bin_count`.

If the exact rollup percentile is not important, **skip the blobs** and compute directly from `probe_sample` / `link_sample`; those raw tables are complete for the dump's retention window and often easier to reason about.

## How to analyze

Suggested workflow for an LLM:

1. Determine the time span and sessions: `SELECT MIN(ts_utc_ms), MAX(ts_utc_ms) FROM probe_sample;` and inspect `session` / `route_epoch`.
2. Check route changes and verification first — a spike may be an interface switch or an unverified epoch, not a network failure.
3. For latency/loss/jitter, query `probe_sample` filtered by `target_role` and time range. Treat `outcome = 4` as missing data/gap; `outcome IN (1,2,3)` is lost; `outcome = 0` has `rtt_us`. Compare Gateway (`0`) and WAN (`1`) to separate local Wi-Fi/access-link problems from upstream/ISP problems.
4. Correlate with `link_sample` in the same time range: RSSI (`rssi_dbm`), disconnect (`connected = 0`), retry ratio (`retry_delta / tx_frames_delta`), PHY rates, `underlay_wifi = 1`.
5. Use `report.html` only for a quick human-facing view or for the precomputed score/incident methodology.

Useful example queries:

```sql
-- Gaps vs replies per hour and target
SELECT target_role,
       strftime('%Y-%m-%d %H:00', ts_utc_ms / 1000, 'unixepoch') AS hour_utc,
       SUM(outcome = 0) AS replies,
       SUM(outcome IN (1,2,3)) AS lost,
       SUM(outcome = 4) AS gaps,
       ROUND(AVG(CASE WHEN outcome = 0 THEN rtt_us / 1000.0 END), 2) AS avg_rtt_ms,
       ROUND(MAX(CASE WHEN outcome = 0 THEN rtt_us / 1000.0 END), 2) AS max_rtt_ms
FROM probe_sample
GROUP BY target_role, hour_utc
ORDER BY hour_utc, target_role;

-- Wi-Fi signal / retry summary per 10-minute bucket (raw link samples)
SELECT strftime('%Y-%m-%d %H:%M', (ts_utc_ms / 600000) * 600, 'unixepoch') AS bucket_utc,
       COUNT(*) AS samples,
       ROUND(AVG(rssi_dbm), 1) AS avg_rssi,
       SUM(connected = 0) AS disconnected,
       ROUND(1.0 * SUM(COALESCE(retry_delta, 0)) / NULLIF(SUM(COALESCE(tx_frames_delta, 0)), 0), 4) AS retry_ratio
FROM link_sample
WHERE underlay_wifi = 1
GROUP BY bucket_utc
ORDER BY bucket_utc;

-- Longest loss runs per target for a time range (outcome 1/2/3 only)
SELECT target_role, MAX(run_len) AS longest_loss_run
FROM (
  SELECT target_role,
         COUNT(*) AS run_len,
         MAX(ts_utc_ms) AS last_ts
  FROM (
    SELECT target_role, ts_utc_ms, outcome,
           SUM(CASE WHEN outcome IN (1,2,3) THEN 0 ELSE 1 END)
             OVER (PARTITION BY target_role ORDER BY ts_utc_ms, seq
                   ROWS UNBOUNDED PRECEDING) AS grp
    FROM probe_sample
    WHERE ts_utc_ms >= 0
  )
  WHERE outcome IN (1,2,3)
  GROUP BY target_role, grp
)
GROUP BY target_role;
```

## Caveats and data-quality notes

- **Not every metric is present on every platform.** Windows' public WLAN API usually does not expose SNR/noise, channel busy, or sometimes SSID/BSSID (location-gated). NULL means unavailable, not zero.
- **Gateway ICMP filtering**: a gateway may intentionally drop ICMP. The report detects a likely filtered gateway when it has no replies while the verified WAN target replies, and excludes gateway metrics from scoring. Do not automatically treat gateway-only loss as Wi-Fi failure.
- **WAN verification**: an epoch only becomes `verified = 1` after a WAN reply. Unverified periods are not scored as loss.
- **Gaps vs loss**: missing probe rows or `outcome = 4` mean the monitor did not get a measurement (paused, local error, skipped tick); they are not packet loss. Pausing intentionally leaves a gap.
- **Time zones**: all stored timestamps are UTC. Convert for display only.
- **Retention**: the database and dump only contain the rolling retention window at export time. History not exported before pruning is gone.
- **Privacy**: `link_sample` can contain SSID, BSSID, and interface names. Treat dumps as potentially sensitive local data.
- **Report HTML**: `report.html` is generated from the same data family at the last report refresh; its embedded JSON has 1-second timeline buckets for the most recent hour and 10-second buckets for the rest of the 24 h window. Its scores/aggregates are derived views — prefer raw tables for independent analysis.
