"use strict";
const test = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const vm = require("node:vm");
const context = {};
vm.runInNewContext(fs.readFileSync(__dirname + "/chart.js", "utf8"), context);
const {chartScale, cpuRatio, selectRun, series} = context;

test("weekly links follow the latest comparison and saved run links stay pinned", () => {
  const quick = {tier: "quick", run: "21"};
  const weekly = {tier: "weekly", run: "20"};
  const earlier = {tier: "weekly", run: "9"};
  const archive = [quick, weekly, earlier];
  const choose = query => selectRun(archive, new URLSearchParams(query));
  assert.equal(choose("tier=weekly"), weekly);
  assert.equal(choose("tier=quick"), quick);
  assert.equal(choose("run=9"), earlier);
  assert.equal(choose("run=21&tier=weekly"), quick);
  assert.equal(choose("run=missing&tier=weekly"), weekly);
  assert.equal(choose(""), quick);
  assert.equal(selectRun([quick], new URLSearchParams("tier=weekly")), quick);
});

function fixture() {
  const rows = [];
  const totals = {
    cargo: [[1, 9], [19, 1], [9, 81]],
    local: [[2, 8], [39, 1], [2, 28]],
  };
  for (const [tool, values] of Object.entries(totals)) {
    for (const [i, [a, b]] of values.entries()) {
      const fresh = {cpu: a, wall: tool === "cargo" ? 1 : 3, disk: 1024};
      const first = {cpu: b, wall: 1};
      rows.push({tool, round: i + 1, status: "ok", samples: {fresh, first, cold: fresh, switch: first}});
    }
  }
  rows.unshift(rows.pop());
  return {rows};
}

test("sidebar uses CPU medians of paired round ratios for both kinds of command sum", () => {
  const job = fixture();
  for (const phase of ["combined", "pair"]) {
    assert.equal(series(job, "local", phase, "cpu").median, 30);
    assert.equal(series(job, "cargo", phase, "cpu").median, 20);
    assert.equal(cpuRatio(job, phase, "cargo", "local"), 1);
    assert.equal(series(job, "local", phase, "wall").ratio, .5);
    assert.equal(series(job, "local", phase, "disk").complete, false);
  }
});

test("missing configurations and excluded rounds do not produce an improvement factor", () => {
  const job = fixture();
  assert.equal(cpuRatio(job, "combined", "cargo", "absent"), undefined);
  job.rows[0].status = "invalid";
  assert.equal(cpuRatio(job, "combined", "cargo", "local"), undefined);
  job.rows.shift();
  assert.equal(cpuRatio(job, "combined", "cargo", "local"), undefined);
  assert.equal(cpuRatio(job, "combined", "local", "cargo"), undefined);
});

test("equal ratios have equal spacing only on logarithmic axes", () => {
  const values = [.001, .01, .1, 1, 10];
  const log = chartScale(values, true);
  const positions = values.map(x => parseFloat(log.percent(x)));
  const spacing = positions[1] - positions[0];
  assert.ok(spacing > 0);
  positions.forEach((x, i) => assert.ok(Math.abs(x - positions[0] - i * spacing) < 1e-10));
  const linear = chartScale(values, false);
  assert.equal(linear.percent(0), "0%");
  assert.equal(parseFloat(linear.percent(5)) * 2, parseFloat(linear.percent(10)));
});

test("narrow ranges, zeroes and disk units have finite readable ticks", () => {
  for (const values of [[.01], [.99, 1, 1.001], [0, 0], [0, .01], [.0001, 10000]]) {
    const scale = chartScale(values, true);
    assert.equal(scale.log, !values.includes(0));
    assert.ok(scale.ticks.length >= 2);
    const ticks = scale.ticks.map(t => parseFloat(t.position));
    ticks.forEach((t, i) => assert.ok(t >= 0 && t <= 100 && (!i || t - ticks[i - 1] >= 20)));
    for (const value of values) {
      const x = parseFloat(scale.percent(value));
      assert.ok(x >= 0 && x <= 100);
    }
  }
  const mib = 1024 * 1024;
  const disk = chartScale([mib, 4 * mib], false, mib);
  assert.equal(disk.percent(mib), "25%");
  assert.equal(disk.ticks.at(-1).label, "4");
});
