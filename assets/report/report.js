(() => {
  'use strict';
  const dataEl = document.getElementById('report-data');
  if (!dataEl) return;
  let data;
  try { data = JSON.parse(dataEl.textContent); } catch (e) { return; }
  const $ = (id) => document.getElementById(id);
  const el = (tag, cls, text) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (text !== undefined && text !== null) n.textContent = String(text);
    return n;
  };
  // A browser-saved copy (Firefox "Save Page As") contains the live rendered
  // DOM as well as the scripts. Clear JS-populated containers so reopening a
  // saved copy renders each section once instead of appending a second copy.
  for (const id of ['summary-cards', 'provenance', 'incidents', 'environment', 'method']) {
    const host = $(id);
    if (host) host.replaceChildren();
  }
  document.querySelectorAll('#charts .chart').forEach((host) => host.replaceChildren());
  const has = (arr) => Array.isArray(arr) && arr.some((v) => v !== null && v !== undefined && Number.isFinite(v));
  const num = (v, digits = 0) => (v === null || v === undefined || !Number.isFinite(v)) ? '--' : Number(v).toFixed(digits);
  const fmtMs = (us) => (us === null || us === undefined) ? '--' : (us / 1000).toFixed(us >= 100000 ? 0 : 1) + ' ms';
  const fmtPct = (v) => (v === null || v === undefined) ? '--' : Number(v).toFixed(v > 10 ? 1 : 2) + '%';
  const pad2 = (n) => String(n).padStart(2, '0');
  // All clock values use a fixed 24-hour format, independent of the browser locale.
  const fmtTime = (ms) => {
    const d = new Date(ms);
    return d.toLocaleDateString([], { month: 'short', day: 'numeric' }) + ', ' + pad2(d.getHours()) + ':' + pad2(d.getMinutes());
  };
  const fmtClock = (ms) => {
    const d = new Date(ms);
    return pad2(d.getHours()) + ':' + pad2(d.getMinutes()) + ':' + pad2(d.getSeconds());
  };
  // uPlot's built-in time axis uses 12-hour am/pm labels; override it with 24-hour ticks.
  function fmtAxis24h(u, splits) {
    const sx = u && u.scales ? u.scales.x : null;
    const span = sx && Number.isFinite(sx.min) && Number.isFinite(sx.max) ? sx.max - sx.min : FULL_SPAN_MS;
    const withSeconds = span <= 10 * 60 * 1000;
    let prevDate = null;
    return splits.map((v) => {
      if (v === null || v === undefined || !Number.isFinite(v)) return '';
      const d = new Date(v);
      const dateKey = d.getFullYear() + '-' + d.getMonth() + '-' + d.getDate();
      const clock = withSeconds ? fmtClock(v) : pad2(d.getHours()) + ':' + pad2(d.getMinutes());
      if (dateKey !== prevDate) {
        prevDate = dateKey;
        return d.toLocaleDateString([], { month: 'short', day: 'numeric' }) + '\n' + clock;
      }
      return clock;
    });
  }
  const gradeClass = (g) => 'grade-' + (g || 'unknown');
  const gradeLabel = (g) => ({ excellent: 'Excellent', good: 'Good', fair: 'Fair', poor: 'Poor', critical: 'Critical', unknown: 'No data' }[g] || 'No data');

  // Header -----------------------------------------------------------------
  const win = data.window || {};
  $('window-line').textContent = 'Rolling 24 hours · ' + fmtTime(win.from) + ' → ' + fmtTime(win.to) + ' (local time)';
  $('generated').textContent = 'Generated ' + fmtTime(data.generatedAt);
  $('schema-line').textContent = 'report schema v' + data.schema + ' · generation ' + data.generation;
  const liveChip = $('live-chip');
  const hosted = location.protocol === 'http:' || location.protocol === 'https:';
  if (!hosted) {
    liveChip.textContent = 'offline snapshot';
    liveChip.classList.remove('live', 'error');
  }

  // Summary cards ----------------------------------------------------------
  const cards = $('summary-cards');
  const summary = data.summary || {};
  const cur = summary.score || null;
  function card(label, value, detail, cls, valueCls) {
    const c = el('div', 'card ' + (cls || ''));
    c.append(el('div', 'label', label));
    c.append(el('div', 'value ' + (valueCls || ''), value));
    if (detail) c.append(el('div', 'detail', detail));
    cards.append(c);
  }
  if (cur && cur.value !== null && cur.value !== undefined) {
    card('Current score', num(cur.value, 1) + ' / 100',
      gradeLabel(cur.grade) + ' · ' + (cur.confidence || 'low') + ' confidence' + (cur.limited ? ' · limited' : ''),
      'score-card', gradeClass(cur.grade));
  } else {
    card('Current score', '--', cur ? (cur.state || 'warming up') : 'waiting for data', 'score-card', 'grade-unknown');
  }
  card('24h median score', num(summary.median24h, 1), summary.validPoints ? summary.validPoints + ' scored intervals' : 'no scored intervals');
  card('24h worst score', num(summary.worst24h, 1), fmtPct(summary.belowFairPct) + ' of scored time below Fair', '', summary.worst24h !== null && summary.worst24h < 55 ? 'grade-poor' : '');
  const wt = (summary.targets && summary.targets.wan) || {};
  const gt = (summary.targets && summary.targets.gateway) || {};
  card('WAN p99 RTT', wt.p99Ms === null || wt.p99Ms === undefined ? '--' : num(wt.p99Ms, 1) + ' ms',
    'p50 ' + num(wt.p50Ms, 1) + ' · p95 ' + num(wt.p95Ms, 1) + ' · p99.9 ' + num(wt.p999Ms, 1) + ' ms');
  card('Gateway p99 RTT', gt.p99Ms === null || gt.p99Ms === undefined ? '--' : num(gt.p99Ms, 1) + ' ms',
    'p50 ' + num(gt.p50Ms, 1) + ' · p95 ' + num(gt.p95Ms, 1) + ' ms');
  const worstLoss = Math.max(
    Number.isFinite(wt.lossPct) ? wt.lossPct : 0,
    Number.isFinite(gt.lossPct) ? gt.lossPct : 0
  );
  card('Packet loss', (wt.lossPct === null || wt.lossPct === undefined) && (gt.lossPct === null || gt.lossPct === undefined) ? '--' : fmtPct(worstLoss),
    'longest outage ' + num(Math.max(wt.longestOutageMs || 0, gt.longestOutageMs || 0) / 1000, 2) + ' s');
  const activeH = Number(summary.activeHours || 0);
  const activeText = activeH < 0.1 ? Math.round(activeH * 60) + ' min' : activeH.toFixed(1) + ' h';
  let coveredText = '--';
  if (summary.coveredPct !== null && summary.coveredPct !== undefined) {
    const cp = Number(summary.coveredPct);
    coveredText = cp > 0 && cp < 1 ? cp.toFixed(1) + '%' : cp.toFixed(0) + '%';
  }
  card('Active coverage', activeText, coveredText + ' of window has a score');

  // Provenance -------------------------------------------------------------
  const prov = $('provenance');
  (data.provenance || []).forEach((p) => {
    const b = el('span', 'badge ' + (p.badge || 'unavailable'));
    b.append(el('b', '', p.metric));
    b.append(document.createTextNode(' ' + (p.badge || '') + (p.reason ? ' — ' + p.reason : '')));
    b.title = p.reason || '';
    prov.append(b);
  });

  // Charts -----------------------------------------------------------------
  const T = (data.timeline && data.timeline.t) || [];
  const TL = data.timeline || {};
  const GW = TL.gw || {};
  const WAN = TL.wan || {};
  const LK = TL.link || {};
  const charts = [];
  const sync = (window.uPlot && uPlot.sync) ? uPlot.sync('nq-report') : null;
  // uPlot expects cursor.sync = { key }, where key comes from the SyncPubSub returned by uPlot.sync().
  const tMin = T.length ? T[0] : 0;
  const tMax = T.length ? T[T.length - 1] : 1;
  const FULL_SPAN_MS = Math.max(1, tMax - tMin);
  const BUCKET_MS = Number(TL.bucketMs) > 0 ? Number(TL.bucketMs) : 10000;
  const FINE_BUCKET_MS = Number(TL.fineBucketMs) > 0 ? Number(TL.fineBucketMs) : BUCKET_MS;
  const MIN_ZOOM_SPAN_MS = FINE_BUCKET_MS; // 1-second buckets cover the most recent hour
  const DEFAULT_VIEW_SPAN_MS = 5 * 60 * 1000; // open on the most recent 5 minutes; zoom out for more
  // Authoritative visible x-range. uPlot applies setScale() in a microtask, so reading
  // u.scales.x during a burst of wheel events can lag behind; this stays current.
  let viewMin = Math.max(tMin, tMax - DEFAULT_VIEW_SPAN_MS);
  let viewMax = tMax;
  const defaultMin = viewMin;
  const defaultMax = viewMax;

  function applyRange(min, max) {
    viewMin = min;
    viewMax = max;
    charts.forEach((u) => { try { u.setScale('x', { min, max }); } catch (e) {} });
  }

  function clampRange(min, max) {
    let span = Math.min(FULL_SPAN_MS, Math.max(MIN_ZOOM_SPAN_MS, max - min));
    if (!Number.isFinite(span) || span >= FULL_SPAN_MS - 0.5) return { min: tMin, max: tMax };
    let lo = Number.isFinite(min) ? min : tMin;
    if (lo < tMin) lo = tMin;
    if (lo + span > tMax) lo = tMax - span;
    if (lo < tMin) lo = tMin;
    return { min: lo, max: lo + span };
  }

  // Wheel zoom on the plot area: anchor under the pointer, apply to every synced chart.
  // Plain wheel zooms; Ctrl/Meta/Alt+wheel keeps its browser/page meaning.
  function attachWheelZoom(u) {
    if (!u || !u.over) return;
    u.over.addEventListener('wheel', (ev) => {
      if (!T.length || FULL_SPAN_MS <= MIN_ZOOM_SPAN_MS) return;
      if (ev.ctrlKey || ev.metaKey || ev.altKey) return;
      let d = ev.deltaY;
      if (ev.deltaMode === 1) d *= 16;
      else if (ev.deltaMode === 2) d *= 400;
      if (!Number.isFinite(d) || d === 0) return;
      const curMin = viewMin;
      const curMax = viewMax;
      const curSpan = Math.max(1, curMax - curMin);
      // At full extent, wheel-down should scroll the page rather than being swallowed by the chart.
      if (curSpan >= FULL_SPAN_MS - 1 && d > 0) return;
      const rect = u.over.getBoundingClientRect();
      const frac = rect.width > 0 ? Math.min(1, Math.max(0, (ev.clientX - rect.left) / rect.width)) : 0.5;
      const anchor = curMin + frac * curSpan;
      const clampedD = Math.max(-400, Math.min(400, d));
      const factor = Math.exp(clampedD * 0.0018); // wheel up (negative) zooms in, wheel down zooms out
      let newSpan = curSpan * factor;
      if (newSpan < MIN_ZOOM_SPAN_MS) newSpan = MIN_ZOOM_SPAN_MS;
      if (newSpan > FULL_SPAN_MS) newSpan = FULL_SPAN_MS;
      if (Math.abs(newSpan - curSpan) < 0.5) { ev.preventDefault(); return; }
      const ratio = newSpan / curSpan;
      const rawMin = anchor - (anchor - curMin) * ratio;
      const r = clampRange(rawMin, rawMin + newSpan);
      ev.preventDefault();
      applyRange(r.min, r.max);
    }, { passive: false });
  }

  function line(label, values, color, extra) {
    return Object.assign({
      label, stroke: color, width: 1.6, spanGaps: false,
      points: { show: false }, paths: uPlot.paths.linear ? uPlot.paths.linear() : undefined,
    }, extra || {}, { label, stroke: color });
  }
  function makeChart(id, seriesDefs, opts) {
    const host = $(id);
    if (!host) return null;
    const live = seriesDefs.filter((s) => has(s.values));
    if (!live.length || !T.length) {
      host.append(el('div', 'empty', 'No data available in this window.'));
      return null;
    }
    const cfg = opts || {};
    const height = cfg.height || 190;
    const width = Math.max(320, host.clientWidth || 900);
    const axisCommon = { stroke: '#7f93ad', grid: { stroke: '#1b293b', width: 1 }, ticks: { stroke: '#2a3c55', width: 1, size: 4 }, font: '11px "Segoe UI", sans-serif' };
    const xAxis = Object.assign({}, axisCommon, { values: fmtAxis24h });
    const yFmt = cfg.yFmt || ((v) => (v === null || v === undefined ? '' : Number(v).toFixed(v >= 100 ? 0 : 1)));
    const yAxis = Object.assign({}, axisCommon, { size: 52, values: (u, splits) => splits.map((v) => v === null || v === undefined ? '' : yFmt(v)) });
    if (cfg.yRange) yAxis.range = cfg.yRange;
    if (cfg.y2) {
      const y2 = Object.assign({}, axisCommon, { side: 1, size: 46, grid: { show: false }, values: (u, splits) => splits.map((v) => yFmt(v)) });
      if (cfg.y2.range) y2.range = cfg.y2.range;
      yAxis.scales = undefined;
    }
    const series = [{
      label: 'Time', value: (u, v) => v === null || v === undefined ? '--' : fmtTime(v),
    }].concat(live.map((s) => line(s.label, s.values, s.color, s.extra)));
    const plotData = [T].concat(live.map((s) => s.values));
    if (cfg.y2 && cfg.y2.seriesLabel) {
      // uPlot second y scale must be declared on the series itself.
      const idx = live.findIndex((s) => s.label === cfg.y2.seriesLabel);
      if (idx >= 0) series[idx + 1].scale = 'y2';
    }
    const scales = { x: { time: true } };
    if (tMax > tMin) {
      scales.x.min = viewMin;
      scales.x.max = viewMax;
    }
    if (cfg.yRange || cfg.y2) {
      scales.y = { range: cfg.yRange || undefined };
    }
    if (cfg.y2) {
      scales.y2 = { range: cfg.y2.range || undefined };
    }
    // Clean undefined range keys (uPlot expects functions or [min,max]).
    if (scales.y) { const r = scales.y.range; if (!Array.isArray(r) && typeof r !== 'function') delete scales.y.range; }
    if (scales.y2) { const r = scales.y2.range; if (!Array.isArray(r) && typeof r !== 'function') delete scales.y2.range; }
    const opt = {
      ms: 1,
      width, height,
      scales,
      series,
      axes: [xAxis, yAxis].concat(cfg.y2 ? [Object.assign({}, axisCommon, { side: 1, size: 46, grid: { show: false }, values: (u, splits) => splits.map((v) => yFmt(v)) })] : []),
      cursor: { drag: { x: true, y: false, setScale: true }, points: { show: false } },
      legend: { show: true, live: true },
      select: { show: false },
      padding: [8, 8, 0, 0],
      hooks: {
        // Keep the wheel handler's range current when a drag-zoom changes uPlot's x scale.
        setScale: [(u, key) => {
          if (key && key !== 'x') return;
          const sx = u.scales.x;
          if (sx && Number.isFinite(sx.min) && Number.isFinite(sx.max) && sx.max > sx.min) {
            viewMin = sx.min;
            viewMax = sx.max;
          }
        }],
      },
    };
    if (sync) opt.cursor.sync = { key: sync.key, setSeries: false };
    try {
      const u = new uPlot(opt, plotData, host);
      charts.push(u);
      attachWheelZoom(u);
      return u;
    } catch (e) {
      host.append(el('div', 'empty', 'Chart could not be rendered: ' + e.message));
      return null;
    }
  }
  if (T.length) {
    $('chart-empty').hidden = has(TL.score);
    makeChart('chart-score', [{ label: 'Net quality score', values: TL.score || [], color: '#34d399' }], {
      height: 180,
      yRange: [0, 100],
      yFmt: (v) => Number(v).toFixed(0),
    });
    makeChart('chart-rtt', [
      { label: 'GW p50', values: GW.p50 || [], color: '#38bdf8' },
      { label: 'GW p99', values: GW.p99 || [], color: '#0284c7', extra: { dash: [5, 3] } },
      { label: 'WAN p50', values: WAN.p50 || [], color: '#fbbf24' },
      { label: 'WAN p95', values: WAN.p95 || [], color: '#fb923c' },
      { label: 'WAN p99', values: WAN.p99 || [], color: '#f87171' },
      { label: 'WAN p99.9', values: WAN.p999 || [], color: '#e879f9', extra: { dash: [4, 4] } },
    ], { height: 240, yFmt: (v) => Number(v).toFixed(0) });
    makeChart('chart-jitter', [
      { label: 'GW tail jitter p95', values: GW.tailJitter || [], color: '#38bdf8' },
      { label: 'WAN tail jitter p95', values: WAN.tailJitter || [], color: '#f87171' },
      { label: 'GW RFC3550', values: GW.rfcJitter || [], color: '#818cf8', extra: { dash: [5, 3] } },
      { label: 'WAN RFC3550', values: WAN.rfcJitter || [], color: '#fbbf24', extra: { dash: [5, 3] } },
    ], { height: 190, yFmt: (v) => Number(v).toFixed(v >= 10 ? 0 : 1) });
    makeChart('chart-loss', [
      { label: 'Gateway loss %', values: GW.lossPct || [], color: '#38bdf8' },
      { label: 'WAN loss %', values: WAN.lossPct || [], color: '#f87171' },
    ], { height: 160, yFmt: (v) => Number(v).toFixed(v >= 10 ? 0 : 2) });
    makeChart('chart-outage', [
      { label: 'Gateway outage s', values: GW.maxOutageMs ? GW.maxOutageMs.map((v) => v === null ? null : v / 1000) : [], color: '#38bdf8' },
      { label: 'WAN outage s', values: WAN.maxOutageMs ? WAN.maxOutageMs.map((v) => v === null ? null : v / 1000) : [], color: '#f87171' },
    ], { height: 160, yFmt: (v) => Number(v).toFixed(v >= 10 ? 0 : 1) + 's' });
    const sigSeries = [{ label: 'RSSI dBm', values: LK.rssi || [], color: '#34d399' }];
    const hasSnr = has(LK.snr);
    if (hasSnr) sigSeries.push({ label: 'SNR dB', values: LK.snr, color: '#22d3ee', extra: { scale: 'y2' } });
    makeChart('chart-signal', sigSeries, hasSnr
      ? { height: 170, yFmt: (v) => Number(v).toFixed(0), y2: { seriesLabel: 'SNR dB' } }
      : { height: 170, yFmt: (v) => Number(v).toFixed(0) });
    makeChart('chart-retry', [
      { label: 'Retry %', values: LK.retryPct || [], color: '#fb923c' },
      { label: 'Channel busy %', values: LK.busyPct || [], color: '#a78bfa' },
    ], { height: 150, yFmt: (v) => Number(v).toFixed(0) + '%' });
    makeChart('chart-rate', [
      { label: 'TX PHY Mbps', values: LK.txRateKbps ? LK.txRateKbps.map((v) => v === null ? null : v / 1000) : [], color: '#60a5fa' },
      { label: 'RX PHY Mbps', values: LK.rxRateKbps ? LK.rxRateKbps.map((v) => v === null ? null : v / 1000) : [], color: '#a78bfa' },
    ], { height: 150, yFmt: (v) => Number(v).toFixed(0) });
  } else {
    $('chart-empty').hidden = false;
  }
  function zoomTo(start, end) {
    const r = clampRange(start, end);
    applyRange(r.min, r.max);
    const first = $('chart-score');
    if (first && first.scrollIntoView) first.scrollIntoView({ behavior: 'smooth', block: 'start' });
  }
  const chartsRoot = $('charts');
  if (chartsRoot) {
    chartsRoot.addEventListener('dblclick', () => applyRange(defaultMin, defaultMax));
  }

  // Incidents --------------------------------------------------------------
  const incHost = $('incidents');
  const incidents = data.incidents || [];
  if (!incidents.length) {
    incHost.append(el('div', 'empty', 'No bad windows crossed the incident thresholds in this window.'));
  }
  incidents.forEach((inc) => {
    const box = el('div', 'incident');
    const head = el('div', 'incident-head');
    head.append(el('div', 'incident-title', inc.title || 'Bad window'));
    head.append(el('div', 'incident-time', fmtTime(inc.start) + ' → ' + fmtTime(inc.end) + ' · ' + num(inc.durationSec, 0) + ' s'));
    head.append(el('div', 'incident-sev', 'severity ' + num(inc.severity, 0)));
    head.append(el('div', 'incident-time', 'worst score ' + (inc.worstScore === null || inc.worstScore === undefined ? '--' : num(inc.worstScore, 1))));
    box.append(head);
    const causes = el('div', 'incident-causes');
    (inc.causes || []).forEach((c) => causes.append(el('span', 'cause', c)));
    box.append(causes);
    const body = el('div', 'incident-body');
    const left = el('div');
    const canvas = el('canvas', 'sparkline');
    canvas.width = 1000; canvas.height = 110;
    left.append(canvas);
    const stats = el('div', 'incident-stats');
    function stat(label, value) {
      const s = el('span'); s.append(document.createTextNode(label + ' ')); s.append(el('b', '', value)); stats.append(s);
    }
    stat('WAN peak RTT', inc.peakWanRttMs === null || inc.peakWanRttMs === undefined ? '--' : num(inc.peakWanRttMs, 1) + ' ms');
    stat('GW peak RTT', inc.peakGwRttMs === null || inc.peakGwRttMs === undefined ? '--' : num(inc.peakGwRttMs, 1) + ' ms');
    stat('Max loss', inc.maxLossPct === null || inc.maxLossPct === undefined ? '--' : fmtPct(inc.maxLossPct));
    stat('Outage', num(inc.outageSec || 0, 2) + ' s');
    stat('Min RSSI', inc.minRssiDbm === null || inc.minRssiDbm === undefined ? '--' : num(inc.minRssiDbm, 0) + ' dBm');
    stat('Max retry', inc.maxRetryPct === null || inc.maxRetryPct === undefined ? '--' : fmtPct(inc.maxRetryPct));
    left.append(stats);
    body.append(left);
    const btn = el('button', 'btn', 'Zoom timeline');
    btn.type = 'button';
    btn.addEventListener('click', () => zoomTo(inc.start, inc.end));
    body.append(btn);
    box.append(body);
    incHost.append(box);
    try { drawSparkline(canvas, inc.slices || {}); } catch (e) {}
  });

  function drawSparkline(canvas, slices) {
    const ctx = canvas.getContext('2d');
    const W = canvas.width, H = canvas.height;
    const t = slices.t || [];
    if (!t.length) return;
    ctx.clearRect(0, 0, W, H);
    ctx.fillStyle = '#0b121c'; ctx.fillRect(0, 0, W, H);
    const pad = 10;
    const t0 = t[0], t1 = t[t.length - 1] || t0 + 1;
    const x = (v) => pad + (t1 === t0 ? 0 : (v - t0) / (t1 - t0)) * (W - pad * 2);
    const wan = slices.wanRttMs || [], gw = slices.gwRttMs || [];
    let maxR = 1;
    [wan, gw].forEach((a) => a.forEach((v) => { if (Number.isFinite(v) && v > maxR) maxR = v; }));
    const y = (v) => H - pad - (v / maxR) * (H - pad * 2);
    function drawLine(arr, color) {
      ctx.beginPath(); ctx.strokeStyle = color; ctx.lineWidth = 2;
      let started = false;
      for (let i = 0; i < arr.length; i++) {
        const v = arr[i];
        if (v === null || v === undefined || !Number.isFinite(v)) { started = false; continue; }
        if (!started) { ctx.moveTo(x(t[i]), y(v)); started = true; } else { ctx.lineTo(x(t[i]), y(v)); }
      }
      ctx.stroke();
    }
    drawLine(gw, '#38bdf8');
    drawLine(wan, '#f87171');
    const lostWan = slices.wanLost || [], lostGw = slices.gwLost || [];
    for (let i = 0; i < t.length; i++) {
      if ((lostWan[i] || 0) + (lostGw[i] || 0) > 0) {
        ctx.fillStyle = 'rgba(248,113,113,0.55)';
        const px = x(t[i]);
        ctx.fillRect(px - 1, H - 16, 2, 12);
      }
    }
    ctx.fillStyle = '#8da0bb'; ctx.font = '16px Segoe UI, sans-serif';
    ctx.fillText('RTT: gateway', pad + 4, 20); ctx.fillStyle = '#f87171'; ctx.fillText('WAN', pad + 122, 20);
    ctx.fillStyle = '#8da0bb'; ctx.fillText('max ' + maxR.toFixed(1) + ' ms · red ticks = loss', W - 250, 20);
  }

  // Environment ------------------------------------------------------------
  const env = $('environment');
  const link = data.link || {};
  const curLink = link.current || {};
  function envBox(title, rows, notice) {
    const b = el('div', 'env-box');
    b.append(el('h3', '', title));
    const dl = el('dl', 'kv');
    rows.forEach(([k, v]) => { dl.append(el('dt', '', k)); dl.append(el('dd', '', v === null || v === undefined || v === '' ? '--' : v)); });
    b.append(dl);
    if (notice) { b.append(el('div', 'notice ' + (notice.bad ? 'bad' : ''), notice.text)); }
    env.append(b);
  }
  const underlay = link.underlayWifi;
  envBox('Active egress', [
    ['Route', link.routeText || '--'],
    ['Underlay', underlay ? 'Wi-Fi' : 'Not Wi-Fi / unknown'],
    ['WAN target', data.targets && data.targets.find((t) => t.role === 'wan') ? data.targets.find((t) => t.role === 'wan').addr : '--'],
    ['Route epochs', data.summary && data.summary.routeEpochs !== undefined ? data.summary.routeEpochs : '--'],
  ], underlay ? null : { text: 'Wi-Fi link metrics are excluded from the score while Wi-Fi is not the egress underlay (Ethernet, VPN, or unknown underlay).' });
  envBox('Wi-Fi association', [
    ['SSID', curLink.ssid],
    ['BSSID', curLink.bssid],
    ['Band / channel', curLink.band ? curLink.band + ' GHz' + (curLink.channel ? ' · ch ' + curLink.channel : '') : null],
    ['Width', curLink.widthMhz ? curLink.widthMhz + ' MHz' : null],
    ['PHY', curLink.phyType],
    ['Source', curLink.source || 'wlanapi'],
  ], (curLink.ssid === null || curLink.ssid === undefined) ? { text: 'SSID/BSSID are unavailable. Windows 11 may require precise-location permission for identity fields; realtime RSSI/rates do not need it on supported builds.' } : null);
  envBox('Signals & limits', [
    ['RSSI', curLink.rssiDbm === null || curLink.rssiDbm === undefined ? null : num(curLink.rssiDbm, 0) + ' dBm'],
    ['SNR / noise', curLink.snrDb === null || curLink.snrDb === undefined ? 'Unavailable natively' : num(curLink.snrDb, 1) + ' dB'],
    ['Retry counters', curLink.retryAvailable ? 'Derived from PHY counters' : 'Unavailable / unsupported'],
    ['Channel busy', curLink.busyPct === null || curLink.busyPct === undefined ? 'Unavailable natively' : fmtPct(curLink.busyPct)],
  ]);
  (data.notes || []).forEach((n) => { const d = el('div', 'notice', n); env.append(d); });

  // Method -----------------------------------------------------------------
  const method = data.method || {};
  const methodHost = $('method');
  if (method.rows && method.rows.length) {
    const table = el('table', 'method-table');
    const thead = el('thead'); const hr = el('tr');
    ['Component', 'Weight', 'Good', 'Bad', 'What is measured'].forEach((h, i) => hr.append(el('th', i === 1 ? 'num' : '', h)));
    thead.append(hr); table.append(thead);
    const tb = el('tbody');
    method.rows.forEach((r) => {
      const tr = el('tr');
      tr.append(el('td', '', r.name));
      tr.append(el('td', 'num', r.weight));
      tr.append(el('td', '', r.good));
      tr.append(el('td', '', r.bad));
      tr.append(el('td', '', r.note));
      tb.append(tr);
    });
    table.append(tb); methodHost.append(table);
  }
  if (method.explanation) methodHost.append(el('p', 'hint', method.explanation));
  if (method.caps && method.caps.length) {
    const ul = el('ul', 'hint');
    method.caps.forEach((c) => ul.append(el('li', '', c)));
    methodHost.append(ul);
  }
  const details = el('details');
  details.append(el('summary', '', 'Component breakdown for the current score'));
  const dl = el('dl', 'kv');
  if (cur && cur.components) {
    cur.components.forEach((c) => {
      dl.append(el('dt', '', c.id));
      dl.append(el('dd', '', c.applicable ? ((c.health === null || c.health === undefined ? 'n/a' : 'health ' + Number(c.health).toFixed(2)) + ' · weight ' + c.weight + ' · raw ' + (c.value === null || c.value === undefined ? '--' : Number(c.value).toFixed(2) + ' ' + c.unit)) : 'not applicable'));
    });
  }
  details.append(dl); methodHost.append(details);

  // Live reload for hosted reports -----------------------------------------
  if (hosted) {
    liveChip.textContent = 'live · auto-refresh';
    liveChip.classList.add('live');
    let failed = 0;
    async function pollVersion() {
      if (document.visibilityState !== 'visible') return;
      try {
        const res = await fetch('api/version', { cache: 'no-store' });
        if (!res.ok) throw new Error('http ' + res.status);
        const v = await res.json();
        failed = 0;
        liveChip.textContent = 'live · auto-refresh'; liveChip.classList.remove('error'); liveChip.classList.add('live');
        if (v.generation !== data.generation) location.reload();
      } catch (e) {
        failed += 1;
        if (failed >= 1) {
          liveChip.textContent = 'server unavailable — showing last report';
          liveChip.classList.remove('live'); liveChip.classList.add('error');
        }
      }
    }
    setInterval(pollVersion, 60000);
    document.addEventListener('visibilitychange', () => { if (document.visibilityState === 'visible') pollVersion(); });
  }
})();
