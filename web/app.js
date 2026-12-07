import {
  applySuggestion,
  parseInputState,
  parseWindow,
  paramsToPills,
  pillToText,
  pillsToParams,
  scopeCacheKey,
  textToPill,
} from "./query.js";

const TOKEN_KEY = "amlog_token";
const RANGE_SECONDS = {
  "1h": 3600,
  "6h": 6 * 3600,
  "24h": 24 * 3600,
  "7d": 7 * 86400,
  "30d": 30 * 86400,
};

const state = {
  tab: "history",
  pills: [],
  range: "7d",
  from: null,
  to: null,
  offset: 0,
  limit: 1000,
  view: "grouped",
  total: 0,
  rows: [],
  keysCache: new Map(),
};

let token = localStorage.getItem(TOKEN_KEY) || "";
let tokenPrompt = null;
let loadSeq = 0;
let suggestSeq = 0;

const $ = (id) => document.getElementById(id);
const tableWrap = $("table-wrap");
const statusEl = $("status");
const showingEl = $("showing");
const prevBtn = $("prev");
const nextBtn = $("next");

function el(tag, props = {}, children = []) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props)) {
    if (key === "class") node.className = value;
    else if (key === "text") node.textContent = value;
    else if (key.startsWith("on") && typeof value === "function") {
      node.addEventListener(key.slice(2), value);
    } else if (value != null) {
      node.setAttribute(key, value);
    }
  }
  for (const child of children) node.append(child);
  return node;
}

function setStatus(message, isError = false) {
  statusEl.textContent = message;
  statusEl.classList.toggle("error", isError);
}

function askToken() {
  if (tokenPrompt) return tokenPrompt;
  const dialog = $("token-dialog");
  const input = $("token-input");
  tokenPrompt = new Promise((resolve) => {
    input.value = token;
    $("token-clear").hidden = !token;
    dialog.returnValue = "";
    const onClose = () => {
      dialog.removeEventListener("close", onClose);
      tokenPrompt = null;
      if (dialog.returnValue === "save") {
        token = input.value.trim();
        localStorage.setItem(TOKEN_KEY, token);
        renderTokenButton();
        resolve(true);
      } else if (dialog.returnValue === "clear") {
        token = "";
        localStorage.removeItem(TOKEN_KEY);
        renderTokenButton();
        resolve(false);
      } else {
        resolve(false);
      }
    };
    dialog.addEventListener("close", onClose);
    dialog.showModal();
    input.focus();
  });
  return tokenPrompt;
}

function renderTokenButton() {
  $("token-btn").hidden = !token;
}

async function api(path, params, signal) {
  const url = new URL(path, location.origin);
  if (params) {
    for (const [key, value] of params) url.searchParams.append(key, value);
  }
  const headers = {};
  if (token) headers.Authorization = `Bearer ${token}`;

  const res = await fetch(url, { headers, signal });
  if (res.status === 401) {
    if (await askToken()) return api(path, params, signal);
    throw new Error("Unauthorized");
  }
  if (!res.ok) {
    let message = `${res.status} ${res.statusText}`;
    try {
      const body = await res.json();
      if (body.message) message = body.message;
    } catch {
      // Non-JSON error body; keep the status line.
    }
    throw new Error(message);
  }
  return res;
}

function currentWindow() {
  if (state.range) {
    const now = Math.floor(Date.now() / 1000);
    return { from: now - RANGE_SECONDS[state.range], to: now };
  }
  return { from: state.from, to: state.to };
}

function metadataScopeParams() {
  const params = new URLSearchParams();
  if (state.tab === "active") {
    params.set("state", "FIRING");
  } else {
    const { from, to } = currentWindow();
    if (from != null) params.set("from", from);
    if (to != null) params.set("to", to);
  }
  return params;
}

function incidentParams(extra = {}) {
  const params = pillsToParams(state.pills);
  const { from, to } = currentWindow();
  if (from != null) params.set("from", from);
  if (to != null) params.set("to", to);
  if (state.view === "stream") params.set("view", "stream");
  for (const [key, value] of Object.entries(extra)) params.set(key, value);
  return params;
}

function writeUrl() {
  const params = pillsToParams(state.pills);
  if (state.range) {
    params.set("range", state.range);
  } else {
    if (state.from != null) params.set("from", state.from);
    if (state.to != null) params.set("to", state.to);
  }
  if (state.offset) params.set("offset", state.offset);
  if (state.view !== "grouped") params.set("view", state.view);
  const qs = params.toString();
  history.replaceState(null, "", qs ? `?${qs}` : location.pathname);
}

function readUrl() {
  const params = new URLSearchParams(location.search);
  state.pills = paramsToPills(params);
  state.offset = Math.max(0, Number(params.get("offset")) || 0);
  state.view = params.get("view") === "stream" ? "stream" : "grouped";

  const range = params.get("range");
  if (range && RANGE_SECONDS[range]) {
    state.range = range;
  } else if (params.has("from") || params.has("to")) {
    const { from, to } = parseWindow(params);
    state.range = null;
    state.from = from;
    state.to = to;
    if (from != null) $("custom-from").value = toLocalInput(from);
    if (to != null) $("custom-to").value = toLocalInput(to);
  }
}

// Local time as YYYY-MM-DD HH:mm:ss (24-hour), so columns line up.
function formatTime(epoch) {
  if (epoch == null) return "";
  const d = new Date(epoch * 1000);
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(
    d.getMinutes()
  )}:${pad(d.getSeconds())}`;
}

// Table cell; an empty value renders as a muted em dash.
function cell(text, className = "") {
  const empty = text == null || text === "";
  return el("td", { class: empty ? `${className} muted`.trim() : className }, [
    el("span", { class: "cell-text", text: empty ? "-" : String(text) }),
  ]);
}

// Inline SVG icon (path data only), built with createElementNS, never innerHTML.
function svgIcon(d) {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("class", "icon");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", d);
  svg.append(path);
  return svg;
}

// Hover "+" next to a value that adds an "=" pill for it.
function quickFilterCell(key, value) {
  if (!value) return cell("");
  const button = el(
    "button",
    {
      type: "button",
      class: "qf",
      title: `Filter ${key} = ${value}`,
      "aria-label": `Filter ${key} = ${value}`,
      onclick: () => addPill(key, value),
    },
    [svgIcon("M12 5v14M5 12h14")]
  );
  return el("td", {}, [el("span", { class: "cell-text", text: value }), button]);
}

function toLocalInput(epoch) {
  const d = new Date(epoch * 1000);
  const pad = (n) => String(n).padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())}T${pad(
    d.getHours()
  )}:${pad(d.getMinutes())}`;
}

function formatDuration(seconds) {
  if (seconds == null) return "";
  let value = Math.max(0, Number(seconds));
  if (!Number.isFinite(value)) return "";
  const parts = [];
  for (const [suffix, size] of [
    ["d", 86400],
    ["h", 3600],
    ["m", 60],
    ["s", 1],
  ]) {
    const n = Math.floor(value / size);
    if (n > 0) {
      parts.push(`${n}${suffix}`);
      value -= n * size;
    }
  }
  return parts.length ? parts.join(" ") : "0s";
}

function setActiveRangeButtons() {
  for (const btn of document.querySelectorAll(".preset")) {
    setPressed(btn, btn.dataset.range === state.range);
  }
  setPressed($("view-grouped"), state.view === "grouped");
  setPressed($("view-stream"), state.view === "stream");
  $("custom-toggle").classList.toggle("active", state.range === null);
}

// A pill is key, operator, and values as separate segments. An OR pill (op "|")
// shows "=" with the values separated; only "!=" is shown as negated.
function renderPills() {
  const container = $("pills");
  container.replaceChildren();
  for (const pill of state.pills) {
    const negated = pill.op === "!=";
    const label = `${pill.key} ${negated ? "!=" : "="} ${pill.values.join(" | ")}`;
    const values = pill.values.flatMap((v, i) => [
      ...(i ? [el("span", { class: "pill-sep", text: "|", "aria-hidden": "true" })] : []),
      el("span", { class: "pill-val", text: v }),
    ]);
    const remove = el("button", {
      type: "button",
      class: "pill-remove",
      text: "×",
      "aria-label": `Remove filter ${label}`,
      title: "Remove filter",
    });
    remove.addEventListener("click", () => {
      state.pills = state.pills.filter((p) => p !== pill);
      state.offset = 0;
      renderPills();
      refresh();
    });
    const body = el(
      "button",
      {
        type: "button",
        class: "pill-body",
        "aria-label": `Edit filter ${label}`,
        // Keep focus in the input: a blur would commit the draft and re-render this pill before the click.
        onmousedown: (event) => event.preventDefault(),
        onclick: () => editPill(pill),
      },
      [
        el("span", { class: "pill-key", text: pill.key }),
        el("span", { class: `pill-op ${negated ? "neg" : "eq"}`, text: negated ? "!=" : "=" }),
        ...values,
      ]
    );
    container.append(el("span", { class: "pill" }, [body, remove]));
  }
  $("clear-all").hidden = state.pills.length === 0;
}

function addPill(key, value) {
  state.pills.push({ key, op: "=", values: [String(value)] });
  state.offset = 0;
  renderPills();
  refresh();
}

// Click a pill to load it back into the input. A draft already typed is
// committed first; if the draft is not valid, the pill stays where it is.
async function editPill(pill) {
  if (smartInput.value.trim()) {
    await commitOnce();
    if (smartInput.value.trim()) return; // commitSmart showed why the draft was refused
  }
  state.pills = state.pills.filter((p) => p !== pill);
  state.offset = 0;
  smartInput.value = pillToText(pill);
  renderPills();
  refresh();
  smartInput.focus();
  scheduleSuggestions(); // open the list for the last segment now, not after the focus event
}

function drawerFor(item, columnCount) {
  const labels = item.labels || {};
  const annotations = item.annotations || {};
  const td = el("td", { colspan: String(columnCount) });

  const chipRow = (entries, prefix) => {
    const chips = el("div", { class: "chips" });
    for (const [key, value] of entries) {
      const chip = el("button", { type: "button", class: "chip", title: "Add as filter" }, [
        el("span", { class: "chip-key", text: key }),
        el("span", { class: "chip-val", text: String(value) }),
      ]);
      chip.addEventListener("click", () => addPill(`${prefix}${key}`, String(value)));
      chips.append(chip);
    }
    return chips;
  };

  const labelEntries = Object.entries(labels).sort(([a], [b]) => a.localeCompare(b));
  if (labelEntries.length) {
    td.append(el("h3", { text: "Labels" }), chipRow(labelEntries, "label."));
  }
  const annotationEntries = Object.entries(annotations).sort(([a], [b]) => a.localeCompare(b));
  if (annotationEntries.length) {
    td.append(el("h3", { text: "Annotations" }), chipRow(annotationEntries, "annotation."));
  }
  if (!labelEntries.length && !annotationEntries.length) {
    td.append(el("span", { text: "No labels or annotations." }));
  }
  return el("tr", { class: "drawer" }, [td]);
}

function renderRows() {
  tableWrap.replaceChildren();
  if (!state.rows.length) {
    tableWrap.append(el("div", { class: "empty", text: "No incidents." }));
    updateMeta();
    return;
  }

  const stream = state.tab === "history" && state.view === "stream";
  const headers = stream
    ? ["", "State", "Alertname", "Instance", "Job", "Time", "Duration", "Resolved by"]
    : ["", "State", "Alertname", "Instance", "Job", "Starts", "Duration", "Resolved by"];

  const table = el("table");
  const headRow = el("tr");
  for (const header of headers) headRow.append(el("th", { scope: "col", text: header }));
  table.append(el("thead", {}, [headRow]));
  const body = el("tbody");

  for (const item of state.rows) {
    const tr = el("tr", { class: "row" });
    const toggle = el(
      "button",
      { type: "button", class: "expand", "aria-label": "Toggle details", "aria-expanded": "false" },
      [svgIcon("M9 6l6 6-6 6")]
    );
    const drawer = drawerFor(item, headers.length);
    toggle.addEventListener("click", () => {
      const open = !drawer.isConnected;
      if (open) tr.after(drawer);
      else drawer.remove();
      toggle.setAttribute("aria-expanded", String(open));
    });

    // A click anywhere on the row toggles the drawer, except on the row's own buttons.
    // composedPath, not closest: a quick-filter click re-renders the table and detaches its target.
    tr.addEventListener("click", (event) => {
      if (!event.composedPath().some((node) => node.tagName === "BUTTON")) toggle.click();
    });

    const badgeState = item.state || item.status;
    tr.append(el("td", {}, [toggle]));
    tr.append(el("td", {}, [el("span", { class: `badge ${badgeState}`, text: badgeState })]));
    tr.append(quickFilterCell("alertname", item.alertname));
    tr.append(quickFilterCell("instance", item.instance));
    tr.append(quickFilterCell("job", item.job));
    tr.append(cell(formatTime(stream ? item.timestamp : item.starts_at), "num"));
    tr.append(cell(formatDuration(item.duration_seconds ?? item.current_duration_seconds), "num"));
    tr.append(cell(item.resolved_by));
    body.append(tr);
  }

  table.append(body);
  tableWrap.append(table);
  updateMeta();
}

function updateMeta() {
  $("pager").hidden = state.tab === "active";
  if (state.tab === "active") {
    showingEl.textContent = `${state.rows.length} firing`;
    return;
  }

  if (state.view === "stream") {
    showingEl.textContent = `Showing ${state.rows.length} events`;
    prevBtn.disabled = state.offset === 0;
    nextBtn.disabled = state.rows.length < state.limit;
    return;
  }

  const start = state.total === 0 ? 0 : state.offset + 1;
  const end = state.offset + state.rows.length;
  showingEl.textContent = `Showing ${start}–${end} of ${state.total}`;
  prevBtn.disabled = state.offset === 0;
  nextBtn.disabled = state.offset + state.rows.length >= state.total;
}

async function loadHistory() {
  const mySeq = ++loadSeq;
  setStatus("Loading…");
  const listParams = incidentParams({ limit: state.limit });
  if (state.offset) listParams.set("offset", state.offset);

  try {
    if (state.view === "stream") {
      const body = await (await api("/api/incidents/history", listParams)).json();
      if (mySeq !== loadSeq) return;
      state.rows = body.data;
      state.total = 0;
      setStatus("");
      renderRows();
      return;
    }

    const countParams = incidentParams();
    const [countBody, listBody] = await Promise.all([
      api("/api/incidents/count", countParams).then((r) => r.json()),
      api("/api/incidents/history", listParams).then((r) => r.json()),
    ]);
    if (mySeq !== loadSeq) return;
    state.total = countBody.count;
    state.rows = listBody.data;
    setStatus("");
    renderRows();
  } catch (err) {
    if (mySeq === loadSeq) setStatus(err.message, true);
  }
}

async function loadActive() {
  const mySeq = ++loadSeq;
  setStatus("Loading…");
  try {
    const body = await (await api("/api/incidents/active", pillsToParams(state.pills))).json();
    if (mySeq !== loadSeq) return;
    state.rows = body.data;
    state.total = body.count;
    setStatus("");
    renderRows();
  } catch (err) {
    if (mySeq === loadSeq) setStatus(err.message, true);
  }
}

function refresh() {
  writeUrl();
  setActiveRangeButtons();
  if (state.tab === "active") return loadActive();
  return loadHistory();
}

function setTab(tab) {
  state.tab = tab;
  state.offset = 0;
  state.rows = [];
  $("toolbar").hidden = tab !== "history";
  setPressed($("tab-active"), tab === "active");
  setPressed($("tab-history"), tab === "history");
  refresh();
}

// A key missing from the cache may be new (an alert label that appeared after the cache
// was filled), so refetch once before declaring it unknown.
async function loadKeysFor(key) {
  const keys = await loadKeys();
  if (keys.includes(key)) return keys;
  state.keysCache.delete(scopeCacheKey(state.tab, state.range));
  return loadKeys();
}

async function loadKeys() {
  const cacheKey = scopeCacheKey(state.tab, state.range);
  if (state.keysCache.has(cacheKey)) return state.keysCache.get(cacheKey);
  const res = await api("/api/metadata/keys", metadataScopeParams());
  const body = await res.json();
  // Active Firing is always state=FIRING, so a state key would only mislead.
  const keys = state.tab === "active" ? body.keys.filter((k) => k !== "state") : body.keys;
  state.keysCache.set(cacheKey, keys);
  return keys;
}

// Smart input bar: key stage filters cached keys locally; value stage asks the
// server, debounced, and drops answers for a stale input.
const smartInput = $("smart-input");
const suggestEl = $("suggest");
let suggestItems = [];
let suggestIndex = -1;
let suggestTimer = null;
let valueAbort = null;

// Toggles a pressed state for buttons that use the "active" class as their visual state.
function setPressed(btn, on) {
  btn.classList.toggle("active", on);
  btn.setAttribute("aria-pressed", String(on));
}

function showError(message) {
  $("smart-error").textContent = message;
  if (message) smartInput.setAttribute("aria-invalid", "true");
  else smartInput.removeAttribute("aria-invalid");
}

function hideSuggest() {
  suggestItems = [];
  suggestIndex = -1;
  suggestEl.replaceChildren();
  suggestEl.hidden = true;
  smartInput.setAttribute("aria-expanded", "false");
  smartInput.removeAttribute("aria-activedescendant");
}

function showSuggest(items) {
  // An answer that lands after blur must not reopen the list.
  if (document.activeElement !== smartInput) return hideSuggest();
  suggestItems = items;
  suggestIndex = -1;
  suggestEl.replaceChildren(
    ...items.map((text, i) =>
      el("li", { id: `suggest-${i}`, role: "option", "aria-selected": "false", text, onmousedown: (event) => {
        event.preventDefault(); // keep focus in the input
        pickSuggestion(i);
      } })
    )
  );
  suggestEl.hidden = items.length === 0;
  smartInput.setAttribute("aria-expanded", String(!suggestEl.hidden));
}

function highlightSuggest(index) {
  suggestIndex = index;
  [...suggestEl.children].forEach((li, i) => {
    li.classList.toggle("active", i === index);
    li.setAttribute("aria-selected", String(i === index));
  });
  if (index >= 0) smartInput.setAttribute("aria-activedescendant", `suggest-${index}`);
  else smartInput.removeAttribute("aria-activedescendant");
}

async function updateSuggestions() {
  const mySeq = ++suggestSeq;
  const input = parseInputState(smartInput.value);
  try {
    const keys = await loadKeys();
    if (mySeq !== suggestSeq) return;
    if (input.stage === "key") {
      if (valueAbort) valueAbort.abort();
      const q = input.keyQuery.toLowerCase();
      showSuggest(keys.filter((k) => k.toLowerCase().includes(q)));
      return;
    }
    if (!keys.includes(input.key)) return hideSuggest();

    if (valueAbort) valueAbort.abort();
    valueAbort = new AbortController();
    const params = metadataScopeParams();
    params.set("key", input.key);
    if (input.activeSegment) params.set("q", input.activeSegment);
    const body = await (await api("/api/metadata/values", params, valueAbort.signal)).json();
    if (mySeq !== suggestSeq) return;
    showSuggest(body.values.filter((v) => !input.selectedSegments.includes(v)));
  } catch (err) {
    if (err.name !== "AbortError" && mySeq === suggestSeq) hideSuggest();
  }
}

function scheduleSuggestions() {
  clearTimeout(suggestTimer);
  showError("");
  if (parseInputState(smartInput.value).stage === "key") {
    updateSuggestions();
  } else {
    suggestTimer = setTimeout(updateSuggestions, 150);
  }
}

function pickSuggestion(index) {
  const item = suggestItems[index];
  if (item == null) return;
  const wasKey = parseInputState(smartInput.value).stage === "key";
  smartInput.value = applySuggestion(smartInput.value, item);
  hideSuggest();
  smartInput.focus();
  // After a key, the value list is what the user needs next; after a value, stop.
  if (wasKey) updateSuggestions();
}

// Enter with no highlighted suggestion: a key becomes "key=", a complete
// key=value becomes a pill, and an unknown key is refused here, not at typing.
async function commitSmart() {
  const text = smartInput.value;
  if (!text.trim()) return;
  const input = parseInputState(text);
  try {
    const keys = await loadKeysFor(input.stage === "key" ? input.keyQuery : input.key);
    if (input.stage === "key") {
      if (!keys.includes(input.keyQuery)) return showError(`Unknown key: ${input.keyQuery}`);
      smartInput.value = `${input.keyQuery}=`;
      return updateSuggestions();
    }
    if (!keys.includes(input.key)) return showError(`Unknown key: ${input.key}`);
    const pill = textToPill(text);
    if (!pill) return showError("Enter a value after the operator.");
    state.pills.push(pill);
    state.offset = 0;
    smartInput.value = "";
    hideSuggest();
    showError("");
    renderPills();
    refresh();
  } catch (err) {
    showError(err.message);
  }
}

// One commit in flight at a time: a blur and a pill click can both want the same draft.
let inflightCommit = null;
function commitOnce() {
  inflightCommit ??= commitSmart().finally(() => {
    inflightCommit = null;
  });
  return inflightCommit;
}

// Blur commits only a complete draft with a known key. Anything else stays in the
// input without an error, so clicking away never creates or refuses a filter.
async function commitOnBlur() {
  const text = smartInput.value;
  const pill = textToPill(text);
  if (!pill) return;
  try {
    if (!(await loadKeys()).includes(pill.key) || smartInput.value !== text) return;
  } catch {
    return; // keys unavailable: leave the draft for Enter
  }
  return commitOnce();
}

function setCustomOpen(open) {
  $("custom-popover").hidden = !open;
  $("custom-toggle").setAttribute("aria-expanded", String(open));
  if (open) $("custom-popover").querySelector(".nav").focus();
}

// Custom date-time picker. #custom-from and #custom-to are hidden inputs that
// hold "YYYY-MM-DDTHH:MM", so URL sync and Apply read the same values as before.
const SIDES = ["from", "to"];
const DEFAULT_TIME = { from: "00:00", to: "23:59" };
const TIME_RE = /^([01]\d|2[0-3]):[0-5]\d$/;
const pickerMonth = { from: null, to: null }; // first day of the month each picker shows
const pad2 = (n) => String(n).padStart(2, "0");
const ymd = (d) => `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;

function pickerParts(side) {
  const v = $(`custom-${side}`).value;
  return v ? { date: v.slice(0, 10), time: v.slice(11, 16) } : null;
}

function setPickerParts(side, date, time) {
  $(`custom-${side}`).value = date ? `${date}T${time}` : "";
  renderPicker(side);
}

function renderPicker(side) {
  const root = $(`picker-${side}`);
  const value = pickerParts(side);
  if (!pickerMonth[side]) {
    const base = value ? new Date(`${value.date}T00:00`) : new Date();
    pickerMonth[side] = new Date(base.getFullYear(), base.getMonth(), 1);
  }
  const shown = pickerMonth[side];
  const month = shown.getMonth();
  root.querySelector(".picker-value").textContent = value ? `${value.date} ${value.time}` : "Not set";
  root.querySelector(".month").textContent = shown.toLocaleString("en-US", { month: "long", year: "numeric" });

  // Six full weeks, starting on the Sunday on or before the 1st.
  const start = new Date(shown.getFullYear(), month, 1 - shown.getDay());
  const cells = [];
  for (let i = 0; i < 42; i++) {
    const d = new Date(start.getFullYear(), start.getMonth(), start.getDate() + i);
    const key = ymd(d);
    const selected = value?.date === key;
    cells.push(
      el("button", {
        type: "button",
        class: `day${d.getMonth() !== month ? " other" : ""}${selected ? " selected" : ""}`,
        text: String(d.getDate()),
        "aria-label": key,
        "aria-pressed": String(selected),
        onclick: () => setPickerParts(side, key, value?.time ?? DEFAULT_TIME[side]),
      })
    );
  }
  root.querySelector(".days").replaceChildren(...cells);

  const time = root.querySelector(".time-input");
  time.value = value?.time ?? "";
  time.placeholder = DEFAULT_TIME[side];
  time.removeAttribute("aria-invalid");
}

// Typing a valid HH:MM sets the time; with no date chosen yet, today is used.
function onTimeInput(side) {
  const input = $(`picker-${side}`).querySelector(".time-input");
  if (!TIME_RE.test(input.value)) {
    input.setAttribute("aria-invalid", "true");
    return;
  }
  const value = pickerParts(side);
  setPickerParts(side, value?.date ?? ymd(new Date()), input.value);
}

function clearCustomInputs() {
  for (const side of SIDES) {
    pickerMonth[side] = null;
    setPickerParts(side, "", "");
  }
}

function applyCustomRange() {
  const fromText = $("custom-from").value;
  const toText = $("custom-to").value;
  const from = Date.parse(fromText);
  const to = Date.parse(toText);
  if (!Number.isFinite(from) || !Number.isFinite(to)) {
    setStatus("Pick both a from and a to time.", true);
    return;
  }
  if (from > to) {
    setStatus("From must be before To.", true);
    return;
  }
  state.range = null;
  state.from = Math.floor(from / 1000);
  state.to = Math.floor(to / 1000);
  state.offset = 0;
  setCustomOpen(false);
  refresh();
}

async function openCsvDialog() {
  try {
    const keys = await loadKeys();
    const fill = (container, prefix) => {
      container.replaceChildren(
        ...keys
          .filter((key) => key.startsWith(prefix))
          .map((key) => {
            const box = el("input", { type: "checkbox", value: key });
            return el("label", {}, [box, el("span", { text: key.slice(prefix.length) })]);
          })
      );
    };
    fill($("csv-labels"), "label.");
    fill($("csv-annotations"), "annotation.");
    $("csv-dialog").showModal();
  } catch (err) {
    setStatus(err.message, true);
  }
}

async function exportCsv() {
  const params = incidentParams();
  const picked = (id, prefix) =>
    [...$(id).querySelectorAll("input:checked")].map((box) => box.value.slice(prefix.length));
  const labels = picked("csv-labels", "label.");
  const annotations = picked("csv-annotations", "annotation.");
  if (labels.length) params.set("labels", labels.join(","));
  if (annotations.length) params.set("annotations", annotations.join(","));

  try {
    const res = await api("/api/incidents/export/csv", params);
    const blob = await res.blob();
    const url = URL.createObjectURL(blob);
    const a = el("a", { href: url, download: "incidents.csv" });
    document.body.append(a);
    a.click();
    a.remove();
    setTimeout(() => URL.revokeObjectURL(url), 1000);
  } catch (err) {
    setStatus(err.message, true);
  }
}

function bind() {
  $("tab-active").addEventListener("click", () => setTab("active"));
  $("tab-history").addEventListener("click", () => setTab("history"));
  $("token-cancel").addEventListener("click", () => {
    $("token-dialog").close("cancel");
  });
  smartInput.addEventListener("input", scheduleSuggestions);
  smartInput.addEventListener("focus", scheduleSuggestions);
  smartInput.addEventListener("blur", () => {
    hideSuggest();
    commitOnBlur();
  });
  smartInput.addEventListener("keydown", (event) => {
    const open = suggestItems.length > 0 && !suggestEl.hidden;
    if (event.key === "ArrowDown" && open) {
      event.preventDefault();
      highlightSuggest((suggestIndex + 1) % suggestItems.length);
    } else if (event.key === "ArrowUp" && open) {
      event.preventDefault();
      highlightSuggest((suggestIndex - 1 + suggestItems.length) % suggestItems.length);
    } else if (event.key === "Enter") {
      event.preventDefault();
      if (open && suggestIndex >= 0) pickSuggestion(suggestIndex);
      else commitSmart();
    } else if (event.key === "Tab" && open) {
      event.preventDefault();
      pickSuggestion(Math.max(0, suggestIndex));
    } else if (event.key === "Escape" && open) {
      event.preventDefault();
      hideSuggest();
    } else if (event.key === "Backspace" && smartInput.value === "" && state.pills.length) {
      event.preventDefault();
      const pill = state.pills.pop();
      smartInput.value = pillToText(pill);
      state.offset = 0;
      renderPills();
      refresh();
      scheduleSuggestions();
    }
  });
  $("custom-toggle").addEventListener("click", () => setCustomOpen($("custom-popover").hidden));
  $("apply-custom").addEventListener("click", applyCustomRange);
  for (const side of SIDES) {
    const root = $(`picker-${side}`);
    for (const nav of root.querySelectorAll(".nav")) {
      nav.addEventListener("click", () => {
        const shown = pickerMonth[side] ?? new Date();
        pickerMonth[side] = new Date(shown.getFullYear(), shown.getMonth() + Number(nav.dataset.step), 1);
        renderPicker(side);
      });
    }
    root.querySelector(".time-input").addEventListener("input", () => onTimeInput(side));
  }
  $("clear-all").addEventListener("click", () => {
    state.pills = [];
    state.offset = 0;
    smartInput.value = "";
    hideSuggest();
    showError("");
    renderPills();
    refresh();
  });
  $("token-btn").addEventListener("click", askToken);
  // composedPath, not closest: a click that re-renders the picker detaches its target.
  document.addEventListener("click", (event) => {
    const wrap = $("custom-toggle").parentElement;
    if (!$("custom-popover").hidden && !event.composedPath().includes(wrap)) setCustomOpen(false);
  });
  document.addEventListener("keydown", (event) => {
    if (event.key === "Escape" && !$("custom-popover").hidden) setCustomOpen(false);
    // "/" focuses the filter input unless the user is already typing or a dialog is open.
    if (event.key !== "/" || event.ctrlKey || event.metaKey || event.altKey) return;
    if (document.querySelector("dialog[open]")) return;
    if (event.target.closest("input, textarea, select, [contenteditable]")) return;
    event.preventDefault();
    smartInput.focus();
  });
  $("open-csv").addEventListener("click", openCsvDialog);
  $("csv-export").addEventListener("click", exportCsv);

  for (const btn of document.querySelectorAll(".preset")) {
    btn.addEventListener("click", () => {
      state.range = btn.dataset.range;
      state.from = null;
      state.to = null;
      state.offset = 0;
      clearCustomInputs();
      refresh();
    });
  }

  $("view-grouped").addEventListener("click", () => {
    state.view = "grouped";
    state.offset = 0;
    refresh();
  });
  $("view-stream").addEventListener("click", () => {
    state.view = "stream";
    state.offset = 0;
    refresh();
  });

  prevBtn.addEventListener("click", () => {
    state.offset = Math.max(0, state.offset - state.limit);
    refresh();
  });
  nextBtn.addEventListener("click", () => {
    state.offset += state.limit;
    refresh();
  });
}

readUrl();
bind();
renderPills();
setActiveRangeButtons();
setPressed($("tab-history"), true);
renderTokenButton();
for (const side of SIDES) renderPicker(side);
refresh();
