"use strict";

// The archive is newest first within each tier. Saved run links take priority.
function selectRun(archive, params) {
  const run = params.get("run"), tier = params.get("tier");
  return archive.find(r => r.run === run) || archive.find(r => r.tier === tier) || archive[0];
}

// Aggregate commands within a round before computing either a time or a ratio.
function quantile(values, fraction = .5) {
  const sorted = [...values].sort((a, b) => a - b);
  const index = (sorted.length - 1) * fraction;
  const low = Math.floor(index);
  return sorted[low] + (sorted[Math.ceil(index)] - sorted[low]) * (index - low);
}
function measure(row, name, kind) {
  if (row.status !== "ok") return;
  const samples = row.samples;
  if (name === "combined" || name === "pair") {
    if (kind === "disk") return;
    const [a, b] = name === "pair" ? ["cold", "switch"] : ["fresh", "first"];
    const x = samples[a]?.[kind], y = samples[b]?.[kind];
    if (Number.isFinite(x) && Number.isFinite(y)) return x + y;
    return;
  }
  return samples[name]?.[kind];
}
function series(job, tool, name, kind, reference = "cargo") {
  const rows = job.rows.filter(r => r.tool === tool).sort((a, b) => a.round - b.round);
  const values = rows.map(r => measure(r, name, kind));
  const base = new Map(job.rows.filter(r => r.tool === reference).map(r => [r.round, measure(r, name, kind)]));
  const paired = rows.map(r => base.get(r.round));
  const complete = values.length > 0 && values.length === base.size &&
    [...values, ...paired].every(v => Number.isFinite(v) && v >= 0);
  const result = {tool, rows, values, complete};
  if (complete) {
    result.median = quantile(values);
    result.low = quantile(values, .25);
    result.high = quantile(values, .75);
    if (!values.includes(0)) result.ratio = quantile(values.map((v, i) => paired[i] / v));
    result.saved = quantile(values.map((v, i) => paired[i] - v));
  }
  return result;
}

// Keep log scales local to a chart. Include every observed point and give
// nearly identical values a little room. Zero has no logarithm.
function chartScale(values, logarithmic, factor = 1) {
  const min = Math.min(...values) / factor, max = Math.max(...values) / factor;
  const log = logarithmic && min > 0;
  let position, labels = [];
  if (log) {
    const start = Math.log10(min), end = Math.log10(max);
    const pad = Math.max(.08, (end - start) * .06);
    const span = end - start + 2 * pad;
    position = x => 100 * (Math.log10(x) - start + pad) / span;
    // Prefer powers of ten, then fill gaps with well-spaced subdivisions.
    for (const multiple of [1, 2, 5, 3, 4, 6, 8, 7, 9]) {
      for (let e = Math.floor(start - pad); e <= Math.floor(end + pad); e++) {
        const value = multiple * 10 ** e;
        const at = position(value);
        if (at >= 3 && at <= 97 && labels.every(x => Math.abs(position(x) - at) >= 21)) {
          labels.push(value);
        }
      }
    }
    if (labels.length < 2) {
      labels = [.12, .5, .88].map(t => 10 ** (start - pad + span * t));
    }
    labels.sort((a, b) => a - b);
  } else {
    const target = (max || 1) / 4;
    const power = 10 ** Math.floor(Math.log10(target));
    const step = [1, 2, 2.5, 5, 10].find(v => v * power >= target) * power;
    const count = Math.ceil((max || 1) / step);
    position = x => 100 * x / (step * count);
    labels = Array.from({length: count + 1}, (_, i) => i * step);
  }
  const ticks = labels.map(x => ({
    label: x.toLocaleString("en-US", {maximumSignificantDigits: 3}),
    position: position(x) + "%",
  }));
  return {ticks, log, percent: value => position(value / factor) + "%"};
}

// The workload list is always a CPU comparison, even when inspecting
// elapsed time or disk usage in a detail view.
function cpuRatio(job, name, baseline, candidate) {
  return series(job, candidate, name, "cpu", baseline).ratio;
}
