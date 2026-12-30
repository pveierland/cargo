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
let run = selectRun(archive, params);
let job = run.jobs.find(j => key(j) === params.get("job")) || run.jobs[0];
let phase = params.get("phase");
let metric = Object.hasOwn(metrics, params.get("metric")) ? params.get("metric") : "cpu";
let scale = params.get("scale") === "linear" ? "linear" : "log";
let sortBy = ["median", "ratio"].includes(params.get("sort")) ? params.get("sort") : "name";
let descending = params.get("order") === "desc";
// Keep the original keys so bookmarks for archived runs still select the same pair.
const modes = {
  cargo: ["Upstream Cargo", "One target per worktree", "Upstream"],
  shared: ["Upstream Cargo", "Shared target directory", "Shared"],
  bare: ["pveierland/cargo", "Default settings", "Fork default"],
  local: ["pveierland/cargo", "Built-in CAS · physical paths", "Built-in"],
  "local-virtual": ["pveierland/cargo", "Built-in CAS · virtual paths", "Built-in V"],
  casita: ["pveierland/cargo", "Casita · physical paths", "Casita"],
  virtual: ["pveierland/cargo", "Casita · virtual paths", "Casita V"],
  replay: ["pveierland/cargo", "Graph replay", "Graph"],
  receipt: ["pveierland/cargo", "Verified check replay", "Verified"],
};
const short = Object.fromEntries(Object.entries(modes).map(([key, value]) => [key, value[2]]));
const core = ["cargo", "bare", "local", "local-virtual", "casita", "virtual"];
const pairs = core.flatMap((a, i) => core.slice(i + 1).map(b => [a, b]))
  .concat([["cargo", "shared"], ["replay", "receipt"]]);
const compiler = tool => ["forge", "whizzler"].includes(tool);
const replay = tool => ["replay", "receipt"].includes(tool);
function toolLabel(tool) {
  const info = modes[tool];
  return info ? info[0] + " · " + info[1] : tools[tool];
}
function toolName(tag, tool) {
  const info = modes[tool];
  const name = element(tag, info ? info[0] : tools[tool], "name");
  if (info) name.append(element("small", info[1]));
  return name;
}
function pairName(t) {
  if (t === "cargo" || t === "bare") return short[t];
  return modes[t][1].replace(" · physical paths", "").replace(" · virtual paths", " (virtual)");
}
function column(t) {
  if (candidate === "shared") return t === "cargo" ? "Separate" : "Shared";
  return baseline === "cargo" && t === candidate ? "Fork" : short[t];
}
function pairLabel(a, b) {
  if (b === "shared") return "Upstream Cargo · separate vs shared";
  const prefix = a === "cargo" && b !== "bare" ? "fork · " : "";
  return pairName(a) + " vs " + prefix + pairName(b);
}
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
    : value.toFixed(Math.abs(value) < .1 ? 5 : Math.abs(value) < 1 ? 4 : 3));
}
function times(ratio) { return Number.isFinite(ratio) ? ratio.toFixed(2) + "×" : "—"; }
function axisFor(values) {
  return chartScale(values, metric !== "disk" && scale === "log", metric === "disk" ? 1048576 : 1);
}
function groups() {
  const all = [...new Set(job.rows.map(r => r.tool))].map(t => series(job, t, phase, metric));
  return all.sort((a, b) => {
    const section = g => compiler(g.tool) ? 2 : replay(g.tool) ? 1 : 0;
    if (section(a) !== section(b)) return section(a) - section(b);
    const name = toolLabel(a.tool).localeCompare(toolLabel(b.tool), "en", {sensitivity: "base"});
    if (sortBy === "name") return descending ? -name : name;
    // Keep unavailable results last in both directions and break ties by name.
    if (a.complete !== b.complete) return a.complete ? -1 : 1;
    if (!a.complete || a[sortBy] === b[sortBy]) return name;
    if (!Number.isFinite(a[sortBy])) return 1;
    if (!Number.isFinite(b[sortBy])) return -1;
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
  const selected = choices.find(p => p.join("-") === pair) ||
    choices.find(p => p.join("-") === "cargo-casita") || choices[0];
  [baseline, candidate] = selected;
  pair = selected.join("-");
  options("pair", choices.map(([a, b]) => [a + "-" + b, pairLabel(a, b)]),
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
  options("tiers", [["quick", "Quick"], ["weekly", "Weekly"], ["candidate", "Candidate"]].filter(([tier]) => archive.some(r => r.tier === tier)),
    run.tier, tier => changeRun(archive.find(r => r.tier === tier)));
  const runs = archive.filter(r => r.tier === run.tier);
  const dates = runs.map(r => day(r.date));
  const choices = runs.map((r, i) => [r.run, dates.indexOf(dates[i]) === dates.lastIndexOf(dates[i])
    ? dates[i] : dates[i].replace(/ \d{4}$/, "") + " · " + r.date.slice(11, 16) + " UTC"]);
  options("runs", choices, run.run, id => changeRun(runs.find(r => r.run === id)));
  get("runs").title = day(run.date) + " · #" + run.run;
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
  return toolLabel(g.tool) + " · median " + format(g.median) + " " + unit() + "\n25th to 75th percentile · " +
    format(g.low) + " to " + format(g.high) + " " + unit() + "\nRounds · " + g.values.map(v => format(v)).join(", ");
}
function unavailable(g) {
  const bad = g.rows.filter(r => r.status !== "ok");
  const reason = phase.startsWith("parallel_") ? " Each worker needs its own target directory here." : "";
  return element("span", bad.length ? bad.length + " of " + g.rows.length + " rounds excluded · " +
    (bad[0].reason || bad[0].status) : "Not measured." + reason, "unavailable");
}
function tone(g) { return Object.hasOwn(modes, g.tool) ? " " + g.tool : ""; }
function notes(all) {
  const node = get("notes");
  const add = (text, cls) => node.append(element("p", text, cls));
  node.replaceChildren();
  add("Open dots show individual rounds. The solid mark shows the median. Further left is better. " +
    "The ratio is the median of upstream Cargo divided by each tool in the same round.");
  if (metric !== "disk" && scale === "log") {
    add("On a log axis, equal distances represent equal ratios. A chart containing zero uses a linear axis.");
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
    const receipt = all.find(g => g.tool === "receipt");
    add("No change shows time per check.");
    if (receipt) add("All " + receipt.rows.reduce((n, r) => n + r.samples.noop.receipt_hits, 0) +
      " verified checks hit. Both graph modes use local storage and exclude the initial export.");
  }
  if (metric === "disk") add("Disk space includes targets and tool homes. Shared blocks can be counted more than once.");
  if (metric === "cpu") add("CPU seconds include every process in the trial’s cgroup during timed commands. " +
    "Concurrent work adds up. Setup, probes and work between commands fall outside the timers.");
  if (job.case.match(/^\d+$/)) {
    if (!["cold", "parallel_edit", "parallel_revert"].includes(phase)) {
      add("This phase runs in one worktree after " + job.case + " concurrent builds.");
    } else if (metric === "wall") add("Wall time ends when the last worker finishes.");
  }
  if (all.some(g => g.tool === "shared")) {
    add("Both upstream rows use the same Cargo binary. The baseline gives each worktree its own target directory. " +
      "The shared row sets CARGO_TARGET_DIR to the same directory for every worktree.");
  }
  if (all.some(g => ["forge", "whizzler"].includes(g.tool))) add("Forge and Whizzler can change code generation.");
  if (all.some(g => g.rows.some(r => r.status !== "ok"))) {
    add("Tools with excluded rounds have no median or ratio.");
    if (!job.all_target_archives) add("These jobs prefetch only Linux dependencies. A tool that fetches other targets can fail offline.");
  }
  if (job.rows.some(r => r.diagnostics && !r.diagnostics.installed)) {
    add("The separate untimed checkout restored no units. See the cache decision counts in the raw results.", "warning");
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
    row.append(toolName("th", g.tool));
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
  const title = t => (candidate === "shared" ? column(t) + " target" : pairName(t)) + " (" + unit() + ")";
  for (const text of ["Run", "Commit", title(baseline), title(candidate), "Ratio", "Runner"]) {
    head.append(element("th", text));
  }
  const body = table.createTBody();
  for (const previous of archive.filter(r => r.tier === run.tier)) {
    const j = previous.jobs.find(j => key(j) === key(job));
    if (!j || j.revision !== job.revision || j.all_target_archives !== job.all_target_archives) continue;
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
  add("pveierland/cargo", job.versions.fork);
  if (all.some(g => ["casita", "virtual"].includes(g.tool))) {
    add("Storage provider", link("Casita · " + job.versions.casita.slice(0, 10),
      "https://github.com/pveierland/casita/tree/" + job.versions.casita));
  }
  if (job.versions.bwrap) add("Namespaces", job.versions.bwrap);
  const peers = all.filter(g => !Object.hasOwn(modes, g.tool));
  if (peers.length) add("Other tools", peers.map(g =>
    tools[g.tool] + " " + (job.versions[g.tool] || "(version unavailable)")).join(", "));
  for (const group of all.filter(g => g.tool !== "cargo" && Object.hasOwn(modes, g.tool))) {
    add(short[group.tool] + " command", element("code", command(group.rows[0])));
    if (group.rows[0].export_seconds) {
      add(short[group.tool] + " export", quantile(group.rows.map(r => r.export_seconds)).toFixed(3) + " s median");
    }
  }
  if (job.rows.some(row => row.diagnostics && !row.diagnostic_source)) {
    add("Older diagnostics", "CARGO_LOG tracing changed the compiler environment and could cause extra cache misses.");
  }
  for (const row of job.rows) {
    if (!row.diagnostics) continue;
    const source = row.diagnostic_source ?? "CARGO_LOG tracing (older runs)";
    const counts = Object.entries(row.diagnostics).map(([k, n]) => n + " " + k);
    const reasons = Object.entries(row.reasons || {}).map(([k, n]) => n + " " + k);
    add(short[row.tool] + ", round " + row.round, counts.join(", ") +
      " in a separate untimed checkout using " + source +
      (reasons.length ? " (" + reasons.join(", ") + ")" : ""));
  }
  get("provenance").replaceChildren(dl);
}
function viewHash(item) {
  const view = new URLSearchParams({run: item.run, job: key(job), phase, metric, pair});
  if (scale !== "log") view.set("scale", scale);
  if (sortBy !== "name") view.set("sort", sortBy);
  if (descending) view.set("order", "desc");
  return "#" + view;
}
function scenarios() {
  const intro = element("p", "CPU ratio · " + column(baseline) + " / " + column(candidate), "caption");
  if (baseline === "cargo") intro.append(element("small", candidate === "shared" ? "Upstream Cargo" : modes[candidate][1]));
  const nodes = [intro];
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
    head.append(element("span", title), element("span", "CPU"));
    head.title = "Median paired CPU time ratio of " + toolLabel(baseline) + " to " + toolLabel(candidate);
    nodes.push(head, ...part.map(j => {
      const b = button(undefined, j === job, () => { job = j; phase = null; });
      b.className = "scenario";
      b.append(element("span", label(j)), element("span", times(cpuRatio(j, name, baseline, candidate))));
      return b;
    }));
  }
  jobs.value = key(job);
  get("scenarios").replaceChildren(...nodes);
}
function comparison() {
  const rows = available().map(([k, text]) => ({k, text, base: series(job, baseline, k, metric),
    fork: series(job, candidate, k, metric, baseline)}));
  const points = rows.flatMap(r => [r.base, r.fork]).filter(g => g.complete).map(g => g.median);
  const {ticks, percent, log} = axisFor(points.length ? points : [0]);
  const head = element("div", undefined, "phase labels");
  head.append(element("span", "Median, " + unit() + (log ? " · log" : " · linear")), axis(ticks),
    element("span", column(baseline), "key " + baseline), element("span", column(candidate), "key " + candidate),
    element("span", "Ratio"));
  get("phase-chart").replaceChildren(head, ...rows.map(({k, text, base, fork}) => {
    const row = element("div", undefined, "phase" + (k === phase ? " on" : ""));
    const area = track(ticks);
    const summary = g => g.complete ? hover(g) : toolLabel(g.tool) + " · unavailable";
    describe(area, summary(base) + "\n\n" + summary(fork));
    if (base.complete) area.append(mark("marker base " + baseline, percent(base.median)));
    if (fork.complete) area.append(mark("marker compared " + candidate, percent(fork.median)));
    const choose = button(text, k === phase, () => { phase = k; });
    const ratio = element("span", times(fork.ratio));
    ratio.title = "Median paired ratio of " + toolLabel(baseline) + " to " + toolLabel(candidate);
    const value = g => element("span", g.complete ? format(g.median) : "—");
    row.append(choose, area, value(base), value(fork), ratio);
    row.onclick = event => { if (event.target !== choose) choose.click(); };
    return row;
  }));
  const selected = rows.find(r => r.k === phase);
  const diff = selected.fork.saved;
  get("delta").textContent = Number.isFinite(diff)
    ? selected.text + " · Median paired difference (" + column(baseline) + " − " +
      column(candidate) + ") " + format(diff) + " " + unit() + "."
    : "This comparison has incomplete rounds.";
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
  const {ticks, percent, log} = axisFor(all.filter(g => g.complete).flatMap(g => g.values));
  const axisName = log ? "log scale" : "linear scale";
  get("tools-title").textContent = phaseNames(job)[phase] + " by tool · " + axisName;
  const head = element("div", undefined, "row labels");
  head.role = "row";
  const scaleHeader = axis(ticks);
  scaleHeader.role = "columnheader";
  scaleHeader.setAttribute("aria-label", "Rounds (" + unit() + "), " + axisName);
  head.append(sortHeader("name", "Tool"), scaleHeader, sortHeader("median", "Median, " + unit()),
    sortHeader("ratio", "Ratio"));
  const entries = [];
  let section = "";
  for (const g of all) {
    const group = compiler(g.tool) ? "Alternative compilers" : replay(g.tool) ? "Explicit replay" : "";
    if (group !== section) {
      const label = element("div", undefined, "section");
      label.role = "row";
      const title = element("span", group);
      title.role = "cell";
      title.setAttribute("aria-colspan", "4");
      label.append(title);
      entries.push(label);
      section = group;
    }
    const row = element("div", undefined, "row" + tone(g));
    entries.push(row);
    row.role = "row";
    const name = toolName("span", g.tool);
    name.role = "rowheader";
    row.append(name);
    if (!g.complete) {
      const message = unavailable(g);
      message.role = "cell";
      message.setAttribute("aria-colspan", "3");
      row.append(message);
      continue;
    }
    const area = track(ticks);
    describe(area, hover(g), "cell");
    area.append(...g.values.map((v, i) => mark(i % 2 ? "dot down" : "dot up", percent(v))),
      mark("median", percent(g.median)));
    row.append(area);
    for (const value of [format(g.median), times(g.ratio)]) {
      const cell = element("span", value);
      cell.role = "cell";
      row.append(cell);
    }
  }
  get("plot").replaceChildren(head, ...entries);
  notes(all);
}
function render() {
  settle();
  scenarios();
  get("scenario").textContent = label(job);
  get("command").textContent = command(job.rows.find(r => r.tool === "cargo"), true);
  get("measures").replaceChildren(...Object.entries(metrics).map(([k, text]) => button(text, k === metric, () => { metric = k; })));
  get("scales").hidden = metric === "disk";
  get("scales").replaceChildren(...["log", "linear"].map(k =>
    button(k === "log" ? "Log" : "Linear", k === scale, () => { scale = k; })));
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
