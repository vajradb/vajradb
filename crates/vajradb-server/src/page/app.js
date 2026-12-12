// The VajraDB web page: browses the tag tree, shows a tag, its trend and its recorded values,
// through the HTTP API only (docs/user/web.md). No framework and no build step.
"use strict";

const $ = (id) => document.getElementById(id);
const TOKEN_KEY = "vajradb-token";
let token = sessionStorage.getItem(TOKEN_KEY) || "";

// The data directory's time unit (the `vajradb-time-unit` header of `GET /tags`), and how a
// time in it relates to milliseconds: t = ms * mul / div. Times are kept and sent as exact
// whole numbers (BigInt), so a range in `us` or `ns` can be narrower than a millisecond;
// JavaScript dates, which the times shown come from, hold milliseconds.
let unit = "ms";
const UNITS = { s: [1n, 1000n], ms: [1n, 1n], us: [1000n, 1n], ns: [1000000n, 1n] };
const toUnit = (ms) => {
  const [mul, div] = UNITS[unit];
  return (BigInt(Math.floor(ms)) * mul) / div;
};
// Milliseconds, with a fraction for a finer unit.
const msOf = (t) => {
  const [mul, div] = UNITS[unit];
  const n = BigInt(t) * div;
  return Number(n / mul) + Number(n % mul) / Number(mul);
};
// The digits of `t` below a millisecond ("" in `s` and `ms`), shown after the milliseconds.
const subMs = (t) => {
  const mul = UNITS[unit][0];
  if (mul === 1n) return "";
  return (((BigInt(t) % mul) + mul) % mul).toString().padStart(mul.toString().length - 1, "0");
};
const nowUnit = () => toUnit(Date.now());
// Steps of the unit in a second (1, 1000, 10^6, 10^9), and so the digits after the second.
const perSecond = () => (1000n * UNITS[unit][0]) / UNITS[unit][1];

// What is on screen: the selected tag (its details, current value and recorded values), the
// tags on the trend (the selected one first) and their points, the range (in the directory's
// unit; `live`, its length, when it ends now and moves on) and the ranges before it, where the
// next page of recorded values starts, the drag and the time under the cursor.
const state = {
  tag: null, trend: [], series: [], range: null, back: [], next: null, drag: null, hover: null,
  shown: 0, loads: 0, loading: false, axis: null, dirty: false, live: null,
};
const MAX_TREND = 6;

// --- Talking to the server ----------------------------------------------------------------

class HttpError extends Error {
  constructor(status, text) {
    super(text || "HTTP " + status);
    this.status = status;
  }
}

// GETs `path` (relative to the page) with the token, if there is one. A 401 asks for a token.
async function api(path, signal) {
  const headers = token ? { Authorization: "Bearer " + token } : {};
  const r = await fetch(path, { headers, signal });
  if (r.status === 401) {
    askToken(token ? "The server does not accept this token." : "This server needs a token.");
    throw new HttpError(401, "a token is needed");
  }
  if (!r.ok) throw new HttpError(r.status, await r.text());
  return r;
}

// An answer's JSON, each `"t"` in it (in order: one per point) and `next` as the exact whole
// numbers the server sent (a JavaScript number keeps only 53 bits, too few for nanoseconds).
async function exact(path) {
  const text = await (await api(path)).text();
  const value = JSON.parse(text);
  const times = (text.match(/"t":-?\d+/g) || []).map((m) => BigInt(m.slice(4)));
  const next = text.match(/"next":(-?\d+)/);
  return { value, times, next: next ? BigInt(next[1]) : null };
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

// A local time, with `extra` digits after the milliseconds.
function timeText(ms, extra = "", o = {
  year: "numeric", month: "2-digit", day: "2-digit",
  hour: "2-digit", minute: "2-digit", second: "2-digit", fractionalSecondDigits: 3,
}) {
  const parts = new Intl.DateTimeFormat(undefined, o).formatToParts(new Date(ms));
  return parts.map((p) => (p.type === "fractionalSecond" ? p.value + extra : p.value)).join("");
}
// A time in the directory's unit, to its last digit.
const fullTime = (t) => timeText(msOf(t), subMs(t));

// A time in the directory's unit as the From and To boxes show it: local, with the fraction
// of the second to the unit's last digit when there is one.
function inputTime(t) {
  const ps = perSecond();
  const frac = ((BigInt(t) % ps) + ps) % ps;
  const d = new Date(Number((BigInt(t) - frac) / ps) * 1000);
  const p = (n) => String(n).padStart(2, "0");
  const digits = ps.toString().length - 1;
  const f = frac ? "." + frac.toString().padStart(digits, "0") : "";
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())} ${p(d.getHours())}:${p(d.getMinutes())}:${p(d.getSeconds())}${f}`;
}

// The time a From or To box holds, exact in the directory's unit; throws if it is not one.
function parseTime(text) {
  const m = text.trim().match(/^(\d{4})-(\d\d)-(\d\d)[T ](\d\d):(\d\d)(?::(\d\d)(?:\.(\d+))?)?$/);
  if (!m) throw new Error("A time is YYYY-MM-DD HH:MM:SS, with a fraction of the second if wanted: " + text);
  const [, y, mo, d, h, mi, s = "0", f = ""] = m;
  const ms = new Date(+y, mo - 1, +d, +h, +mi, +s).getTime();
  const ps = perSecond();
  const digits = ps.toString().length - 1;
  if (f.replace(/0+$/, "").length > digits) {
    throw new Error("At most " + digits + " digits after the second in a directory in " + unit + ": " + text);
  }
  const frac = f ? BigInt(f.padEnd(digits, "0").slice(0, digits) || "0") : 0n;
  return (BigInt(ms / 1000) * ps) + frac;
}

// --- The tag tree and search ----------------------------------------------------------------

// A tag's entry: its name, which selects it, and + to add it to the trend.
function tagButton(t, label) {
  const b = el("button", label);
  b.type = "button";
  b.dataset.tag = t.tag;
  b.title = t.tag;
  b.onclick = () => selectTag(t);
  if (state.tag && state.tag.tag === t.tag) b.classList.add("selected");
  const add = el("button", "+", "add");
  add.type = "button";
  add.title = "Add " + t.tag + " to the trend";
  add.setAttribute("aria-label", add.title);
  add.onclick = () => addToTrend(t);
  const li = el("li", undefined, "tag");
  li.append(b, add);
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
    btn.dataset.path = p.path;
    btn.append(el("span", "(" + p.tags + ")", "count"));
    btn.setAttribute("aria-expanded", "false");
    const sub = el("ul");
    sub.hidden = true;
    btn.onclick = () => {
      sub.hidden = !sub.hidden;
      btn.setAttribute("aria-expanded", String(!sub.hidden));
      if (!sub.hidden && !sub.dataset.loaded) {
        sub.dataset.loaded = "1";
        sub.loading = loadTree(sub, p.path).catch(fail);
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

// Opens the folders above a tag in the tree, so a linked tag shows where it is.
async function reveal(name) {
  const parts = name.split("/");
  for (let i = 1; i < parts.length; i++) {
    const path = parts.slice(0, i).join("/");
    const btn = [...$("tree").querySelectorAll("button.folder")].find((b) => b.dataset.path === path);
    if (!btn) return;
    if (btn.getAttribute("aria-expanded") !== "true") btn.click();
    await btn.nextElementSibling.loading;
  }
}

// --- A tag ----------------------------------------------------------------------------------

function selectTag(t, trend = [t]) {
  state.tag = t;
  state.trend = trend;
  state.axis = null;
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
  if (!state.range) state.range = liveRange(86400000);
  show();
}

// Adds a tag to the trend (or selects it, if none is shown), at most MAX_TREND of them.
function addToTrend(t) {
  if (!state.tag) return selectTag(t);
  if (state.trend.some((s) => s.tag === t.tag)) return;
  if (state.trend.length >= MAX_TREND) {
    say("At most " + MAX_TREND + " tags on the trend.", true);
    return;
  }
  state.trend.push(t);
  trendChanged();
}

function trendChanged() {
  legend();
  link();
  subscribe();
  loadTrend().catch(fail);
}

// The page's link: the trend's tags and its range, `#tag=a&tag=b&from=t&to=t` (times exact in
// the directory's unit) or `&last=length` for a range that ends now. openLinked reads it back.
function link() {
  const p = new URLSearchParams();
  for (const t of state.trend) p.append("tag", t.tag);
  const r = state.range;
  if (r.live) p.set("last", r.live);
  else {
    p.set("from", r.from);
    p.set("to", r.to);
  }
  const hash = "#" + p.toString();
  if (location.hash !== hash) history.replaceState(null, "", hash);
}

// The trend's tags, each in its colour; choosing one shows its value axis, and any but the
// selected one can be taken off.
function legend() {
  const box = $("legend");
  box.hidden = state.trend.length < 2;
  if (!state.trend.some((t) => t.tag === state.axis)) state.axis = state.trend[0].tag;
  box.replaceChildren(...state.trend.map((t, i) => {
    const s = el("span", undefined, "key");
    const name = el("button", t.tag, "name");
    name.type = "button";
    name.title = "Show the value axis of " + t.tag;
    name.setAttribute("aria-pressed", String(t.tag === state.axis));
    name.onclick = () => {
      state.axis = t.tag;
      legend();
      if (state.series.length) draw();
    };
    s.append(el("i", undefined, "s" + i), name);
    if (i > 0) {
      const x = el("button", "×");
      x.type = "button";
      x.title = "Take " + t.tag + " off the trend";
      x.setAttribute("aria-label", x.title);
      x.onclick = () => {
        state.trend = state.trend.filter((u) => u !== t);
        trendChanged();
      };
      s.append(x);
    }
    return s;
  }));
}

async function loadCurrent() {
  const tag = state.tag.tag;
  const out = $("current");
  try {
    // A Bad value is null: there is no value to show.
    const { value: p, times } = await exact("snapshot?bad=null&tag=" + enc(tag));
    if (state.tag.tag !== tag) return;
    showCurrent(p.v, p.q, times[0]);
  } catch (e) {
    if (!(e instanceof HttpError && e.status === 404)) throw e;
    out.textContent = "No value yet.";
  }
}

function showCurrent(v, q, t) {
  const s = severity(q);
  const unitText = state.tag.unit ? " " + state.tag.unit : "";
  const value = v === null ? "No value" : String(v) + unitText;
  $("current").replaceChildren(
    el("span", value, "value " + s),
    " ", el("span", qualityText(q), s),
    " at " + fullTime(t),
  );
}

// Shows the range: its inputs, the current value, the trend and the first page of values.
function show() {
  showInputs();
  $("t-head").textContent = "t (" + unit + ")";
  say("");
  legend();
  link();
  subscribe();
  state.shown++;
  Promise.all([loadCurrent(), loadTrend(), loadRecorded(true)]).catch(fail);
}

function showInputs() {
  if ([$("from"), $("to")].includes(document.activeElement)) return; // being typed in
  $("from").value = inputTime(state.range.from);
  $("to").value = inputTime(state.range.to);
}

// The last `ms` milliseconds, moving on while the page is open.
function liveRange(ms) {
  const to = nowUnit();
  const live = toUnit(ms) || 1n;
  return { from: to - live, to, live };
}

function setRange(range) {
  if (!(range.to > range.from)) {
    say("The range must end after it starts.", true);
    return;
  }
  state.back.push(state.range);
  $("back").disabled = false;
  state.range = range;
  show();
}

for (const b of document.querySelectorAll("#presets button")) {
  b.onclick = () => setRange(liveRange(Number(b.dataset.ms)));
}
$("range-form").onsubmit = (e) => {
  e.preventDefault();
  try {
    setRange({ from: parseTime($("from").value), to: parseTime($("to").value), live: null });
  } catch (err) {
    say(err.message, true);
  }
};
$("back").onclick = () => {
  state.range = state.back.pop();
  $("back").disabled = !state.back.length;
  show();
};

// New readings of the trend's tags, from `GET /subscribe` (read with fetch, which can send
// the token as every request does): each moves the current value on, and a range that ends
// now is read again with it, at most once a second, and otherwise once a pixel's time has
// passed. Without a subscription (refused, or ended), the current value and a range that
// ends now are read again every 5 seconds, and it is tried again.
const REFRESH_MS = 5000;
let since = 0; // when a subscription was last tried or lost, or the values last read

function subscribe() {
  const tags = state.trend.map((t) => t.tag);
  const key = tags.join("\n");
  if (state.live && state.live.key === key) return;
  if (state.live) state.live.stop.abort();
  const live = { key, stop: new AbortController(), on: false };
  state.live = live;
  since = Date.now();
  listen(live, tags).catch((e) => {
    if (e.name !== "AbortError" && !(e instanceof HttpError && e.status === 401)) console.warn(e);
  }).finally(() => {
    live.on = false;
    since = Date.now();
    if (state.live === live) state.live = null;
  });
}

async function listen(live, tags) {
  const r = await api("subscribe?" + tags.map((t) => "tag=" + enc(t)).join("&"), live.stop.signal);
  live.on = true;
  const reader = r.body.pipeThrough(new TextDecoderStream()).getReader();
  let text = "";
  for (;;) {
    const { value, done } = await reader.read();
    if (done) return;
    text += value;
    let end;
    while ((end = text.indexOf("\n\n")) >= 0) {
      const lines = text.slice(0, end).split("\n");
      text = text.slice(end + 2);
      const field = (name) => lines.filter((l) => l.startsWith(name + ":")).map((l) => l.slice(name.length + 1).trim()).join("\n");
      if (field("event") === "reading") received(field("data"));
      else if (field("event") === "dropped") return;
    }
  }
}

// A reading event: the current value if it is the selected tag's and not late, and a mark
// that the trend has new readings, if they fall in its range.
function received(data) {
  const r = JSON.parse(data);
  const t = BigInt(data.match(/"t":(-?\d+)/)[1]); // exact, as `exact` reads times
  if (state.tag && r.tag === state.tag.tag && !r.late) showCurrent(isBad(r.q) ? null : r.v, r.q, t);
  const range = state.range;
  if (range && (range.live || (t >= range.from && t <= range.to))) state.dirty = true;
}

setInterval(() => {
  if (!state.tag || document.hidden || state.drag) return;
  const on = !!(state.live && state.live.on);
  if (!on) {
    if (Date.now() - since < REFRESH_MS) return;
    since = Date.now();
    loadCurrent().catch(fail);
    if (!state.live) subscribe();
  }
  const { live, from, to } = state.range;
  const pixel = (to - from) / BigInt(Math.max(1, $("chart").clientWidth));
  const due = on ? state.dirty || (live && nowUnit() - to > pixel) : !!live;
  if (!due || state.loading) return;
  state.dirty = false;
  if (live) {
    const now = nowUnit();
    state.range = { from: now - live, to: now, live };
    showInputs();
  }
  loadTrend().catch(fail);
}, 1000);

// --- The trend ------------------------------------------------------------------------------

const MARGIN = { left: 64, right: 12, top: 10, bottom: 24 };

// The value in force at `t` as a point at `t`, or null if there is none. /interpolated gives
// it between two stored points; after the last one, with `current`, the current value is in
// force if it is no later than `t`.
async function valueAt(tag, t, current) {
  const at = await exact("interpolated?tag=" + enc(tag) + "&start=" + t + "&end=" + t + "&interval=1");
  const p = at.value[0];
  if (p.q !== null) return { t, v: p.v, q: p.q };
  if (!current) return null;
  try {
    const now = await exact("snapshot?bad=null&tag=" + enc(tag));
    return now.times[0] <= t ? { t, v: now.value.v, q: now.value.q } : null;
  } catch (e) {
    if (e instanceof HttpError && e.status === 404) return null;
    throw e;
  }
}

// A trend tag's points over `range`, their times as numbers counted from its start: the
// value in force at the start, /plot's points (one interval per pixel: at most four points
// each) and the value at the right edge (or now): interpolated, or for a held tag the last
// value, held.
async function loadSeries(t, range, width) {
  const q = "tag=" + enc(t.tag) + "&start=" + range.from + "&end=" + range.to;
  const now = nowUnit();
  const edge = range.to < now ? range.to : now;
  const [plot, first, last] = await Promise.all([
    exact("plot?" + q + "&intervals=" + width + "&bad=null"),
    valueAt(t.tag, range.from, true),
    edge > range.from ? valueAt(t.tag, edge, t.codec === "deadband") : null,
  ]);
  const pts = plot.value.map((p, i) => ({ t: plot.times[i], v: p.v, q: p.q }));
  if (first && (!pts.length || pts[0].t > range.from)) pts.unshift(first);
  if (last && pts.length && pts[pts.length - 1].t < edge) pts.push(last);
  return { tag: t, pts: pts.map((p) => ({ t: Number(p.t - range.from), v: p.v, q: p.q })) };
}

async function loadTrend() {
  const n = ++state.loads;
  const range = state.range;
  const width = Math.max(1, Math.round($("chart").clientWidth - MARGIN.left - MARGIN.right));
  state.loading = true;
  try {
    const series = await Promise.all(state.trend.map((t) => loadSeries(t, range, width)));
    if (n !== state.loads) return;
    state.series = series;
    draw();
  } finally {
    if (n === state.loads) state.loading = false;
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

// Time ticks on round local times, about one per `px` pixels of `width`, each as its offset
// from the range's start (in the directory's unit) and its label.
function timeTicks(width, px) {
  const { from, to } = state.range;
  const span = Number(to - from);
  const perMs = Number(UNITS[unit][0]) / Number(UNITS[unit][1]);
  const fromMs = msOf(from), toMs = msOf(to);
  const out = [];
  if ((toMs - fromMs) / (width / px) < 1 && perMs > 1) {
    // Below a millisecond (`us`, `ns`): steps of 1, 2, 5 × 10^k in the unit.
    const raw = span / (width / px);
    const p = 10 ** Math.floor(Math.log10(raw));
    const step = BigInt(Math.max(1, [1, 2, 5, 10].map((m) => m * p).find((s) => s >= raw)));
    const o = { second: "2-digit", fractionalSecondDigits: 3 }; // the minute is on the inputs
    for (let t = ((from + step - 1n) / step) * step; t <= to; t += step) {
      out.push({ off: Number(t - from), label: timeText(msOf(t), subMs(t), o) });
    }
    return out;
  }
  const step = TIME_STEPS.find((s) => (toMs - fromMs) / s <= width / px) || 365 * DAY;
  // Local midnight, so day and hour ticks fall on round local times.
  const offset = -new Date(fromMs).getTimezoneOffset() * MINUTE;
  for (let t = Math.ceil((fromMs + offset) / step) * step - offset; t <= toMs; t += step) {
    out.push({ off: (t - fromMs) * perMs, label: timeLabel(t, step, toMs - fromMs) });
  }
  return out;
}

function timeLabel(t, step, length) {
  const d = new Date(t);
  if (step >= DAY) return d.toLocaleDateString(undefined, { month: "short", day: "numeric" });
  const o = { hour: "2-digit", minute: "2-digit" };
  if (step < MINUTE) o.second = "2-digit";
  if (step < SECOND) o.fractionalSecondDigits = 3;
  if (length > DAY) Object.assign(o, { month: "2-digit", day: "2-digit" });
  return d.toLocaleString(undefined, o);
}

// A series' value at `off` as it is drawn: its point there, else straight between the points
// either side, or the one before held; with the quality of the stretch. Null where none is.
function valueOn(pts, off, hold) {
  let i = -1;
  while (i + 1 < pts.length && pts[i + 1].t <= off) i++;
  if (i < 0) return null;
  const a = pts[i], b = pts[i + 1];
  if (a.t === off || (hold && b)) return { v: isBad(a.q) ? null : a.v, q: a.q };
  if (!b) return null;
  const q = Math.max(a.q, b.q);
  if (isBad(q) || a.v === null || b.v === null) return { v: null, q };
  return { v: a.v + ((b.v - a.v) * (off - a.t)) / (b.t - a.t), q };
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
  const span = Number(state.range.to - state.range.from);
  const several = state.series.length > 1;
  const H0 = H - MARGIN.top - MARGIN.bottom;

  // Each series scaled to its own values; the axis is the one chosen in the legend.
  const scales = state.series.map(({ pts }) => {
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
    return { lo, hi, y: (v) => MARGIN.top + ((hi - v) / (hi - lo)) * H0 };
  });

  // The value axis' labels, and a left margin wide enough for them.
  g.font = "12px system-ui, sans-serif";
  const a = Math.max(0, state.series.findIndex((s) => s.tag.tag === state.axis));
  const labels = scales.length ? ticks(scales[a].lo, scales[a].hi, Math.max(2, H0 / 50)) : [];
  MARGIN.left = Math.max(64, ...labels.map((v) => g.measureText(String(v)).width + 12));
  const { left, right, top, bottom } = MARGIN;
  const pw = W - left - right, ph = H - top - bottom;
  const x = (off) => left + (off / span) * pw;

  // Grid and labels.
  g.strokeStyle = color("--grid");
  g.lineWidth = 1;
  if (scales.length) {
    const { y } = scales[a];
    g.fillStyle = color(several ? "--s" + a : "--muted");
    g.textAlign = "right";
    g.textBaseline = "middle";
    for (const v of labels) {
      g.beginPath();
      g.moveTo(left, Math.round(y(v)) + 0.5);
      g.lineTo(left + pw, Math.round(y(v)) + 0.5);
      g.stroke();
      g.fillText(String(v), left - 6, y(v));
    }
  }
  g.fillStyle = color("--muted");
  g.textAlign = "center";
  g.textBaseline = "top";
  for (const { off, label } of timeTicks(pw, 110)) {
    g.beginPath();
    g.moveTo(Math.round(x(off)) + 0.5, top);
    g.lineTo(Math.round(x(off)) + 0.5, top + ph);
    g.stroke();
    g.fillText(label, x(off), top + ph + 6);
  }

  g.save();
  g.beginPath();
  g.rect(left, top, pw, ph);
  g.clip();

  // Bad stretches: from a Bad point to the next point (or now).
  const now = Number(nowUnit() - state.range.from);
  g.fillStyle = color("--bad");
  g.globalAlpha = several ? 0.1 : 0.18;
  for (const { pts } of state.series) {
    for (let i = 0; i < pts.length; i++) {
      if (!isBad(pts[i].q)) continue;
      const end = i + 1 < pts.length ? pts[i + 1].t : Math.min(span, now);
      const x0 = x(pts[i].t);
      g.fillRect(x0, top, Math.max(x(end) - x0, 2), ph);
    }
  }
  g.globalAlpha = 1;

  // Lines, as each tag is read: straight between points, or each value held (deadband).
  // A stretch takes the worse quality of its two ends (a held one its first): dashed if
  // Uncertain, none if Bad.
  state.series.forEach(({ tag, pts }, s) => {
    const y = scales[s].y;
    const hold = tag.codec === "deadband";
    g.strokeStyle = g.fillStyle = color("--s" + s);
    g.lineWidth = 1.5;
    for (const kind of ["good", "uncertain"]) {
      g.setLineDash(kind === "good" ? [] : [5, 4]);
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
    g.setLineDash([]);
  });

  if (!state.series.some(({ pts }) => pts.length)) {
    g.fillStyle = color("--muted");
    g.textAlign = "center";
    g.textBaseline = "middle";
    g.fillText("No values in this range", left + pw / 2, top + ph / 2);
  }

  // The stretch being dragged across.
  if (state.drag && state.drag.x1 !== undefined) {
    g.fillStyle = color("--s0");
    g.globalAlpha = 0.15;
    const a = Math.min(state.drag.x0, state.drag.x1), b = Math.max(state.drag.x0, state.drag.x1);
    g.fillRect(a, top, b - a, ph);
    g.globalAlpha = 1;
  }

  // The time under the cursor, and each tag's value there.
  const readout = $("readout");
  readout.replaceChildren();
  if (state.hover !== null && !state.drag) {
    const off = Math.round(((state.hover - left) / pw) * span);
    g.strokeStyle = color("--muted");
    g.beginPath();
    g.moveTo(Math.round(x(off)) + 0.5, top);
    g.lineTo(Math.round(x(off)) + 0.5, top + ph);
    g.stroke();
    readout.append(el("span", fullTime(state.range.from + BigInt(off)), "time"));
    state.series.forEach(({ tag: t, pts }, s) => {
      const at = valueOn(pts, off, t.codec === "deadband");
      const item = el("span", undefined, "key");
      if (several) item.append(el("i", undefined, "s" + s), t.tag + ": ");
      if (!at) {
        item.append("no value");
      } else {
        const sev = severity(at.q);
        const value = at.v === null ? "no value" : +at.v.toPrecision(12) + (t.unit ? " " + t.unit : "");
        item.append(el("span", value, "value " + sev), " ", el("span", qualityText(at.q), sev));
        if (at.v !== null) {
          g.fillStyle = color("--s" + s);
          g.beginPath();
          g.arc(x(off), scales[s].y(at.v), 3.5, 0, 2 * Math.PI);
          g.fill();
        }
      }
      readout.append(item);
    });
  }
  g.restore();
}

// Drag to zoom: the stretch dragged across becomes the range. Hovering (or a tap) shows the
// values under the cursor.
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
  if (!state.tag) return;
  if (state.drag) state.drag.x1 = chartX(e);
  else if (e.pointerType === "mouse") state.hover = chartX(e);
  else return;
  draw();
};
chart.onpointerleave = (e) => {
  if (e.pointerType !== "mouse" || state.drag || state.hover === null) return;
  state.hover = null;
  draw();
};
chart.onpointerup = chart.onpointercancel = (e) => {
  const d = state.drag;
  state.drag = null;
  if (!d) return;
  if (d.x1 === undefined || Math.abs(d.x1 - d.x0) < 5 || e.type === "pointercancel") {
    if (e.type === "pointerup") state.hover = chartX(e); // a tap shows the values there
    draw();
    return;
  }
  const pw = chart.clientWidth - MARGIN.left - MARGIN.right;
  const { from, to } = state.range;
  const span = Number(to - from);
  const t = (px) => from + BigInt(Math.round(((px - MARGIN.left) / pw) * span));
  let a = t(Math.min(d.x0, d.x1)), b = t(Math.max(d.x0, d.x1));
  if (b <= a) b = a + 1n; // the narrowest range: one step of the unit
  setRange({ from: a, to: b, live: null });
};

let resizeTimer;
window.onresize = () => {
  clearTimeout(resizeTimer);
  resizeTimer = setTimeout(() => state.tag && draw(), 100);
};

// --- Recorded values ------------------------------------------------------------------------

const PAGE = 200;

// A page of /recorded: the points, each with its exact time `t`, and `next`, exact too. With
// `bad`, a Bad point's value as `bad=` says: `null`, or `stored` (what an import reads).
async function recordedPage(start, limit, bad) {
  const q = "tag=" + enc(state.tag.tag) + "&start=" + start + "&end=" + state.range.to;
  const page = await exact("recorded?" + q + "&limit=" + limit + "&bad=" + bad);
  page.value.points.forEach((p, i) => (p.t = page.times[i]));
  return { points: page.value.points, next: page.next };
}

async function loadRecorded(first) {
  const tag = state.tag.tag;
  const shown = state.shown;
  const body = $("recorded").tBodies[0];
  const start = first ? state.range.from : state.next;
  const page = await recordedPage(start, PAGE, "null");
  if (state.tag.tag !== tag || state.shown !== shown) return;
  if (first) body.replaceChildren();
  for (const p of page.points) {
    const s = severity(p.q);
    const tr = el("tr", undefined, s === "good" ? "" : s);
    tr.append(
      el("td", fullTime(p.t)),
      el("td", p.t.toString(), "num"),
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

// The selected tag's whole range as CSV, as `vajradb-cli export` writes it (so
// `vajradb-cli import` reads it back): tag, t in the directory's unit, value, quality.
$("csv").onclick = async () => {
  const tag = state.tag.tag;
  const quoted = /[",\r\n]/.test(tag) ? '"' + tag.replace(/"/g, '""') + '"' : tag;
  const lines = ["tag,t_" + unit + ",value,quality\n"];
  let start = state.range.from;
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

// What a link names: its tags, if the catalog has them, the first selected, and its range
// (see `link`), its folders opened in the tree, and with `search=` text typed in the search box.
// A link from before, `#plant%2Farea1%2FTI-101`, names one tag.
async function openLinked() {
  const hash = location.hash.slice(1);
  const p = new URLSearchParams(hash.includes("=") ? hash : "tag=" + hash);
  const trend = [];
  for (const name of p.getAll("tag").slice(0, MAX_TREND)) {
    const found = await (await api("tags?limit=10000&search=" + enc(name))).json();
    const t = found.tags.find((t) => t.tag === name);
    if (t) trend.push(t);
    else say("No tag " + name, true);
  }
  if (p.get("search")) {
    $("search").value = p.get("search");
    await search();
  }
  if (!trend.length) return;
  await reveal(trend[0].tag);
  const whole = (k) => (/^-?\d+$/.test(p.get(k) || "") ? BigInt(p.get(k)) : null);
  const [from, to, last] = [whole("from"), whole("to"), whole("last")];
  if (last > 0n) {
    const now = nowUnit();
    state.range = { from: now - last, to: now, live: last };
  } else if (from !== null && to !== null && to > from) {
    state.range = { from, to, live: null };
  }
  selectTag(trend[0], trend);
}

// A link pasted into the address bar of an open page.
window.onhashchange = () => openLinked().catch(fail);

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
    else if (location.hash.length > 1) await openLinked();
  } catch (e) {
    fail(e);
  }
}

start();
