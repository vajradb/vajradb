// The VajraDB web page: browses the tag tree, shows a tag, its trend and its recorded values,
// through the HTTP API only (docs/user/web.md). No framework and no build step.
"use strict";

const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "vajradb-token";
let token = sessionStorage.getItem(TOKEN_KEY) || "";

// The data directory's time unit (the `vajradb-time-unit` header of `GET /tags`), and how a
// time in it relates to milliseconds: t = ms * mul / div. Times go to the server as exact
// whole numbers (BigInt); the times shown are milliseconds, as JavaScript dates are.
let unit = "ms";
const UNITS = { s: [1n, 1000n], ms: [1n, 1n], us: [1000n, 1n], ns: [1000000n, 1n] };
const toUnit = (ms) => {
  const [mul, div] = UNITS[unit];
  return ((BigInt(Math.floor(ms)) * mul) / div).toString();
};
const toMs = (t) => {
  const [mul, div] = UNITS[unit];
  return (Number(t) * Number(div)) / Number(mul);
};

// What is on screen: the tag, the range (milliseconds) and the ranges before it, the trend's
// points, where the next page of recorded values starts.
const state = { tag: null, range: null, back: [], points: [], next: null, drag: null };

// --- Talking to the server ----------------------------------------------------------------

class HttpError extends Error {
  constructor(status, text) {
    super(text || "HTTP " + status);
    this.status = status;
  }
}

// GETs `path` (relative to the page) with the token, if there is one. A 401 asks for a token.
async function api(path) {
  const headers = token ? { Authorization: "Bearer " + token } : {};
  const r = await fetch(path, { headers });
  if (r.status === 401) {
    askToken(token ? "The server does not accept this token." : "This server needs a token.");
    throw new HttpError(401, "a token is needed");
  }
  if (!r.ok) throw new HttpError(r.status, await r.text());
  return r;
}

const enc = encodeURIComponent;

function say(text, error) {
  $("status").textContent = text;
  $("status").classList.toggle("error", !!error);
}

const fail = (e) => {
  if (!(e instanceof HttpError && e.status === 401)) say(e.message, true);
};

function askToken(why) {
  say(why, true);
  $("token-form").hidden = false;
  $("token").focus();
}

$("token-button").onclick = () => {
  $("token-form").hidden = !$("token-form").hidden;
  if (!$("token-form").hidden) $("token").focus();
};
$("token-form").onsubmit = (e) => {
  e.preventDefault();
  token = $("token").value.trim();
  sessionStorage.setItem(TOKEN_KEY, token);
  $("token").value = "";
  $("token-form").hidden = true;
  start();
};
$("token-forget").onclick = () => {
  token = "";
  sessionStorage.removeItem(TOKEN_KEY);
  say("Token forgotten.");
};

// --- Little helpers -----------------------------------------------------------------------

function el(name, text, cls) {
  const e = document.createElement(name);
  if (text !== undefined) e.textContent = text;
  if (cls) e.className = cls;
  return e;
}

function severity(q) {
  if (q >= 0x80000000) return "bad";
  if (q >= 0x40000000) return "uncertain";
  return "good";
}
const isBad = (q) => q >= 0x80000000;

function qualityText(q) {
  const name = { good: "Good", uncertain: "Uncertain", bad: "Bad" }[severity(q)];
  return q === 0 ? name : name + " (0x" + q.toString(16).toUpperCase().padStart(8, "0") + ")";
}

function timeText(ms) {
  return new Date(ms).toLocaleString(undefined, {
    year: "numeric", month: "2-digit", day: "2-digit",
    hour: "2-digit", minute: "2-digit", second: "2-digit", fractionalSecondDigits: 3,
  });
}

// A local time as a datetime-local input takes it.
function inputTime(ms) {
  const d = new Date(ms);
  const p = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}`;
}

// --- The tag tree and search ----------------------------------------------------------------

function tagButton(t, label) {
  const b = el("button", label);
  b.type = "button";
  b.dataset.tag = t.tag;
  b.title = t.tag;
  b.onclick = () => selectTag(t);
  if (state.tag && state.tag.tag === t.tag) b.classList.add("selected");
  const li = el("li");
  li.append(b);
  return li;
}

// Fills `ul` with what is directly beneath `path`; a folder loads its own when first opened.
async function loadTree(ul, path) {
  ul.replaceChildren(el("li", "Loading…", "info"));
  const b = await (await api("browse?limit=1000&path=" + enc(path))).json();
  ul.replaceChildren();
  const last = (p) => p.slice(p.lastIndexOf("/") + 1);
  for (const p of b.paths) {
    const li = el("li");
    const btn = el("button", last(p.path) + " ", "folder");
    btn.type = "button";
    btn.append(el("span", "(" + p.tags + ")", "count"));
    btn.setAttribute("aria-expanded", "false");
    const sub = el("ul");
    sub.hidden = true;
    btn.onclick = () => {
      sub.hidden = !sub.hidden;
      btn.setAttribute("aria-expanded", String(!sub.hidden));
      if (!sub.hidden && !sub.dataset.loaded) {
        sub.dataset.loaded = "1";
        loadTree(sub, p.path).catch(fail);
      }
    };
    li.append(btn, sub);
    ul.append(li);
  }
  for (const t of b.tags) ul.append(tagButton(t, last(t.tag)));
  if (b.truncated) ul.append(el("li", "More here than shown: search to narrow.", "info"));
  if (!path && !b.paths.length && !b.tags.length) ul.append(el("li", "No tags yet.", "info"));
}

let searchTimer;
$("search").oninput = () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(search, 250);
};

async function search() {
  const text = $("search").value.trim();
  $("tree").hidden = !!text;
  $("results").hidden = !text;
  if (!text) return;
  try {
    const found = await (await api("tags?limit=100&search=" + enc(text))).json();
    if ($("search").value.trim() !== text) return; // typed on meanwhile
    $("results").replaceChildren(...found.tags.map((t) => tagButton(t, t.tag)));
    if (!found.tags.length) $("results").append(el("li", "No tag matches.", "info"));
    if (found.truncated) $("results").append(el("li", "More match than shown: type more.", "info"));
  } catch (e) {
    fail(e);
  }
}

// --- A tag ----------------------------------------------------------------------------------

function selectTag(t) {
  state.tag = t;
  history.replaceState(null, "", "#" + enc(t.tag));
  state.back = [];
  $("back").disabled = true;
  for (const b of document.querySelectorAll(".tags button[data-tag]")) {
    b.classList.toggle("selected", b.dataset.tag === t.tag);
  }
  $("empty").hidden = true;
  $("tag").hidden = false;
  $("tag-name").textContent = t.tag;
  $("tag-description").textContent = t.description || "";
  const info = $("tag-info");
  info.replaceChildren();
  const row = (k, v) => info.append(el("dt", k), el("dd", v));
  if (t.unit) row("Unit", t.unit);
  row("Codec", t.codec);
  if (t.codec !== "lossless") row("Deviation", String(t.dev) + (t.unit ? " " + t.unit : ""));
  if (t.codec !== "lossless") row("Step", String(t.step));
  row("Max gap", t.max_gap ? t.max_gap + " " + unit : "none");
  for (const [k, v] of Object.entries(t.labels || {})) row(k, v);
  if (!state.range) {
    const now = Date.now();
    state.range = { from: now - 86400000, to: now };
  }
  show();
}

async function loadCurrent() {
  const tag = state.tag.tag;
  const out = $("current");
  try {
    // A Bad value is null: there is no value to show.
    const p = await (await api("snapshot?bad=null&tag=" + enc(tag))).json();
    if (state.tag.tag !== tag) return;
    const s = severity(p.q);
    const unitText = state.tag.unit ? " " + state.tag.unit : "";
    const value = p.v === null ? "No value" : String(p.v) + unitText;
    out.replaceChildren(
      el("span", value, "value " + s),
      " ", el("span", qualityText(p.q), s),
      " at " + timeText(toMs(p.t)),
    );
  } catch (e) {
    if (!(e instanceof HttpError && e.status === 404)) throw e;
    out.textContent = "No value yet.";
  }
}

// Shows the range: its inputs, the current value, the trend and the first page of values.
function show() {
  const { from, to } = state.range;
  $("from").value = inputTime(from);
  $("to").value = inputTime(to);
  $("t-head").textContent = "t (" + unit + ")";
  say("");
  Promise.all([loadCurrent(), loadPlot(), loadRecorded(true)]).catch(fail);
}

function setRange(from, to) {
  if (!(to > from)) {
    say("The range must end after it starts.", true);
    return;
  }
  state.back.push(state.range);
  $("back").disabled = false;
  state.range = { from, to };
  show();
}

for (const b of document.querySelectorAll("#presets button")) {
  b.onclick = () => {
    const now = Date.now();
    setRange(now - Number(b.dataset.ms), now);
  };
}
$("range-form").onsubmit = (e) => {
  e.preventDefault();
  setRange(new Date($("from").value).getTime(), new Date($("to").value).getTime());
};
$("back").onclick = () => {
  state.range = state.back.pop();
  $("back").disabled = !state.back.length;
  show();
};

// The query string of the range, in the directory's unit.
function rangeQuery() {
  const { from, to } = state.range;
  return "tag=" + enc(state.tag.tag) + "&start=" + toUnit(from) + "&end=" + toUnit(to);
}

// --- The trend ------------------------------------------------------------------------------

const MARGIN = { left: 64, right: 12, top: 10, bottom: 24 };

async function loadPlot() {
  const tag = state.tag.tag;
  const range = state.range;
  // One interval per pixel: /plot gives at most four points each.
  const width = Math.max(1, Math.round($("chart").clientWidth - MARGIN.left - MARGIN.right));
  const [points, first] = await Promise.all([
    api("plot?" + rangeQuery() + "&intervals=" + width + "&bad=null").then((r) => r.json()),
    valueAt(tag, toUnit(range.from)),
  ]);
  if (state.tag.tag !== tag || state.range !== range) return;
  points.sort((a, b) => a.t - b.t);
  // The value in force at the range's start, so the line starts at the left edge.
  if (first && (!points.length || toMs(points[0].t) > range.from)) points.unshift(first);
  state.points = points.map((p) => ({ t: toMs(p.t), v: p.v, q: p.q }));
  // A held value is in force until the next point, after the range: draw it to the right edge.
  const last = state.points[state.points.length - 1];
  const edge = Math.min(range.to, Date.now());
  if (state.tag.codec === "deadband" && last && !isBad(last.q) && last.t < edge) {
    state.points.push({ ...last, t: edge });
  }
  draw();
}

// The value in force at `t` (in the directory's unit) as a point at `t`, or null if there is
// none. /interpolated gives it between two stored points; after the last one, the current
// value is in force if it is no later than `t`.
async function valueAt(tag, t) {
  const [p] = await (await api("interpolated?tag=" + enc(tag) + "&start=" + t + "&end=" + t + "&interval=1")).json();
  if (p.q !== null) return p;
  try {
    const now = await (await api("snapshot?bad=null&tag=" + enc(tag))).json();
    return BigInt(now.t) <= BigInt(t) ? { t, v: now.v, q: now.q } : null;
  } catch (e) {
    if (e instanceof HttpError && e.status === 404) return null;
    throw e;
  }
}

// Round numbers between lo and hi, about n of them.
function ticks(lo, hi, n) {
  const raw = (hi - lo) / n;
  const p = 10 ** Math.floor(Math.log10(raw));
  const step = [1, 2, 5, 10].map((m) => m * p).find((s) => s >= raw);
  const out = [];
  for (let v = Math.ceil(lo / step) * step; v <= hi; v += step) out.push(+v.toPrecision(12));
  return out;
}

const SECOND = 1000, MINUTE = 60 * SECOND, HOUR = 60 * MINUTE, DAY = 24 * HOUR;
const TIME_STEPS = [
  1, 2, 5, 10, 20, 50, 100, 200, 500,
  SECOND, 2 * SECOND, 5 * SECOND, 10 * SECOND, 15 * SECOND, 30 * SECOND,
  MINUTE, 2 * MINUTE, 5 * MINUTE, 10 * MINUTE, 15 * MINUTE, 30 * MINUTE,
  HOUR, 2 * HOUR, 3 * HOUR, 6 * HOUR, 12 * HOUR,
  DAY, 2 * DAY, 7 * DAY, 14 * DAY, 30 * DAY, 90 * DAY, 365 * DAY,
];

// Time ticks on round local times, about one per `px` pixels of `width`.
function timeTicks(from, to, width, px) {
  const step = TIME_STEPS.find((s) => (to - from) / s <= width / px) || 365 * DAY;
  // Local midnight, so day and hour ticks fall on round local times.
  const offset = -new Date(from).getTimezoneOffset() * MINUTE;
  const out = [];
  for (let t = Math.ceil((from + offset) / step) * step - offset; t <= to; t += step) out.push(t);
  return { step, ticks: out };
}

function timeLabel(t, step, from, to) {
  const d = new Date(t);
  if (step >= DAY) return d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
  const o = { hour: "2-digit", minute: "2-digit" };
  if (step < MINUTE) o.second = "2-digit";
  if (step < SECOND) o.fractionalSecondDigits = 3;
  if (to - from > DAY) Object.assign(o, { month: "2-digit", day: "2-digit" });
  return d.toLocaleString(undefined, o);
}

function draw() {
  const c = $("chart");
  const W = c.clientWidth, H = c.clientHeight, dpr = window.devicePixelRatio || 1;
  c.width = Math.round(W * dpr);
  c.height = Math.round(H * dpr);
  const g = c.getContext("2d");
  g.scale(dpr, dpr);
  const css = getComputedStyle(document.documentElement);
  const color = (name) => css.getPropertyValue(name).trim();
  const { left, right, top, bottom } = MARGIN;
  const pw = W - left - right, ph = H - top - bottom;
  const { from, to } = state.range;
  const pts = state.points;

  const values = pts.filter((p) => p.v !== null).map((p) => p.v);
  let lo = values.length ? Math.min(...values) : 0;
  let hi = values.length ? Math.max(...values) : 1;
  if (lo === hi) {
    const d = Math.abs(lo) * 0.05 || 1;
    lo -= d;
    hi += d;
  }
  const pad = (hi - lo) * 0.05;
  lo -= pad;
  hi += pad;
  const x = (t) => left + ((t - from) / (to - from)) * pw;
  const y = (v) => top + ((hi - v) / (hi - lo)) * ph;

  // Grid and labels.
  g.font = "12px system-ui, sans-serif";
  g.fillStyle = color("--muted");
  g.strokeStyle = color("--grid");
  g.lineWidth = 1;
  g.textAlign = "right";
  g.textBaseline = "middle";
  for (const v of ticks(lo, hi, Math.max(2, ph / 50))) {
    g.beginPath();
    g.moveTo(left, Math.round(y(v)) + 0.5);
    g.lineTo(left + pw, Math.round(y(v)) + 0.5);
    g.stroke();
    g.fillText(String(v), left - 6, y(v));
  }
  g.textAlign = "center";
  g.textBaseline = "top";
  const tt = timeTicks(from, to, pw, 110);
  for (const t of tt.ticks) {
    g.beginPath();
    g.moveTo(Math.round(x(t)) + 0.5, top);
    g.lineTo(Math.round(x(t)) + 0.5, top + ph);
    g.stroke();
    g.fillText(timeLabel(t, tt.step, from, to), x(t), top + ph + 6);
  }

  g.save();
  g.beginPath();
  g.rect(left, top, pw, ph);
  g.clip();

  // Bad stretches: from a Bad point to the next point (or now).
  g.fillStyle = color("--bad");
  g.globalAlpha = 0.18;
  for (let i = 0; i < pts.length; i++) {
    if (!isBad(pts[i].q)) continue;
    const end = i + 1 < pts.length ? pts[i + 1].t : Math.min(to, Date.now());
    const x0 = x(pts[i].t);
    g.fillRect(x0, top, Math.max(x(end) - x0, 2), ph);
  }
  g.globalAlpha = 1;

  // Lines, as the tag is read: straight between points, or each value held (deadband).
  // A stretch takes the worse quality of its two ends (a held one its first); none if Bad.
  const hold = state.tag.codec === "deadband";
  for (const kind of ["good", "uncertain"]) {
    g.strokeStyle = color(kind === "good" ? "--line" : "--uncertain");
    g.fillStyle = g.strokeStyle;
    g.lineWidth = 1.5;
    g.beginPath();
    for (let i = 0; i < pts.length; i++) {
      const a = pts[i], b = pts[i + 1];
      const joined = (p, n) => n && !isBad(p.q) && !isBad(n.q);
      if (!joined(a, b)) {
        // A point joined to neither neighbour is drawn as a dot.
        if (!isBad(a.q) && !(i > 0 && joined(pts[i - 1], a)) && severity(a.q) === kind) {
          g.moveTo(x(a.t) + 2, y(a.v));
          g.arc(x(a.t), y(a.v), 2, 0, 2 * Math.PI);
        }
        continue;
      }
      const q = hold ? a.q : Math.max(a.q, b.q);
      if (severity(q) !== kind) continue;
      g.moveTo(x(a.t), y(a.v));
      if (hold) {
        g.lineTo(x(b.t), y(a.v));
        g.lineTo(x(b.t), y(b.v));
      } else {
        g.lineTo(x(b.t), y(b.v));
      }
    }
    g.stroke();
  }

  if (!pts.length) {
    g.fillStyle = color("--muted");
    g.textAlign = "center";
    g.textBaseline = "middle";
    g.fillText("No values in this range", left + pw / 2, top + ph / 2);
  }

  // The stretch being dragged across.
  if (state.drag && state.drag.x1 !== undefined) {
    g.fillStyle = color("--line");
    g.globalAlpha = 0.15;
    const a = Math.min(state.drag.x0, state.drag.x1), b = Math.max(state.drag.x0, state.drag.x1);
    g.fillRect(a, top, b - a, ph);
  }
  g.restore();
}

// Drag to zoom: the stretch dragged across becomes the range.
const chart = $("chart");
const chartX = (e) => {
  const r = chart.getBoundingClientRect();
  return Math.min(Math.max(e.clientX - r.left, MARGIN.left), r.width - MARGIN.right);
};
chart.onpointerdown = (e) => {
  if (!state.tag) return;
  chart.setPointerCapture(e.pointerId);
  state.drag = { x0: chartX(e) };
};
chart.onpointermove = (e) => {
  if (!state.drag) return;
  state.drag.x1 = chartX(e);
  draw();
};
chart.onpointerup = chart.onpointercancel = (e) => {
  const d = state.drag;
  state.drag = null;
  if (!d || d.x1 === undefined || Math.abs(d.x1 - d.x0) < 5 || e.type === "pointercancel") {
    draw();
    return;
  }
  const pw = chart.clientWidth - MARGIN.left - MARGIN.right;
  const { from, to } = state.range;
  const t = (px) => from + ((px - MARGIN.left) / pw) * (to - from);
  const a = t(Math.min(d.x0, d.x1)), b = t(Math.max(d.x0, d.x1));
  setRange(Math.floor(a), Math.ceil(b));
};

let resizeTimer;
window.onresize = () => {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => state.tag && draw(), 100);
};

// --- Recorded values ------------------------------------------------------------------------

const PAGE = 200;

// A page of /recorded: the points, each with its time `t` as the exact whole number the server
// sent (a JavaScript number keeps only 53 bits, too few for nanoseconds), and `next`, exact too.
// With `bad`, a Bad point's value as `bad=` says: `null`, or `stored` (what an import reads).
async function recordedPage(start, limit, bad) {
  const { to } = state.range;
  const q = "tag=" + enc(state.tag.tag) + "&start=" + start + "&end=" + toUnit(to);
  const text = await (await api("recorded?" + q + "&limit=" + limit + "&bad=" + bad)).text();
  const page = JSON.parse(text);
  const times = text.match(/"t":-?\d+/g) || [];
  page.points.forEach((p, i) => (p.t = times[i].slice(4)));
  const next = text.match(/"next":(-?\d+)/);
  page.next = next ? next[1] : null;
  return page;
}

async function loadRecorded(first) {
  const tag = state.tag.tag;
  const range = state.range;
  const body = $("recorded").tBodies[0];
  const start = first ? toUnit(range.from) : state.next;
  const page = await recordedPage(start, PAGE, "null");
  if (state.tag.tag !== tag || state.range !== range) return;
  if (first) body.replaceChildren();
  for (const p of page.points) {
    const s = severity(p.q);
    const tr = el("tr", undefined, s === "good" ? "" : s);
    tr.append(
      el("td", timeText(toMs(p.t))),
      el("td", p.t, "num"),
      el("td", p.v === null ? "" : String(p.v), "num"),
      el("td", qualityText(p.q)),
    );
    body.append(tr);
  }
  if (first && !page.points.length) {
    const tr = el("tr");
    const td = el("td", "No values in this range.");
    td.colSpan = 4;
    tr.append(td);
    body.append(tr);
  }
  state.next = page.next;
  $("more").hidden = page.next === null;
}

$("more").onclick = () => loadRecorded(false).catch(fail);

// The whole range as CSV, as `vajradb-cli export` writes it (so `vajradb-cli import` reads it
// back): tag, t in the directory's unit, value, quality.
$("csv").onclick = async () => {
  const tag = state.tag.tag;
  const quoted = /[",\r\n]/.test(tag) ? '"' + tag.replace(/"/g, '""') + '"' : tag;
  const lines = ["tag,t_" + unit + ",value,quality\n"];
  let start = toUnit(state.range.from);
  $("csv").disabled = true;
  try {
    while (start !== null) {
      say("Downloading… " + (lines.length - 1) + " values");
      const page = await recordedPage(start, 100000, "stored");
      for (const p of page.points) lines.push(quoted + "," + p.t + "," + p.v + "," + p.q + "\n");
      start = page.next;
    }
    const a = el("a");
    a.href = URL.createObjectURL(new Blob(lines, { type: "text/csv" }));
    a.download = tag.replace(/[^\w.-]+/g, "_") + ".csv";
    a.click();
    setTimeout(() => URL.revokeObjectURL(a.href), 10000);
    say("Downloaded " + (lines.length - 1) + " values.");
  } catch (e) {
    fail(e);
  } finally {
    $("csv").disabled = false;
  }
};

// The tag a link names (`#plant%2Farea1%2FTI-101`), if the catalog has it.
async function openLinked(name) {
  const found = await (await api("tags?limit=10000&search=" + enc(name))).json();
  const t = found.tags.find((t) => t.tag === name);
  if (t) selectTag(t);
  else say("No tag " + name, true);
}

// --- Start ----------------------------------------------------------------------------------

async function start() {
  say("");
  try {
    // Any GET /tags carries the unit; this one asks for a single tag.
    const r = await api("tags?limit=1");
    unit = r.headers.get("vajradb-time-unit") || "ms";
    await loadTree($("tree"), "");
    if ($("search").value.trim()) await search();
    if (state.tag) show();
    else if (location.hash.length > 1) await openLinked(decodeURIComponent(location.hash.slice(1)));
  } catch (e) {
    fail(e);
  }
}

start();
