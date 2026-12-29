"use strict";
const {history: archive, tools} = JSON.parse(document.getElementById("data").textContent);
const get = id => document.getElementById(id);
const repo = "https://github.com/pveierland/cargo";
const phases = {
  combined: "New worktree + first edit", cold: "Cold build", fresh: "New worktree",
  first: "First edit", second: "Second edit", revert: "Revert", noop: "No change",
  parallel_edit: "Concurrent edits", parallel_revert: "Concurrent reverts",
};
function reuse(j) { return ["build-check", "check-build", "build-test"].includes(j.case); }
function phaseNames(j) {
  if (!reuse(j)) return phases;
  if (j.case === "build-test") return {
    pair: "Build + test --no-run", cold: "Cold build", switch: "Compile tests after build",
    build_again: "Build again", edit_test: "Compile tests after edit",
    edit_build: "Build same edit", repeat_build: "Repeat build",
  };
  const buildFirst = j.case === "build-check";
  return {
    pair: buildFirst ? "Build + check" : "Check + build",
    cold: buildFirst ? "Cold build" : "Cold check",
    switch: buildFirst ? "Check after build" : "Build after check",
    check_again: "Check again", edit_check: "Check after edit",
    edit_build: "Build same edit", repeat_build: "Repeat build",
  };
}
const metrics = {wall: "Wall time", cpu: "CPU time", disk: "Disk space"};
const params = new URLSearchParams(location.hash.slice(1));
let run = archive.find(r => r.run === params.get("run")) || archive[0];
let job = run.jobs.find(j => key(j) === params.get("job")) || run.jobs[0];
let phase = params.get("phase");
let metric = Object.hasOwn(metrics, params.get("metric")) ? params.get("metric") : "wall";
let sortBy = ["median", "ratio"].includes(params.get("sort")) ? params.get("sort") : "name";
let descending = params.get("order") === "desc";
const pairs = [
  ["cargo", "casita"], ["casita", "virtual"], ["cargo", "virtual"], ["replay", "receipt"],
];
const short = {cargo: "Cargo", casita: "Casita", virtual: "Virtual", replay: "Graph", receipt: "Verified"};
let pair = params.get("pair");
let baseline, candidate;

function key(j) { return j.project + "-" + j.case; }
function project(j) {
  return j.project === "worktree-stress" ? "Stress, " + j.case + " workers" : j.project;
}
function label(j) {
  if (j.case === "build-test") return project(j) + " · build → test --no-run";
  if (reuse(j)) return project(j) + " · " + j.case.replace("-", " → ");
  if (j.case === "repeat") return "Repeated library checks";
  if (j.project === "path-generator") return "Path-sensitive generator";
  return project(j) + ({release: ", release build", check: ", workspace check"}[j.case] || "");
}
function unit() { return metric === "disk" ? "MiB" : "s"; }
function signed(text) { return text.replace("-", "−"); }
function format(value) {
  return signed(metric === "disk"
    ? (value / 1048576).toLocaleString("en-US", {minimumFractionDigits: 1, maximumFractionDigits: 1})
    : value.toFixed(3));
}
function ratioName(tool = "tool") { return metric === "wall" ? "Speedup" : "Cargo / " + tool; }
function times(ratio) { return ratio.toFixed(2) + "×"; }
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
function series(j, tool, name, kind, reference = "cargo") {
  const rows = j.rows.filter(r => r.tool === tool).sort((a, b) => a.round - b.round);
  const values = rows.map(r => measure(r, name, kind));
  const complete = values.length > 0 && values.every(Number.isFinite);
  const result = {tool, rows, values, complete};
  if (complete) {
    const base = new Map(j.rows.filter(r => r.tool === reference).map(r => [r.round, measure(r, name, kind)]));
    const paired = rows.map(r => base.get(r.round));
    result.median = quantile(values);
    result.low = quantile(values, .25);
    result.high = quantile(values, .75);
    result.ratio = quantile(values.map((v, i) => paired[i] / v));
    result.saved = quantile(values.map((v, i) => paired[i] - v));
  }
  return result;
}
function groups() {
  const all = [...new Set(job.rows.map(r => r.tool))].map(t => series(job, t, phase, metric));
  return all.sort((a, b) => {
    const name = tools[a.tool].localeCompare(tools[b.tool], "en", {sensitivity: "base"});
    if (sortBy === "name") return descending ? -name : name;
    // Keep unavailable results last in both directions and break ties by name.
    if (a.complete !== b.complete) return a.complete ? -1 : 1;
    if (!a.complete || a[sortBy] === b[sortBy]) return name;
    return descending ? b[sortBy] - a[sortBy] : a[sortBy] - b[sortBy];
  });
}
function available() {
  const row = job.rows.find(r => r.tool === "cargo");
  return Object.entries(phaseNames(job)).filter(([k]) =>
    (!reuse(job) || metric !== "disk" || k === "cold" || k === "switch") && Number.isFinite(measure(row, k, metric)));
}
function settle() {
  const names = available().map(([k]) => k);
  if (!names.includes(phase) && job.case === "repeat" && names.includes("noop")) phase = "noop";
  if (!names.includes(phase)) phase = metric === "disk" && names.includes("fresh") ? "fresh" : names[0];
  const choices = pairs.filter(([a, b]) => [a, b].every(t => job.rows.some(r => r.tool === t)));
  const selected = choices.find(p => p.join("-") === pair) || choices[0];
  [baseline, candidate] = selected;
  pair = selected.join("-");
  options("pair", choices.map(([a, b]) => [a + "-" + b, short[a] + " vs " + short[b]]),
    pair, value => { pair = value; });
}

// Published measurements and messages are data. Always render them as text.
function element(tag, text, cls) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text !== undefined) node.textContent = text;
  return node;
}
function link(text, href) {
  const a = element("a", text);
  a.href = href;
  return a;
}
function button(text, active, select) {
  const b = element("button", text);
  b.type = "button";
  if (active !== null) b.setAttribute("aria-pressed", active);
  b.onclick = () => {
    const group = b.closest("[id]");
    const place = [...group.querySelectorAll("button")].indexOf(b);
    select();
    render();
    group.querySelectorAll("button")[place]?.focus({preventScroll: true});
  };
  return b;
}
function options(id, items, current, select) {
  const control = get(id);
  control.replaceChildren(...items.map(([value, text]) => new Option(text, value, false, value === current)));
  control.onchange = () => { select(control.value); render(); };
}
function changeRun(next) {
  const matching = next.jobs.find(j => key(job) === key(j));
  if (!matching) phase = null;
  run = next;
  job = matching || next.jobs[0];
  runControls();
}
function day(date) {
  return new Date(date).toLocaleDateString("en-GB", {day: "numeric", month: "short", year: "numeric", timeZone: "UTC"});
}
function runControls() {
  options("tiers", [["quick", "Quick"], ["weekly", "Weekly"]].filter(([tier]) => archive.some(r => r.tier === tier)),
    run.tier, tier => changeRun(archive.find(r => r.tier === tier)));
  const runs = archive.filter(r => r.tier === run.tier);
  const dates = runs.map(r => day(r.date));
  const choices = runs.map((r, i) => [r.run, dates.indexOf(dates[i]) === dates.lastIndexOf(dates[i])
    ? dates[i] : dates[i] + " · #" + r.run]);
  options("runs", choices, run.run, id => changeRun(runs.find(r => r.run === id)));
  const failed = run.jobs.flatMap(j => j.rows).filter(r => r.status !== "ok").length;
  get("context").replaceChildren(
    run.run === "0" ? "Local validation run" : link("Run #" + run.run, repo + "/actions/runs/" + run.run),
    " · " + day(run.date) + " at " + run.date.slice(11, 16) + " UTC · ",
    run.sha === "local" ? "local checkout" : link(run.sha.slice(0, 10), repo + "/commit/" + run.sha),
    " · " + run.jobs.length + " scenarios" +
    (failed ? ", " + failed + (failed === 1 ? " trial excluded." : " trials excluded.") : "."));
  const download = get("download");
  if (download.href) URL.revokeObjectURL(download.href);
  download.href = URL.createObjectURL(new Blob([JSON.stringify(run, null, 2)], {type: "application/json"}));
  download.download = run.tier + "-" + run.run + ".json";
}

// Round the tick spacing up to a multiple of 1, 2, 2.5 or 5 in the displayed unit.
function scale(max) {
  const factor = metric === "disk" ? 1048576 : 1;
  const target = max / factor / 5;
  const power = 10 ** Math.floor(Math.log10(target));
  const step = [1, 2, 2.5, 5, 10].find(v => v * power >= target) * power;
  const count = Math.ceil(max / factor / step);
  const ticks = Array.from({length: count + 1}, (_, i) => ({
    label: Number((i * step).toPrecision(4)).toLocaleString("en-US", {maximumSignificantDigits: 4}),
    position: 100 * i / count + "%",
  }));
  return {ticks, percent: value => 100 * value / factor / (step * count) + "%"};
}
function describe(node, text, role = "img") {
  node.title = text;
  node.setAttribute("role", role);
  node.setAttribute("aria-label", text);
}
function mark(cls, left, width) {
  const node = element("span", undefined, cls);
  node.style.left = left;
  if (width !== undefined) node.style.width = width;
  return node;
}
function axis(ticks) {
  const node = element("div", undefined, "scale");
  for (const {label, position} of ticks) {
    const tick = element("span", label, "tick");
    tick.style.left = position;
    node.append(tick);
  }
  return node;
}
function track(ticks) {
  const node = element("div", undefined, "track");
  node.append(...ticks.map(t => mark("gridline", t.position)));
  return node;
}
function hover(g) {
  return tools[g.tool] + " · median " + format(g.median) + " " + unit() + "\n25th to 75th percentile · " +
    format(g.low) + " to " + format(g.high) + " " + unit() + "\nRounds · " + g.values.map(v => format(v)).join(", ");
}
function unavailable(g) {
  const bad = g.rows.filter(r => r.status !== "ok");
  const reason = phase.startsWith("parallel_") ? " Each worker needs its own target directory here." : "";
  return element("span", bad.length ? bad.length + " of " + g.rows.length + " rounds excluded · " +
    (bad[0].reason || bad[0].status) : "Not measured." + reason, "unavailable");
}
function tone(g) { return ["casita", "cargo", "virtual"].includes(g.tool) ? " " + g.tool : ""; }
function notes(all) {
  const fork = all.find(g => g.tool === "casita");
  const node = get("notes");
  const add = (text, cls) => node.append(element("p", text, cls));
  node.replaceChildren();
  add("Each dot is one round and the vertical line is the median. Further left is better.");
  add("Ratios are medians of paired observations. The median difference (Cargo − Cargo with Casita) is " +
      format(fork.saved) + " " + unit() + ".");
  if (all.some(g => g.tool === "virtual")) {
    const virtual = series(job, "virtual", phase, metric, "casita");
    add("Casita with physical paths / Casita with virtual paths is " + times(virtual.ratio) +
      ". The median difference is " + format(virtual.saved) + " " + unit() + ".");
  }
  if (reuse(job)) {
    if (phase === "pair") add("Each round adds the cold command and the next command before the medians are calculated.");
    if (metric === "disk") add("Each measurement shows disk use after that command. The switch includes files retained from the cold command.");
    if (job.case === "build-test") {
      add("The third command builds the unchanged program again. After one edit, Cargo compiles the tests, builds the program and repeats the build. Running the tests and program is untimed.");
    } else {
      add("The third command checks the unchanged source. After the edit, Cargo checks and builds the same change, then repeats the build.");
    }
  }
  if (job.case === "repeat") {
    const hits = all.find(g => g.tool === "receipt").rows.map(r => r.samples.noop.receipt_hits);
    add("No change shows time per check. All " + hits.reduce((a, b) => a + b) +
      " verified checks hit. Both graph modes use local storage and exclude the initial export.");
  }
  if (metric === "disk") add("Disk space includes targets and tool homes. Shared blocks can be counted more than once.");
  if (metric === "cpu") add("CPU time includes all processes in the trial’s cgroup, including background services.");
  if (job.case.match(/^\d+$/)) {
    if (!["cold", "parallel_edit", "parallel_revert"].includes(phase)) {
      add("This phase runs in one worktree after " + job.case + " concurrent builds.");
    } else if (metric === "wall") add("Wall time ends when the last worker finishes.");
  }
  if (all.some(g => g.tool === "shared")) add("Shared target reuses one output directory.");
  if (all.some(g => ["forge", "whizzler"].includes(g.tool))) add("Forge and Whizzler can change code generation.");
  if (all.some(g => g.rows.some(r => r.status !== "ok"))) {
    add("Tools with excluded rounds have no median or ratio.");
    if (!reuse(job)) add("These jobs prefetch only Linux dependencies. A tool that fetches other targets can fail offline.");
  }
  if (fork.rows.some(r => r.diagnostics && !r.diagnostics.installed)) {
    add("The diagnostic checkout restored no units. See the cache decision counts in the raw results.", "warning");
  }
  if (all.some(g => g.rows.some(r => r.preserved_mtime === false))) {
    add("Some tools missed an edit that kept the file’s timestamp. The table of rounds counts passes per tool.", "warning");
  }
}
function attemptedProbe(row) {
  return "preserved_mtime" in row || "preserved_mtime_error" in row;
}
function artifactCounts(row) {
  const fresh = measure(row, phase, "fresh_artifacts");
  const total = measure(row, phase, "artifacts");
  if (!Number.isInteger(fresh) || !Number.isInteger(total)) return null;
  const root = measure(row, phase, "root_fresh");
  const product = job.case === "build-test" && ["switch", "edit_test"].includes(phase) ? "harness" : "binary";
  const status = typeof root === "boolean" ? " · " + product + (root ? " fresh" : " not fresh") : "";
  return fresh + " of " + total + " fresh" + status;
}
function samples(all) {
  get("units").textContent = "(" + unit() + ")";
  const table = get("samples");
  table.replaceChildren();
  const head = table.createTHead().insertRow();
  const probe = all.some(g => g.rows.some(attemptedProbe));
  const reports = reuse(job) && all.some(g => g.rows.some(r => artifactCounts(r)));
  const labels = ["Tool", ...all[0].rows.map(r => "Round " + r.round), "Interquartile range"];
  if (probe) labels.push("Timestamp check");
  for (const text of labels) head.append(element("th", text));
  const body = table.createTBody();
  for (const g of all) {
    const row = body.insertRow();
    row.className = tone(g).trim();
    row.append(element("th", tools[g.tool]));
    for (const [i, v] of g.values.entries()) {
      const trial = g.rows[i];
      const cell = element("td", Number.isFinite(v) ? format(v) : trial.status === "ok" ? "–" : trial.status);
      if (reports && Number.isFinite(v)) {
        cell.append(element("br"), element("small", artifactCounts(trial) || "–", "fine"));
      }
      row.append(cell);
    }
    row.append(element("td", g.complete ? format(g.low) + " to " + format(g.high) : "–"));
    if (probe) {
      const checked = g.rows.filter(attemptedProbe);
      const passed = checked.filter(r => r.preserved_mtime === true && !("preserved_mtime_error" in r)).length;
      row.append(element("td", checked.length ? passed + " of " + checked.length : "–", passed === checked.length ? "passed" : ""));
    }
  }
  get("checks").textContent = (reports
    ? "Counts show Cargo artifact reports marked fresh out of all artifact reports. They do not count compiler invocations. " +
      (phase === "pair" ? "Both commands contribute reports. " : "") : "") + (probe
    ? "The timestamp check makes a same-size edit that keeps the file’s timestamp, then reverts it. It counts the rounds where the tool noticed both. Timed edits change the timestamp normally. "
    : "") + (reports || all.some(g => !g.complete) ? "A dash marks an unavailable measurement." : "");
}
function pastRuns() {
  const table = get("history");
  table.replaceChildren();
  const head = table.createTHead().insertRow();
  for (const text of ["Run", "Commit", short[baseline] + " (" + unit() + ")", short[candidate] + " (" + unit() + ")", "Ratio", "Runner"]) {
    head.append(element("th", text));
  }
  const body = table.createTBody();
  for (const previous of archive.filter(r => r.tier === run.tier)) {
    const j = previous.jobs.find(j => key(j) === key(job));
    if (!j || j.revision !== job.revision) continue;
    const base = series(j, baseline, phase, metric);
    const fork = series(j, candidate, phase, metric, baseline);
    if (!base.complete || !fork.complete) continue;
    const cell = element("th");
    const a = link(day(previous.date), viewHash(previous));
    a.onclick = event => {
      if (event.ctrlKey || event.metaKey || event.shiftKey) return;
      event.preventDefault();
      changeRun(previous);
      render();
    };
    cell.append(previous === run ? day(previous.date) : a);
    body.insertRow().append(cell, element("td", previous.sha.slice(0, 8)), element("td", format(base.median)),
      element("td", format(fork.median)), element("td", times(fork.ratio)), element("td", j.cpu));
  }
}
function command(row, compact = false) {
  const commands = reuse(job) ? (phase === "pair" ? ["cold", "switch"] : [phase]) : ["cold"];
  return commands.map(k => {
    const tokens = row.commands?.[k] || (k === "cold" && row.command);
    if (!tokens) return "Command unavailable";
    const [program, ...rest] = tokens;
    return [compact ? program.split("/").at(-1) : program, ...rest].join(" ");
  }).join(" → ");
}
function provenance(all) {
  const dl = element("dl");
  const add = (name, value) => {
    const dd = element("dd");
    dd.append(value);
    dl.append(element("dt", name), dd);
  };
  if (job.project === "regex-client") {
    add("Fixture", link("regex-client · SHA-256 " + job.revision.slice(0, 12),
      repo + "/tree/" + (run.sha === "local" ? "master" : run.sha) + "/ci/benchmarks/regex-client"));
  } else if (job.project === "path-generator" || job.case === "repeat") {
    add("Fixture", link("fixtures.py · SHA-256 " + job.revision.slice(0, 12),
      repo + "/blob/" + (run.sha === "local" ? "master" : run.sha) + "/ci/benchmarks/fixtures.py"));
  } else {
    add("Source", link(job.repo + " @ " + job.revision.slice(0, 10), "https://github.com/" + job.repo + "/tree/" + job.revision));
  }
  const baseline = all.find(g => g.tool === "cargo");
  add("Baseline command", element("code", command(baseline.rows[0])));
  if (job.all_target_archives) add("Offline inputs", job.all_target_archives + " verified archives across all targets");
  add("Runner", job.cpu + ", " + job.jobs + " jobs, " + job.filesystem + ", Linux " + job.kernel);
  if (job.environment) add("Nix environment", element("code", job.environment));
  add("Compiler", job.rustc.split("\n")[0]);
  add("Upstream Cargo", job.versions.cargo);
  add("This fork", job.versions.fork);
  add("Casita", link(job.versions.casita.slice(0, 10), "https://github.com/pveierland/casita/tree/" + job.versions.casita));
  if (job.versions.bwrap) add("Namespaces", job.versions.bwrap);
  const peers = all.filter(g => !["cargo", "casita", "shared", "virtual", "replay", "receipt"].includes(g.tool));
  if (peers.length) add("Other tools", peers.map(g =>
    tools[g.tool] + " " + (job.versions[g.tool] || "(version unavailable)")).join(", "));
  for (const group of all.filter(g => ["virtual", "replay", "receipt"].includes(g.tool))) {
    add(short[group.tool] + " command", element("code", command(group.rows[0])));
    if (group.rows[0].export_seconds) {
      add(short[group.tool] + " export", quantile(group.rows.map(r => r.export_seconds)).toFixed(3) + " s median");
    }
  }
  for (const row of job.rows) {
    if (!row.diagnostics) continue;
    const counts = Object.entries(row.diagnostics).map(([k, n]) => n + " " + k);
    const reasons = Object.entries(row.reasons || {}).map(([k, n]) => n + " " + k);
    add(short[row.tool] + ", round " + row.round, counts.join(", ") + " in a separate checkout" +
      (reasons.length ? " (" + reasons.join(", ") + ")" : ""));
  }
  get("provenance").replaceChildren(dl);
}
function viewHash(item) {
  const view = new URLSearchParams({run: item.run, job: key(job), phase, metric, pair});
  if (sortBy !== "name") view.set("sort", sortBy);
  if (descending) view.set("order", "desc");
  return "#" + view;
}
function scenarios() {
  const nodes = [];
  const jobs = get("jobs");
  jobs.replaceChildren();
  jobs.onchange = () => {
    job = run.jobs.find(j => key(j) === jobs.value);
    phase = null;
    render();
  };
  for (const [title, name, part] of [
    ["New worktree + first edit", "combined", run.jobs.filter(j => !reuse(j) && !["release", "check", "repeat"].includes(j.case))],
    ["Command reuse", "pair", run.jobs.filter(reuse)],
    ["No change", "noop", run.jobs.filter(j => j.case === "repeat")],
    ["Cold build", "cold", run.jobs.filter(j => ["release", "check"].includes(j.case))],
  ]) {
    if (!part.length) continue;
    const section = element("optgroup");
    section.label = title;
    section.append(...part.map(j => new Option(label(j), key(j), false, j === job)));
    jobs.append(section);
    const head = element("p", undefined, "group");
    head.append(element("span", title), element("span", "Casita"));
    head.title = "Median paired wall time ratio of upstream Cargo to Cargo with Casita";
    nodes.push(head, ...part.map(j => {
      const b = button(undefined, j === job, () => { job = j; phase = null; });
      b.className = "scenario";
      b.append(element("span", label(j)), element("span", times(series(j, "casita", name, "wall").ratio)));
      return b;
    }));
  }
  jobs.value = key(job);
  get("scenarios").replaceChildren(...nodes);
}
function comparison() {
  const rows = available().map(([k, text]) => ({k, text, base: series(job, baseline, k, metric),
    fork: series(job, candidate, k, metric, baseline)}));
  const {ticks, percent} = scale(Math.max(...rows.flatMap(r => [r.base.median, r.fork.median])));
  const head = element("div", undefined, "phase labels");
  head.append(element("span", metric === "disk" ? "Median, MiB" : "Median, seconds"), axis(ticks),
    element("span", short[baseline]), element("span", short[candidate]), element("span", "Ratio"));
  get("phase-chart").replaceChildren(head, ...rows.map(({k, text, base, fork}) => {
    const row = element("div", undefined, "phase" + (k === phase ? " on" : ""));
    const area = track(ticks);
    describe(area, hover(base) + "\n\n" + hover(fork));
    area.append(mark("bar upper " + baseline, 0, percent(base.median)),
      mark("bar lower " + candidate, 0, percent(fork.median)));
    const choose = button(text, k === phase, () => { phase = k; });
    const ratio = element("span", times(fork.ratio));
    ratio.title = "Median paired ratio of " + tools[baseline] + " to " + tools[candidate];
    row.append(choose, area, element("span", format(base.median)),
      element("span", format(fork.median)), ratio);
    row.onclick = event => { if (event.target !== choose) choose.click(); };
    return row;
  }));
}
function sortHeader(column, label) {
  const active = sortBy === column;
  const nextDescending = active ? !descending : column === "ratio";
  const header = element("div");
  header.role = "columnheader";
  if (active) header.setAttribute("aria-sort", descending ? "descending" : "ascending");
  const control = button(label, null, () => {
    sortBy = column;
    descending = nextDescending;
  });
  control.title = "Sort by " + label + (nextDescending ? " descending" : " ascending");
  const arrow = element("span", active ? (descending ? "↓" : "↑") : "↕");
  arrow.setAttribute("aria-hidden", "true");
  control.append(arrow);
  header.append(control);
  return header;
}
function chart(all) {
  const {ticks, percent} = scale(Math.max(...all.filter(g => g.complete).flatMap(g => g.values)));
  get("tools-title").textContent = phaseNames(job)[phase] + " by tool";
  const head = element("div", undefined, "row labels");
  head.role = "row";
  const scaleHeader = axis(ticks);
  scaleHeader.role = "columnheader";
  scaleHeader.setAttribute("aria-label", "Rounds (" + unit() + ")");
  head.append(sortHeader("name", "Tool"), scaleHeader, sortHeader("median", "Median, " + unit()),
    sortHeader("ratio", ratioName()));
  get("plot").replaceChildren(head, ...all.map(g => {
    const row = element("div", undefined, "row" + tone(g));
    row.role = "row";
    const name = element("span", tools[g.tool], "name");
    name.role = "rowheader";
    row.append(name);
    if (!g.complete) {
      const message = unavailable(g);
      message.role = "cell";
      message.setAttribute("aria-colspan", "3");
      row.append(message);
      return row;
    }
    const area = track(ticks);
    describe(area, hover(g), "cell");
    area.append(...g.values.map(v => mark("dot", percent(v))), mark("median", percent(g.median)));
    row.append(area);
    for (const value of [format(g.median), times(g.ratio)]) {
      const cell = element("span", value);
      cell.role = "cell";
      row.append(cell);
    }
    return row;
  }));
  notes(all);
}
function render() {
  settle();
  scenarios();
  get("scenario").textContent = label(job);
  get("command").textContent = command(job.rows.find(r => r.tool === "cargo"), true);
  get("measures").replaceChildren(...Object.entries(metrics).map(([k, text]) => button(text, k === metric, () => { metric = k; })));
  comparison();
  const all = groups();
  chart(all);
  samples(all);
  pastRuns();
  provenance(all);
  window.history.replaceState(null, "", viewHash(run));
}
runControls();
render();
