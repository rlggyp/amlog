<script lang="ts">
  import { onMount } from "svelte";
  import {
    Search,
    Plus,
    ChevronLeft,
    ChevronRight,
    Download,
    X,
  } from "@lucide/svelte";
  import { CalendarDate, type DateValue } from "@internationalized/date";
  import * as Table from "$lib/components/ui/table/index.js";
  import * as Dialog from "$lib/components/ui/dialog/index.js";
  import * as Tabs from "$lib/components/ui/tabs/index.js";
  import * as ToggleGroup from "$lib/components/ui/toggle-group/index.js";
  import * as Popover from "$lib/components/ui/popover/index.js";
  import { Calendar } from "$lib/components/ui/calendar/index.js";
  import { Button } from "$lib/components/ui/button/index.js";
  import { Input } from "$lib/components/ui/input/index.js";
  import { Badge } from "$lib/components/ui/badge/index.js";
  import { Checkbox } from "$lib/components/ui/checkbox/index.js";
  import {
    applySuggestion,
    parseInputState,
    parseWindow,
    paramsToPills,
    pillToText,
    pillsToParams,
    scopeCacheKey,
    textToPill,
    type Pill,
  } from "$lib/query";
  import { api, setTokenPrompt } from "$lib/api";
  import { auth, saveToken } from "$lib/auth.svelte";

  type Tab = "active" | "history";
  type View = "grouped" | "stream";
  type Side = "from" | "to";

  interface Incident {
    id?: number;
    fingerprint?: string;
    alertname?: string;
    instance?: string;
    job?: string;
    state?: string;
    status?: string;
    starts_at?: number;
    ends_at?: number;
    timestamp?: number;
    duration_seconds?: number;
    current_duration_seconds?: number;
    resolved_by?: string;
    labels?: Record<string, unknown>;
    annotations?: Record<string, unknown>;
  }

  const RANGE_SECONDS: Record<string, number> = {
    "1h": 3600,
    "6h": 6 * 3600,
    "24h": 24 * 3600,
    "7d": 7 * 86400,
    "30d": 30 * 86400,
  };
  const SIDES: Side[] = ["from", "to"];
  const DEFAULT_TIME: Record<Side, string> = { from: "00:00", to: "23:59" };
  const TIME_RE = /^([01]\d|2[0-3]):[0-5]\d$/;
  const SEGMENT_CLASS =
    "cursor-pointer border-neutral-200 bg-white text-neutral-900 transition-none hover:bg-neutral-100 hover:text-neutral-900 data-[state=on]:bg-neutral-900 data-[state=on]:text-white data-[state=on]:hover:bg-neutral-900 data-[state=on]:hover:text-white";
  const pad2 = (n: number) => String(n).padStart(2, "0");
  const ymd = (d: Date) => `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}`;

  type CsvColumn = { name: string; kind: "base" | "label" | "annotation" };
  const BASE_CSV_COLUMNS = [
    "id",
    "fingerprint",
    "alertname",
    "instance",
    "job",
    "state",
    "starts_at",
    "ends_at",
    "duration_seconds",
    "resolved_by",
  ] as const;
  const CSV_PREVIEW_ROWS = 12;

  let tab = $state<Tab>("history");
  let pills = $state<Pill[]>([]);
  let range = $state<string | null>("24h");
  let from = $state<number | null>(null);
  let to = $state<number | null>(null);
  let offset = $state(0);
  let limit = 1000;
  let view = $state<View>("grouped");
  let total = $state(0);
  let rows = $state<Incident[]>([]);
  let expanded = $state<string[]>([]);
  let status = $state("");
  let statusError = $state(false);
  let loading = $state(false);
  let keysCache = new Map<string, string[]>();
  let loadSeq = 0;

  let draft = $state("");
  let smartError = $state("");
  let suggestItems = $state<string[]>([]);
  let suggestIndex = $state(-1);
  let suggestSeq = 0;
  let suggestTimer: ReturnType<typeof setTimeout> | undefined;
  let valueAbort: AbortController | undefined;
  let smartInput = $state<HTMLInputElement | null>(null);
  let inflightCommit: Promise<void> | null = null;

  let tokenDialogOpen = $state(false);
  let tokenInput = $state("");
  let pendingTokenResolve: ((ok: boolean) => void) | null = null;
  let tokenPrompt: Promise<boolean> | null = null;

  let csvDialogOpen = $state(false);
  let csvKeys = $state<string[]>([]);
  let csvLabels = $state<Record<string, boolean>>({});
  let csvAnnotations = $state<Record<string, boolean>>({});
  let csvPreview = $state<Incident[]>([]);

  let customOpen = $state(false);
  let customFrom = $state("");
  let customTo = $state("");
  let customError = $state("");

  $effect(() => {
    if (!customOpen) customError = "";
  });

  const csvColumns = $derived.by((): CsvColumn[] => [
    ...BASE_CSV_COLUMNS.map((name) => ({ name, kind: "base" as const })),
    ...Object.keys(csvLabels)
      .filter((key) => csvLabels[key])
      .map((key) => ({ name: key.slice("label.".length), kind: "label" as const })),
    ...Object.keys(csvAnnotations)
      .filter((key) => csvAnnotations[key])
      .map((key) => ({ name: key.slice("annotation.".length), kind: "annotation" as const })),
  ]);
  const csvPreviewRows = $derived(csvPreview.slice(0, CSV_PREVIEW_ROWS));
  const csvTotalRows = $derived(
    tab === "active" ? total || rows.length : view === "stream" ? rows.length : total
  );
  const csvLabelStats = $derived(csvGroupStats(csvLabels));
  const csvAnnotationStats = $derived(csvGroupStats(csvAnnotations));
  const customCanApply = $derived(
    Number.isFinite(Date.parse(customFrom)) && Number.isFinite(Date.parse(customTo))
  );

  // ---- formatting helpers ----

  function formatTime(epoch: number | undefined) {
    if (epoch == null) return "";
    const d = new Date(epoch * 1000);
    return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())} ${pad2(
      d.getHours()
    )}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
  }

  function formatInputTime(epoch: number) {
    const d = new Date(epoch * 1000);
    return `${d.getFullYear()}-${pad2(d.getMonth() + 1)}-${pad2(d.getDate())}T${pad2(
      d.getHours()
    )}:${pad2(d.getMinutes())}`;
  }

  function formatDuration(seconds: number | undefined | null) {
    if (seconds == null) return "";
    let value = Math.max(0, Number(seconds));
    if (!Number.isFinite(value)) return "";
    const parts: string[] = [];
    for (const [suffix, size] of [
      ["d", 86400],
      ["h", 3600],
      ["m", 60],
      ["s", 1],
    ] as const) {
      const n = Math.floor(value / size);
      if (n > 0) {
        parts.push(`${n}${suffix}`);
        value -= n * size;
      }
    }
    return parts.length ? parts.join(" ") : "0s";
  }

  function setStatus(message: string, isError = false) {
    status = message;
    statusError = isError;
  }

  // ---- token prompt ----

  function promptForToken(): Promise<boolean> {
    if (tokenPrompt) return tokenPrompt;
    tokenPrompt = new Promise<boolean>((resolve) => {
      pendingTokenResolve = resolve;
      tokenInput = auth.token;
      tokenDialogOpen = true;
    });
    return tokenPrompt;
  }

  function finishTokenPrompt(ok: boolean) {
    const resolve = pendingTokenResolve;
    pendingTokenResolve = null;
    tokenPrompt = null;
    tokenDialogOpen = false;
    resolve?.(ok);
  }

  function saveTokenPrompt() {
    const value = tokenInput;
    finishTokenPrompt(true);
    saveToken(value);
  }

  function clearTokenPrompt() {
    finishTokenPrompt(false);
    saveToken("");
  }

  $effect(() => {
    if (!tokenDialogOpen && pendingTokenResolve) finishTokenPrompt(false);
  });

  // ---- query/url state ----

  function currentWindow() {
    if (range) {
      const now = Math.floor(Date.now() / 1000);
      return { from: now - RANGE_SECONDS[range], to: now };
    }
    return { from, to };
  }

  function metadataScopeParams() {
    const params = new URLSearchParams();
    if (tab === "active") {
      params.set("state", "FIRING");
    } else {
      const win = currentWindow();
      if (win.from != null) params.set("from", String(win.from));
      if (win.to != null) params.set("to", String(win.to));
    }
    return params;
  }

  function incidentParams(extra: Record<string, string> = {}) {
    const params = pillsToParams(pills);
    const win = currentWindow();
    if (win.from != null) params.set("from", String(win.from));
    if (win.to != null) params.set("to", String(win.to));
    if (view === "stream") params.set("view", "stream");
    for (const [key, value] of Object.entries(extra)) params.set(key, value);
    return params;
  }

  function writeUrl() {
    const params = pillsToParams(pills);
    if (range) {
      params.set("range", range);
    } else {
      if (from != null) params.set("from", String(from));
      if (to != null) params.set("to", String(to));
    }
    if (offset) params.set("offset", String(offset));
    if (view !== "grouped") params.set("view", view);
    const qs = params.toString();
    history.replaceState(null, "", qs ? `?${qs}` : location.pathname);
  }

  function readUrl() {
    const params = new URLSearchParams(location.search);
    pills = paramsToPills(params);
    offset = Math.max(0, Number(params.get("offset")) || 0);
    view = params.get("view") === "stream" ? "stream" : "grouped";

    const r = params.get("range");
    if (r && RANGE_SECONDS[r]) {
      range = r;
    } else if (params.has("from") || params.has("to")) {
      const parsed = parseWindow(params);
      range = null;
      from = parsed.from;
      to = parsed.to;
      if (from != null) customFrom = formatInputTime(from);
      if (to != null) customTo = formatInputTime(to);
    }
  }

  // ---- pills ----

  function addPill(key: string, value: string) {
    pills = [...pills, { key, op: "=", values: [String(value)] }];
    offset = 0;
    refresh();
  }

  function removePill(pill: Pill) {
    pills = pills.filter((p) => p !== pill);
    offset = 0;
    refresh();
  }

  async function editPill(pill: Pill) {
    if (draft.trim()) {
      await commitOnce();
      if (draft.trim()) return;
    }
    pills = pills.filter((p) => p !== pill);
    offset = 0;
    draft = pillToText(pill);
    refresh();
    smartInput?.focus();
    scheduleSuggestions();
  }

  async function clearAll() {
    pills = [];
    offset = 0;
    draft = "";
    hideSuggest();
    smartError = "";
    refresh();
  }

  // ---- data loading ----

  async function refresh() {
    writeUrl();
    if (tab === "active") return loadActive();
    return loadHistory();
  }

  async function loadHistory() {
    const mySeq = ++loadSeq;
    loading = true;
    setStatus("Loading…");
    const listParams = incidentParams({ limit: String(limit) });
    if (offset) listParams.set("offset", String(offset));

    try {
      if (view === "stream") {
        const body = await (await api("/api/incidents/history", listParams)).json();
        if (mySeq !== loadSeq) return;
        rows = body.data;
        expanded = [];
        total = 0;
        setStatus("");
        loading = false;
        return;
      }

      const countParams = incidentParams();
      const [countBody, listBody] = await Promise.all([
        api("/api/incidents/count", countParams).then((r) => r.json()),
        api("/api/incidents/history", listParams).then((r) => r.json()),
      ]);
      if (mySeq !== loadSeq) return;
      total = countBody.count;
      rows = listBody.data;
      expanded = [];
      setStatus("");
      loading = false;
    } catch (err) {
      if (mySeq === loadSeq) {
        setStatus(err instanceof Error ? err.message : String(err), true);
        loading = false;
      }
    }
  }

  async function loadActive() {
    const mySeq = ++loadSeq;
    loading = true;
    setStatus("Loading…");
    try {
      const body = await (await api("/api/incidents/active", pillsToParams(pills))).json();
      if (mySeq !== loadSeq) return;
      rows = body.data;
      expanded = [];
      total = body.count;
      setStatus("");
      loading = false;
    } catch (err) {
      if (mySeq === loadSeq) {
        setStatus(err instanceof Error ? err.message : String(err), true);
        loading = false;
      }
    }
  }

  function setTab(next: Tab) {
    tab = next;
    offset = 0;
    rows = [];
    expanded = [];
    refresh();
  }

  function setPreset(value: string) {
    range = value;
    from = null;
    to = null;
    offset = 0;
    clearCustomInputs();
    refresh();
  }

  function setView(next: View) {
    view = next;
    offset = 0;
    refresh();
  }

  function prevPage() {
    offset = Math.max(0, offset - limit);
    refresh();
  }

  function nextPage() {
    offset += limit;
    refresh();
  }

  // ---- metadata/autocomplete ----

  async function loadKeys() {
    const cacheKey = scopeCacheKey(tab, range);
    if (keysCache.has(cacheKey)) return keysCache.get(cacheKey)!;
    const res = await api("/api/metadata/keys", metadataScopeParams());
    const body = await res.json();
    const keys: string[] = tab === "active" ? body.keys.filter((k: string) => k !== "state") : body.keys;
    keysCache.set(cacheKey, keys);
    return keys;
  }

  // A key missing from the cache may be new (an alert label that appeared after the cache
  // was filled), so refetch once before declaring it unknown.
  async function loadKeysFor(key: string) {
    const keys = await loadKeys();
    if (keys.includes(key)) return keys;
    keysCache.delete(scopeCacheKey(tab, range));
    return loadKeys();
  }

  function showError(message: string) {
    smartError = message;
  }

  function hideSuggest() {
    suggestItems = [];
    suggestIndex = -1;
  }

  function showSuggest(items: string[]) {
    if (document.activeElement !== smartInput) return hideSuggest();
    suggestItems = items;
    suggestIndex = -1;
  }

  function highlightSuggest(index: number) {
    suggestIndex = index;
  }

  async function updateSuggestions() {
    const mySeq = ++suggestSeq;
    const input = parseInputState(draft);
    try {
      const keys = await loadKeys();
      if (mySeq !== suggestSeq) return;
      if (input.stage === "key") {
        valueAbort?.abort();
        const q = input.keyQuery.toLowerCase();
        showSuggest(keys.filter((k) => k.toLowerCase().includes(q)));
        return;
      }
      if (!keys.includes(input.key)) return hideSuggest();

      valueAbort?.abort();
      valueAbort = new AbortController();
      const params = metadataScopeParams();
      params.set("key", input.key);
      if (input.activeSegment) params.set("q", input.activeSegment);
      const body = await (
        await api("/api/metadata/values", params, valueAbort.signal)
      ).json();
      if (mySeq !== suggestSeq) return;
      showSuggest(body.values.filter((v: string) => !input.selectedSegments.includes(v)));
    } catch (err) {
      if (!(err instanceof Error && err.name === "AbortError") && mySeq === suggestSeq) hideSuggest();
    }
  }

  function scheduleSuggestions() {
    clearTimeout(suggestTimer);
    showError("");
    if (parseInputState(draft).stage === "key") {
      updateSuggestions();
    } else {
      suggestTimer = setTimeout(updateSuggestions, 150);
    }
  }

  function pickSuggestion(index: number) {
    const item = suggestItems[index];
    if (item == null) return;
    const wasKey = parseInputState(draft).stage === "key";
    draft = applySuggestion(draft, item);
    hideSuggest();
    smartInput?.focus();
    if (wasKey) updateSuggestions();
  }

  async function commitSmart() {
    const text = draft;
    if (!text.trim()) return;
    const input = parseInputState(text);
    try {
      const keys = await loadKeysFor(input.stage === "key" ? input.keyQuery : input.key);
      if (input.stage === "key") {
        if (!keys.includes(input.keyQuery)) return showError(`Unknown key: ${input.keyQuery}`);
        draft = `${input.keyQuery}=`;
        return updateSuggestions();
      }
      if (!keys.includes(input.key)) return showError(`Unknown key: ${input.key}`);
      const pill = textToPill(text);
      if (!pill) return showError("Enter a value after the operator.");
      pills = [...pills, pill];
      offset = 0;
      draft = "";
      hideSuggest();
      showError("");
      refresh();
    } catch (err) {
      showError(err instanceof Error ? err.message : String(err));
    }
  }

  // One commit in flight at a time: a blur and a pill click can both want the same draft.
  function commitOnce(): Promise<void> {
    inflightCommit ??= commitSmart().finally(() => {
      inflightCommit = null;
    });
    return inflightCommit;
  }

  async function commitOnBlur() {
    const text = draft;
    const pill = textToPill(text);
    if (!pill) return;
    try {
      if (!(await loadKeys()).includes(pill.key) || draft !== text) return;
    } catch {
      return; // keys unavailable: leave the draft for Enter
    }
    return commitOnce();
  }

  function onSmartKeydown(event: KeyboardEvent) {
    const open = suggestItems.length > 0;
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
    } else if (event.key === "Backspace" && draft === "" && pills.length) {
      event.preventDefault();
      const pill = pills[pills.length - 1];
      pills = pills.slice(0, -1);
      draft = pillToText(pill);
      offset = 0;
      refresh();
      scheduleSuggestions();
    }
  }

  // ---- custom date-time picker ----

  function pickerValue(side: Side) {
    return side === "from" ? customFrom : customTo;
  }

  function pickerTime(side: Side) {
    return pickerValue(side).slice(11, 16);
  }

  function dateFromInput(value: string) {
    const m = /^(\d{4})-(\d{2})-(\d{2})/.exec(value);
    return m ? new CalendarDate(Number(m[1]), Number(m[2]), Number(m[3])) : undefined;
  }

  function setPickerParts(side: Side, date: string, time: string) {
    customError = "";
    if (side === "from") customFrom = date ? `${date}T${time}` : "";
    else customTo = date ? `${date}T${time}` : "";
  }

  function setDatePart(side: Side, date: DateValue | undefined) {
    if (!date) return;
    const time = pickerTime(side) || DEFAULT_TIME[side];
    setPickerParts(side, `${date.year}-${pad2(date.month)}-${pad2(date.day)}`, time);
  }

  function onTimeInput(side: Side, event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    if (!TIME_RE.test(input.value)) {
      input.setAttribute("aria-invalid", "true");
      return;
    }
    input.removeAttribute("aria-invalid");
    setPickerParts(side, pickerValue(side).slice(0, 10) || ymd(new Date()), input.value);
  }

  function clearCustomInputs() {
    customError = "";
    customFrom = "";
    customTo = "";
  }

  function applyCustomRange() {
    const fromMs = Date.parse(customFrom);
    const toMs = Date.parse(customTo);
    if (!Number.isFinite(fromMs) || !Number.isFinite(toMs)) {
      customError = "Pick both a from and a to time.";
      return;
    }
    if (fromMs > toMs) {
      customError = "From must be before To.";
      return;
    }
    range = null;
    from = Math.floor(fromMs / 1000);
    to = Math.floor(toMs / 1000);
    offset = 0;
    customOpen = false;
    refresh();
  }

  // ---- CSV export ----

  async function openCsvDialog() {
    try {
      const previewParams = incidentParams({ limit: String(CSV_PREVIEW_ROWS), offset: "0" });
      const [keys, previewBody] = await Promise.all([
        loadKeys(),
        api("/api/incidents/history", previewParams)
          .then((res) => res.json())
          .catch(() => null),
      ]);
      csvKeys = keys;
      csvLabels = Object.fromEntries(
        keys.filter((k) => k.startsWith("label.")).map((k) => [k, false])
      );
      csvAnnotations = Object.fromEntries(
        keys.filter((k) => k.startsWith("annotation.")).map((k) => [k, false])
      );
      csvPreview = Array.isArray(previewBody?.data) ? previewBody.data : rows.slice(0, CSV_PREVIEW_ROWS);
      csvDialogOpen = true;
    } catch (err) {
      setStatus(err instanceof Error ? err.message : String(err), true);
    }
  }

  function csvGroupStats(values: Record<string, boolean>) {
    const keys = Object.keys(values);
    return { total: keys.length, checked: keys.filter((key) => values[key]).length };
  }

  function setCsvGroup(values: Record<string, boolean>, checked: boolean) {
    for (const key of Object.keys(values)) values[key] = checked;
  }

  function csvCellValue(item: Incident, column: CsvColumn) {
    if (column.kind !== "base") {
      const bag = column.kind === "label" ? item.labels : item.annotations;
      const value = bag?.[column.name];
      if (value == null) return "";
      return typeof value === "object" ? JSON.stringify(value) : String(value);
    }
    const value =
      column.name === "state"
        ? item.state ?? item.status
        : column.name === "starts_at"
          ? item.starts_at ?? item.timestamp
          : item[column.name as keyof Incident];
    return value == null ? "" : String(value);
  }

  async function exportCsv() {
    const params = incidentParams();
    const labels = Object.entries(csvLabels)
      .filter(([, checked]) => checked)
      .map(([key]) => key.slice("label.".length));
    const annotations = Object.entries(csvAnnotations)
      .filter(([, checked]) => checked)
      .map(([key]) => key.slice("annotation.".length));
    if (labels.length) params.set("labels", labels.join(","));
    if (annotations.length) params.set("annotations", annotations.join(","));

    try {
      const res = await api("/api/incidents/export/csv", params);
      const blob = await res.blob();
      const url = URL.createObjectURL(blob);
      const a = document.createElement("a");
      a.href = url;
      a.download = "incidents.csv";
      document.body.append(a);
      a.click();
      a.remove();
      setTimeout(() => URL.revokeObjectURL(url), 1000);
      csvDialogOpen = false;
    } catch (err) {
      csvDialogOpen = false;
      setStatus(err instanceof Error ? err.message : String(err), true);
    }
  }

  // ---- row helpers ----

  function rowKey(item: Incident, index: number) {
    return `${item.id ?? item.fingerprint ?? "row"}-${index}`;
  }

  function toggleRow(key: string) {
    expanded = expanded.includes(key) ? expanded.filter((k) => k !== key) : [...expanded, key];
  }

  function sortedEntries(obj: Record<string, unknown> | undefined) {
    return Object.entries(obj ?? {}).sort(([a], [b]) => a.localeCompare(b));
  }

  function isStream() {
    return tab === "history" && view === "stream";
  }

  function headers() {
    return isStream()
      ? ["", "State", "Alertname", "Instance", "Job", "Time", "Duration", "Resolved by"]
      : ["", "State", "Alertname", "Instance", "Job", "Starts", "Duration", "Resolved by"];
  }

  function showingText() {
    if (tab === "active") return `${rows.length} firing`;
    if (view === "stream") return `Showing ${rows.length} events`;
    const start = total === 0 ? 0 : offset + 1;
    const end = offset + rows.length;
    return `Showing ${start}–${end} of ${total}`;
  }

  function onDocumentKeydown(event: KeyboardEvent) {
    // "/" focuses the filter input unless the user is already typing or a popover/dialog is open.
    if (event.key !== "/" || event.ctrlKey || event.metaKey || event.altKey) return;
    if (tokenDialogOpen || csvDialogOpen || customOpen) return;
    const target = event.target as HTMLElement | null;
    if (target?.closest("input, textarea, select, [contenteditable]")) return;
    event.preventDefault();
    smartInput?.focus();
  }

  readUrl();
  setTokenPrompt(promptForToken);

  onMount(() => {
    document.addEventListener("keydown", onDocumentKeydown);
    refresh();
    return () => {
      document.removeEventListener("keydown", onDocumentKeydown);
      clearTimeout(suggestTimer);
    };
  });
</script>

<div class="flex h-screen flex-col overflow-hidden bg-muted/30">
  <main class="mx-auto flex min-h-0 w-full max-w-7xl flex-1 flex-col gap-2 px-4 py-3">
    <header class="flex shrink-0 flex-wrap items-center gap-x-3 gap-y-2">
      <h1 class="text-lg font-semibold tracking-tight">amlog</h1>
      <Tabs.Root value={tab} onValueChange={(value) => setTab(value as Tab)}>
        <Tabs.List
          aria-label="Views"
          class="h-9 gap-1 rounded-md border border-neutral-200 bg-white p-1 group-data-horizontal/tabs:h-9"
        >
          <Tabs.Trigger value="active" class="px-3">Active Firing</Tabs.Trigger>
          <Tabs.Trigger value="history" class="px-3">History</Tabs.Trigger>
        </Tabs.List>
      </Tabs.Root>
      <div class="ml-auto">
        {#if auth.token}
          <Button variant="ghost" size="sm" onclick={() => promptForToken()}>API token</Button>
        {/if}
      </div>
    </header>

    <section class="shrink-0 space-y-2">
      <div class="relative flex h-10 items-center gap-2 rounded-md border bg-background px-3 shadow-sm focus-within:border-neutral-900">
        <Search class="size-4 shrink-0 text-muted-foreground" aria-hidden="true" />
        <div class="relative min-w-0 flex-1">
          <Input
            bind:ref={smartInput}
            bind:value={draft}
            placeholder="Filter by key=value"
            autocomplete="off"
            aria-label="Add filter"
            role="combobox"
            aria-autocomplete="list"
            aria-haspopup="listbox"
            aria-expanded={suggestItems.length > 0}
            aria-controls="suggest"
            aria-activedescendant={suggestIndex >= 0 ? `suggest-${suggestIndex}` : undefined}
            aria-describedby="smart-error"
            aria-invalid={smartError ? "true" : undefined}
            class="h-8 border-0 bg-transparent px-0 shadow-none focus-visible:border-transparent focus-visible:ring-0"
            oninput={scheduleSuggestions}
            onfocus={scheduleSuggestions}
            onblur={() => {
              hideSuggest();
              commitOnBlur();
            }}
            onkeydown={onSmartKeydown}
          />
          {#if suggestItems.length > 0}
            <ul
              id="suggest"
              class="absolute left-0 top-full z-40 mt-1 max-h-64 w-full min-w-56 overflow-auto rounded-md border bg-popover p-1 text-sm shadow-md"
              role="listbox"
              aria-label="Suggestions"
            >
              {#each suggestItems as text, i (text)}
                <li
                  id={`suggest-${i}`}
                  role="option"
                  aria-selected={i === suggestIndex}
                  class="flex cursor-pointer items-center rounded-md px-2 py-1.5 {i === suggestIndex
                    ? 'bg-accent text-accent-foreground'
                    : 'hover:bg-muted'}"
                  onmousedown={(e) => {
                    e.preventDefault();
                    pickSuggestion(i);
                  }}>{text}</li
                >
              {/each}
            </ul>
          {/if}
        </div>
        {#if pills.length > 0}
          <Button variant="ghost" size="sm" class="h-7 shrink-0 px-2 text-xs" onclick={clearAll}>
            <X class="size-3.5" /> Clear all
          </Button>
        {/if}
        <kbd
          class="hidden shrink-0 rounded border bg-muted px-1.5 py-0.5 text-[10px] font-medium text-muted-foreground sm:inline"
          aria-hidden="true">/</kbd
        >
      </div>
      {#if pills.length > 0}
        <div class="flex flex-wrap gap-1.5">
          {#each pills as pill (pill)}
            <span
              class="inline-flex items-center overflow-hidden rounded-full border bg-secondary text-xs font-medium text-secondary-foreground"
            >
              <Button
                variant="ghost"
                size="xs"
                class="rounded-none px-2.5 text-xs font-medium"
                aria-label={`Edit filter ${pill.key} ${pill.op === "!=" ? "!=" : "="} ${pill.values.join(" | ")}`}
                onmousedown={(e) => e.preventDefault()}
                onclick={() => editPill(pill)}
              >
                <span class="font-semibold">{pill.key}</span>
                <span class="text-muted-foreground">{pill.op === "!=" ? "!=" : "="}</span>
                {#each pill.values as value, i}
                  {#if i > 0}<span class="text-muted-foreground" aria-hidden="true">|</span>{/if}
                  <span>{value}</span>
                {/each}
              </Button>
              <Button
                variant="ghost"
                size="icon-xs"
                class="rounded-none text-muted-foreground hover:bg-destructive/10 hover:text-destructive"
                aria-label={`Remove filter ${pill.key} ${pill.op === "!=" ? "!=" : "="} ${pill.values.join(" | ")}`}
                title="Remove filter"
                onclick={() => removePill(pill)}
              >
                <X class="size-3" />
              </Button>
            </span>
          {/each}
        </div>
      {/if}
      {#if smartError}
        <p id="smart-error" class="text-sm text-destructive" role="alert">{smartError}</p>
      {:else}
        <p id="smart-error" class="sr-only" role="alert"></p>
      {/if}

      {#if tab === "history"}
        <div class="flex flex-wrap items-center justify-between gap-2">
          <div class="flex flex-wrap items-center gap-2">
            <ToggleGroup.Root
              type="single"
              value={range ?? ""}
              onValueChange={(value) => value && setPreset(value)}
              variant="outline"
              size="sm"
              aria-label="Time range"
            >
              {#each Object.keys(RANGE_SECONDS) as preset (preset)}
                <ToggleGroup.Item value={preset} class={SEGMENT_CLASS}>{preset}</ToggleGroup.Item>
              {/each}
            </ToggleGroup.Root>

            <Popover.Root bind:open={customOpen}>
              <Popover.Trigger>
                {#snippet child({ props })}
                  <Button
                    {...props}
                    variant="outline"
                    size="sm"
                    class="transition-none {range === null
                      ? 'border-neutral-900 bg-neutral-900 text-white hover:bg-neutral-900 hover:text-white'
                      : 'border-neutral-200 bg-white text-neutral-900 hover:bg-neutral-100 hover:text-neutral-900'}"
                  >
                    Custom range
                  </Button>
                {/snippet}
              </Popover.Trigger>
              <Popover.Content
                align="start"
                class="max-h-[min(85vh,40rem)] w-auto max-w-[calc(100vw-2rem)] overflow-auto p-3"
              >
                <div class="grid gap-4 sm:grid-cols-2">
                  {#each SIDES as side, i (side)}
                    <div class="space-y-2 {i > 0 ? 'sm:border-l sm:border-neutral-200 sm:pl-4' : ''}">
                      <div class="flex items-center justify-between text-sm">
                        <span class="font-medium capitalize">{side}</span>
                        <span class="font-mono text-xs text-muted-foreground">
                          {pickerValue(side).replace("T", " ") || "Not set"}
                        </span>
                      </div>
                      <Calendar
                        type="single"
                        captionLayout="dropdown"
                        value={dateFromInput(pickerValue(side))}
                        onValueChange={(date) => setDatePart(side, date)}
                      />
                      <label class="flex items-center gap-2 text-xs text-muted-foreground">
                        Time
                        <Input
                          type="text"
                          inputmode="numeric"
                          maxlength={5}
                          placeholder={DEFAULT_TIME[side]}
                          value={pickerTime(side)}
                          class="h-7 w-20 text-xs"
                          oninput={(e) => onTimeInput(side, e)}
                        />
                      </label>
                    </div>
                  {/each}
                </div>
                {#if customError}
                  <p class="text-xs text-destructive" role="alert">{customError}</p>
                {/if}
                <div class="flex justify-end">
                  <Button
                    size="sm"
                    class="transition-none disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
                    disabled={!customCanApply}
                    onclick={applyCustomRange}>Apply</Button
                  >
                </div>
              </Popover.Content>
            </Popover.Root>
          </div>

          <div class="flex flex-wrap items-center gap-2">
            <ToggleGroup.Root
              type="single"
              value={view}
              onValueChange={(value) => value && setView(value as View)}
              variant="outline"
              size="sm"
              aria-label="View"
            >
              <ToggleGroup.Item value="grouped" class={SEGMENT_CLASS}>Grouped</ToggleGroup.Item>
              <ToggleGroup.Item value="stream" class={SEGMENT_CLASS}>Stream</ToggleGroup.Item>
            </ToggleGroup.Root>
            <Button variant="outline" size="sm" onclick={openCsvDialog}>
              <Download class="size-3.5" /> Export CSV
            </Button>
          </div>
        </div>
      {/if}
    </section>

    <div class="flex min-h-0 flex-1 flex-col overflow-hidden rounded-md border bg-background shadow-sm">
      {#if loading || status}
        <div class="flex h-8 shrink-0 items-center gap-2 border-b bg-muted/20 px-4 text-xs {statusError ? 'text-destructive' : 'text-muted-foreground'}" role="status" aria-live="polite">
          {#if loading}
            <span class="size-3 animate-spin rounded-full border-2 border-current border-t-transparent" aria-hidden="true"></span>
          {/if}
          {status}
        </div>
      {/if}
      {#if rows.length === 0}
        <div class="flex flex-1 flex-col items-center justify-center gap-2 p-10 text-center">
          <Search class="size-8 text-muted-foreground/60" aria-hidden="true" />
          <p class="text-sm font-medium">No incidents found</p>
          <p class="text-xs text-muted-foreground">Try a wider time range or clear your filters.</p>
          {#if pills.length > 0}
            <Button variant="outline" size="sm" onclick={clearAll}>Clear filters</Button>
          {/if}
        </div>
      {:else}
        <div class="min-h-0 flex-1 overflow-auto [&_[data-slot=table-container]]:overflow-visible">
        <Table.Root>
          <Table.Header class="sticky top-0 z-10 select-none bg-background">
            <Table.Row>
              {#each headers() as header (header)}
                <Table.Head>{header}</Table.Head>
              {/each}
            </Table.Row>
          </Table.Header>
          <Table.Body>
            {#each rows as item, index (rowKey(item, index))}
              {@const key = rowKey(item, index)}
              {@const isOpen = expanded.includes(key)}
              {@const badgeState = item.state || item.status || ""}
              {@const stream = isStream()}
              <Table.Row
                class="cursor-pointer"
                onclick={(e) => {
                  if (!(e.target as HTMLElement).closest("button")) toggleRow(key);
                }}
              >
                <Table.Cell class="w-8">
                  <Button
                    variant="ghost"
                    size="icon-sm"
                    aria-label={isOpen ? "Hide details" : "Show details"}
                    aria-expanded={isOpen}
                    onclick={() => toggleRow(key)}
                  >
                    <ChevronRight class="transition-transform {isOpen ? 'rotate-90' : ''}" />
                  </Button>
                </Table.Cell>
                <Table.Cell>
                  <Badge variant={badgeState === "FIRING" ? "destructive" : "secondary"}>{badgeState}</Badge>
                </Table.Cell>
                {#each [["alertname", item.alertname], ["instance", item.instance], ["job", item.job]] as [field, value] (field)}
                  <Table.Cell>
                    {#if value}
                      <span class="group inline-flex items-center gap-1">
                        <span>{value}</span>
                        <Button
                          variant="ghost"
                          size="icon-xs"
                          class="opacity-0 group-hover:opacity-100"
                          title={`Filter ${field} = ${value}`}
                          aria-label={`Filter ${field} = ${value}`}
                          onclick={() => addPill(field!, String(value))}
                        >
                          <Plus class="size-3" />
                        </Button>
                      </span>
                    {:else}
                      <span class="text-muted-foreground">-</span>
                    {/if}
                  </Table.Cell>
                {/each}
                <Table.Cell class="font-mono text-xs">
                  {#if formatTime(stream ? item.timestamp : item.starts_at)}
                    {formatTime(stream ? item.timestamp : item.starts_at)}
                  {:else}
                    <span class="font-sans text-muted-foreground">-</span>
                  {/if}
                </Table.Cell>
                <Table.Cell class="font-mono text-xs">
                  {#if formatDuration(item.duration_seconds ?? item.current_duration_seconds)}
                    {formatDuration(item.duration_seconds ?? item.current_duration_seconds)}
                  {:else}
                    <span class="font-sans text-muted-foreground">-</span>
                  {/if}
                </Table.Cell>
                <Table.Cell>
                  {#if item.resolved_by}{item.resolved_by}{:else}<span class="text-muted-foreground">-</span>{/if}
                </Table.Cell>
              </Table.Row>
              {#if isOpen}
                <Table.Row class="bg-muted/40 hover:bg-muted/40">
                  <Table.Cell colspan={8}>
                    {#if sortedEntries(item.labels).length}
                      <h3 class="mb-1 text-xs font-semibold uppercase tracking-wide text-muted-foreground">Labels</h3>
                      <div class="mb-3 flex flex-wrap gap-1.5">
                        {#each sortedEntries(item.labels) as [k, v] (k)}
                          <Button
                            variant="outline"
                            size="xs"
                            class="rounded-full font-normal"
                            title="Add as filter"
                            onclick={() => addPill(`label.${k}`, String(v))}
                          >
                            <span class="font-medium">{k}</span>
                            <span class="text-muted-foreground">{String(v)}</span>
                          </Button>
                        {/each}
                      </div>
                    {/if}
                    {#if sortedEntries(item.annotations).length}
                      <h3 class="mb-1 text-xs font-semibold uppercase tracking-wide text-muted-foreground">Annotations</h3>
                      <div class="flex flex-wrap gap-1.5">
                        {#each sortedEntries(item.annotations) as [k, v] (k)}
                          <Button
                            variant="outline"
                            size="xs"
                            class="rounded-full font-normal"
                            title="Add as filter"
                            onclick={() => addPill(`annotation.${k}`, String(v))}
                          >
                            <span class="font-medium">{k}</span>
                            <span class="text-muted-foreground">{String(v)}</span>
                          </Button>
                        {/each}
                      </div>
                    {/if}
                    {#if !sortedEntries(item.labels).length && !sortedEntries(item.annotations).length}
                      <span class="text-sm text-muted-foreground">No labels or annotations.</span>
                    {/if}
                  </Table.Cell>
                </Table.Row>
              {/if}
            {/each}
          </Table.Body>
        </Table.Root>
        </div>
      {/if}
      <div class="flex h-12 shrink-0 items-center justify-between gap-2 border-t bg-background px-4 text-xs text-muted-foreground">
        <span>{showingText()}</span>
        {#if tab === "history"}
          <span class="inline-flex items-center gap-2">
            <Button
              variant="outline"
              size="sm"
              class="h-9 min-w-[76px] rounded-md px-3.5 text-sm font-medium disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
              disabled={offset === 0}
              onclick={prevPage}
            >
              <ChevronLeft class="size-4" /> Prev
            </Button>
            <Button
              variant="outline"
              size="sm"
              class="h-9 min-w-[76px] rounded-md px-3.5 text-sm font-medium disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
              disabled={view === "stream" ? rows.length < limit : offset + rows.length >= total}
              onclick={nextPage}
            >
              Next <ChevronRight class="size-4" />
            </Button>
          </span>
        {/if}
      </div>
    </div>
  </main>

  <Dialog.Root bind:open={tokenDialogOpen}>
    <Dialog.Content showCloseButton={false}>
      <Dialog.Header>
        <Dialog.Title>API Token</Dialog.Title>
        <Dialog.Description>The API requires a bearer token.</Dialog.Description>
      </Dialog.Header>
      <div class="space-y-2">
        <label class="text-sm font-medium" for="token-input">Token</label>
        <Input id="token-input" type="password" autocomplete="off" bind:value={tokenInput} />
      </div>
      <Dialog.Footer class="gap-2">
        {#if auth.token}
          <Button variant="ghost" onclick={clearTokenPrompt}>Remove token</Button>
        {/if}
        <Button variant="outline" onclick={() => finishTokenPrompt(false)}>Cancel</Button>
        <Button onclick={saveTokenPrompt}>Save</Button>
      </Dialog.Footer>
    </Dialog.Content>
  </Dialog.Root>

  <Dialog.Root bind:open={csvDialogOpen}>
    <Dialog.Content class="flex h-[85vh] max-h-[820px] w-[92vw] max-w-[calc(100vw-1rem)] flex-col overflow-hidden sm:max-w-[1400px]">
      <Dialog.Header class="shrink-0">
        <Dialog.Title>Export CSV</Dialog.Title>
        <Dialog.Description>Choose optional label and annotation columns to include.</Dialog.Description>
      </Dialog.Header>
      <div class="flex min-h-0 flex-1 flex-col gap-4 overflow-y-auto md:flex-row md:overflow-hidden">
        <div class="flex shrink-0 flex-col gap-3 md:min-h-0 md:w-[268px] md:overflow-hidden">
          <fieldset class="flex min-h-0 min-w-0 flex-col md:flex-1">
            <legend class="sr-only">Label columns</legend>
            <div class="mb-1.5 flex shrink-0 items-center justify-between gap-2">
              <span class="text-xs font-semibold uppercase tracking-wide text-muted-foreground">Label columns</span>
              <span class="flex shrink-0 items-center gap-1.5">
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="h-6 cursor-pointer select-none rounded-md border border-border bg-background px-2 py-0.5 text-xs font-medium text-foreground hover:bg-muted focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-neutral-400 disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
                  disabled={csvLabelStats.total === 0 || csvLabelStats.checked === csvLabelStats.total}
                  onclick={() => setCsvGroup(csvLabels, true)}
                >
                  Select all
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="h-6 cursor-pointer select-none rounded-md px-1.5 py-0.5 text-xs font-medium text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-neutral-400 disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
                  disabled={csvLabelStats.checked === 0}
                  onclick={() => setCsvGroup(csvLabels, false)}
                >
                  Clear
                </Button>
              </span>
            </div>
            <div class="min-h-0 max-h-48 space-y-0.5 overflow-y-auto rounded-md border p-1 md:max-h-none md:flex-1">
              {#each Object.keys(csvLabels) as key (key)}
                <label class="flex cursor-pointer items-center gap-2 rounded-sm px-1.5 py-1.5 text-sm hover:bg-muted/60">
                  <Checkbox bind:checked={csvLabels[key]} />
                  <span class="truncate">{key.slice("label.".length)}</span>
                </label>
              {:else}
                <span class="block px-1 py-1 text-xs text-muted-foreground">No label columns.</span>
              {/each}
            </div>
          </fieldset>
          <fieldset class="flex min-w-0 shrink-0 flex-col">
            <legend class="sr-only">Annotation columns</legend>
            <div class="mb-1.5 flex shrink-0 items-center justify-between gap-2">
              <span class="text-xs font-semibold uppercase tracking-wide text-muted-foreground">Annotation columns</span>
              <span class="flex shrink-0 items-center gap-1.5">
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="h-6 cursor-pointer select-none rounded-md border border-border bg-background px-2 py-0.5 text-xs font-medium text-foreground hover:bg-muted focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-neutral-400 disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
                  disabled={csvAnnotationStats.total === 0 || csvAnnotationStats.checked === csvAnnotationStats.total}
                  onclick={() => setCsvGroup(csvAnnotations, true)}
                >
                  Select all
                </Button>
                <Button
                  type="button"
                  variant="ghost"
                  size="xs"
                  class="h-6 cursor-pointer select-none rounded-md px-1.5 py-0.5 text-xs font-medium text-muted-foreground hover:bg-muted hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-neutral-400 disabled:pointer-events-auto disabled:cursor-not-allowed disabled:opacity-40"
                  disabled={csvAnnotationStats.checked === 0}
                  onclick={() => setCsvGroup(csvAnnotations, false)}
                >
                  Clear
                </Button>
              </span>
            </div>
            <div class="max-h-48 space-y-0.5 overflow-y-auto rounded-md border p-1">
              {#each Object.keys(csvAnnotations) as key (key)}
                <label class="flex cursor-pointer items-center gap-2 rounded-sm px-1.5 py-1.5 text-sm hover:bg-muted/60">
                  <Checkbox bind:checked={csvAnnotations[key]} />
                  <span class="truncate">{key.slice("annotation.".length)}</span>
                </label>
              {:else}
                <span class="block px-1 py-1 text-xs text-muted-foreground">No annotation columns.</span>
              {/each}
            </div>
          </fieldset>
        </div>
        <div class="flex min-h-[20rem] min-w-0 flex-col gap-1.5 md:min-h-0 md:flex-1">
          <div class="flex shrink-0 flex-wrap items-center justify-between gap-2 px-0.5 text-xs text-muted-foreground">
            <span>{csvColumns.length} columns · {csvTotalRows.toLocaleString()} rows to export</span>
            {#if csvTotalRows > csvPreviewRows.length}
              <span>Preview: first {csvPreviewRows.length} rows</span>
            {/if}
          </div>
          <div class="min-h-0 flex-1 overflow-auto rounded-lg border bg-background">
            <table class="w-max min-w-full border-collapse text-left font-mono text-xs">
              <caption class="sr-only">CSV preview</caption>
              <thead class="sticky top-0 z-10 select-none bg-muted">
                <tr>
                  {#each csvColumns as column (column.kind + column.name)}
                    <th
                      scope="col"
                      class="border-b border-r px-2.5 py-1.5 align-bottom last:border-r-0 {column.kind === 'base'
                        ? 'bg-muted font-semibold'
                        : 'border-t-2 border-t-foreground/50 bg-muted font-semibold'}"
                    >
                      <div class="whitespace-nowrap">{column.name}</div>
                      {#if column.kind !== "base"}
                        <div class="text-[9px] font-normal uppercase tracking-wide text-muted-foreground">{column.kind}</div>
                      {/if}
                    </th>
                  {/each}
                </tr>
              </thead>
              <tbody>
                {#each csvPreviewRows as item, index (rowKey(item, index))}
                  <tr class="odd:bg-background even:bg-muted/20">
                    {#each csvColumns as column (column.kind + column.name)}
                      <td
                        class="max-w-72 truncate whitespace-nowrap border-b border-r px-2.5 py-1.5 last:border-r-0 {column.kind === 'base'
                          ? ''
                          : 'bg-muted/30'}"
                        title={csvCellValue(item, column)}
                      >
                        {csvCellValue(item, column)}
                      </td>
                    {/each}
                  </tr>
                {:else}
                  <tr>
                    <td class="px-2.5 py-3 text-muted-foreground" colspan={csvColumns.length}>No matching rows to preview.</td>
                  </tr>
                {/each}
              </tbody>
            </table>
          </div>
        </div>
      </div>
      <Dialog.Footer class="shrink-0 gap-2">
        <Button variant="outline" onclick={() => (csvDialogOpen = false)}>Cancel</Button>
        <Button onclick={exportCsv}>Download</Button>
      </Dialog.Footer>
    </Dialog.Content>
  </Dialog.Root>
</div>
