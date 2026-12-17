// Pure pill <-> query conversion. No DOM, so it runs under bun test.

export type PillOp = "=" | "|" | "!=";
export interface Pill {
  key: string;
  op: PillOp;
  values: string[];
}
export type InputState =
  | { stage: "key"; keyQuery: string }
  | {
      stage: "value";
      key: string;
      op: "=" | "!=";
      head: string;
      selectedSegments: string[];
      activeSegment: string;
    };

// Paging, time, view and CSV-only parameters are never pills.
export const NON_PILL_PARAMS = new Set([
  "range",
  "from",
  "to",
  "offset",
  "limit",
  "view",
  "labels",
  "annotations",
]);

function splitOr(raw: string): string[] {
  return raw
    .split("|")
    .map((s) => s.trim())
    .filter((s) => s !== "");
}

function parseEpoch(raw: string | null): number | null {
  if (raw == null || raw === "") return null;
  const value = Number(raw);
  return Number.isFinite(value) ? value : null;
}

// Keeps a missing side of a custom window as null instead of epoch 0.
export function parseWindow(params: URLSearchParams): { from: number | null; to: number | null } {
  return { from: parseEpoch(params.get("from")), to: parseEpoch(params.get("to")) };
}

// Autocomplete keys are cached per tab + preset, not per session. Presets use
// "now", so including from/to would make every lookup a miss.
export function scopeCacheKey(tab: string, range: string | null): string {
  return tab === "active" ? "active" : `history:${range ?? "custom"}`;
}

// A pill with one value containing "|" must repeat the key: the server only
// splits on "|" when it is the sole value for a key.
export function pillsToParams(pills: Pill[]): URLSearchParams {
  const params = new URLSearchParams();
  for (const pill of pills) {
    const key = pill.key;
    const values = (pill.values ?? []).filter((v) => v !== "");
    if (!key || values.length === 0) continue;

    const negated = pill.op === "!=";
    const prefix = negated ? "!" : "";

    if (values.length === 1) {
      const value = prefix + values[0];
      params.append(key, value);
      if (values[0].includes("|")) params.append(key, value);
      continue;
    }

    // A literal pipe inside any of several values cannot use the joined form:
    // the server would split it. Repeated keys are never split on "|".
    if (values.some((value) => value.includes("|"))) {
      for (const value of values) params.append(key, prefix + value);
      continue;
    }

    // shortcut: a literal value starting with "!" is read as negation; the
    // escape syntax in feat_filter_escape_syntax.md is not implemented. Add it
    // to push_filter_clause, then escape "!" here, if literal "!" is needed.
    params.append(key, prefix + values.join("|"));
  }
  return params;
}

// Smart input: stage "key" until an operator is typed, then stage "value".
// `head` is the text before the active segment, so a suggestion can replace
// only that segment.
export function parseInputState(text: string): InputState {
  const m = /^([^=]*?)(!=|=)(.*)$/s.exec(text);
  if (!m) return { stage: "key", keyQuery: text.trim() };

  const valueStart = m[1].length + m[2].length;
  const rawValue = text.slice(valueStart);
  const lastPipe = rawValue.lastIndexOf("|");
  const selected = rawValue
    .slice(0, lastPipe === -1 ? 0 : lastPipe)
    .split("|")
    .map((s) => s.trim())
    .filter((s) => s !== "");

  return {
    stage: "value",
    key: m[1].trim(),
    op: m[2] as "=" | "!=",
    head: text.slice(0, valueStart + lastPipe + 1),
    selectedSegments: [...new Set(selected)],
    activeSegment: rawValue.slice(lastPipe + 1).trim(),
  };
}

// Stage 1 replaces the whole text with "<key>=". Stage 2 keeps everything before
// the active segment, so earlier pipe segments survive.
export function applySuggestion(text: string, suggestion: string): string {
  const state = parseInputState(text);
  return state.stage === "key" ? `${suggestion}=` : state.head + suggestion;
}

// shortcut: values containing "|" cannot round-trip through typed text (the
// pipe is read as a separator). Add escaping when the smart input needs them.
export function pillToText(pill: Pill): string {
  return `${pill.key}${pill.op === "!=" ? "!=" : "="}${pill.values.join("|")}`;
}

export function textToPill(text: string): Pill | null {
  const state = parseInputState(text);
  if (state.stage !== "value" || !state.key) return null;
  const values = [...new Set([...state.selectedSegments, state.activeSegment])].filter((v) => v !== "");
  if (values.length === 0) return null;
  const op: PillOp = state.op === "!=" ? "!=" : values.length > 1 ? "|" : "=";
  return { key: state.key, op, values };
}

export function paramsToPills(params: URLSearchParams): Pill[] {
  const groups = new Map<string, string[]>();
  for (const [key, value] of params) {
    if (NON_PILL_PARAMS.has(key)) continue;
    const list = groups.get(key) ?? [];
    list.push(value);
    groups.set(key, list);
  }

  const pills: Pill[] = [];
  for (const [key, raws] of groups) {
    if (raws.length === 1) {
      let raw = raws[0];
      const negated = raw.startsWith("!");
      if (negated) raw = raw.slice(1);

      if (raw.includes("|")) {
        pills.push({ key, op: negated ? "!=" : "|", values: splitOr(raw) });
      } else {
        pills.push({ key, op: negated ? "!=" : "=", values: [raw] });
      }
      continue;
    }

    // Repeated keys are literal values and are never split on "|".
    const negated = raws.every((v) => v.startsWith("!"));
    const values = [...new Set(raws.map((v) => (negated ? v.slice(1) : v)))];
    if (values.length === 1) {
      pills.push({ key, op: negated ? "!=" : "=", values });
    } else {
      pills.push({ key, op: negated ? "!=" : "|", values });
    }
  }
  return pills;
}
