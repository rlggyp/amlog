import { test } from "bun:test";
import assert from "node:assert/strict";
import {
  applySuggestion,
  parseInputState,
  parseWindow,
  pillToText,
  pillsToParams,
  paramsToPills,
  scopeCacheKey,
  textToPill,
  type Pill,
} from "./query";

const roundTrip = (pills: Pill[]) => paramsToPills(pillsToParams(pills));

test("encodes one exact value per key", () => {
  const params = pillsToParams([{ key: "alertname", op: "=", values: ["NodeDown"] }]);
  assert.equal(params.toString(), "alertname=NodeDown");
});

test("encodes OR and negation", () => {
  const params = pillsToParams([
    { key: "job", op: "|", values: ["node", "blackbox"] },
    { key: "label.env", op: "!=", values: ["prod"] },
  ]);
  assert.equal(params.toString(), "job=node%7Cblackbox&label.env=%21prod");
  assert.deepEqual(
    roundTrip([
      { key: "job", op: "|", values: ["node", "blackbox"] },
      { key: "label.env", op: "!=", values: ["prod"] },
    ]),
    [
      { key: "job", op: "|", values: ["node", "blackbox"] },
      { key: "label.env", op: "!=", values: ["prod"] },
    ]
  );
});

test("negated OR is a single !-prefixed value", () => {
  const params = pillsToParams([
    { key: "instance", op: "!=", values: ["Bandung", "Jakarta"] },
  ]);
  assert.equal(params.toString(), "instance=%21Bandung%7CJakarta");
  assert.deepEqual(paramsToPills(params), [
    { key: "instance", op: "!=", values: ["Bandung", "Jakarta"] },
  ]);
});

test("a literal pipe repeats the key instead of splitting", () => {
  const params = pillsToParams([
    { key: "label.site", op: "=", values: ["Server|01"] },
  ]);
  assert.deepEqual(params.getAll("label.site"), ["Server|01", "Server|01"]);
  assert.deepEqual(paramsToPills(params), [
    { key: "label.site", op: "=", values: ["Server|01"] },
  ]);
});

test("a single pipe value is split as OR", () => {
  assert.deepEqual(paramsToPills(new URLSearchParams("job=node|blackbox")), [
    { key: "job", op: "|", values: ["node", "blackbox"] },
  ]);
});

test("a literal pipe in a multi-value pill uses repeated keys", () => {
  const pills: Pill[] = [{ key: "job", op: "|", values: ["a|b", "c"] }];
  const params = pillsToParams(pills);
  assert.deepEqual(params.getAll("job"), ["a|b", "c"]);
  assert.deepEqual(paramsToPills(params), pills);
});

test("a literal pipe in a negated multi-value pill prefixes every key", () => {
  const pills: Pill[] = [{ key: "job", op: "!=", values: ["a|b", "c"] }];
  const params = pillsToParams(pills);
  assert.deepEqual(params.getAll("job"), ["!a|b", "!c"]);
  assert.deepEqual(paramsToPills(params), pills);
});

test("parseWindow keeps a missing side null and rejects non-numbers", () => {
  assert.deepEqual(parseWindow(new URLSearchParams("from=1796314000")), {
    from: 1796314000,
    to: null,
  });
  assert.deepEqual(parseWindow(new URLSearchParams("to=1796314000")), {
    from: null,
    to: 1796314000,
  });
  assert.deepEqual(parseWindow(new URLSearchParams("from=abc")), {
    from: null,
    to: null,
  });
});

test("scopeCacheKey separates tab and preset, not the moving window", () => {
  assert.equal(scopeCacheKey("active", "7d"), "active");
  assert.equal(scopeCacheKey("history", "7d"), "history:7d");
  assert.equal(scopeCacheKey("history", "30d"), "history:30d");
  assert.equal(scopeCacheKey("history", null), "history:custom");
});

test("non-pill params are ignored", () => {
  const params = new URLSearchParams(
    "range=7d&from=1&to=2&offset=100&limit=1000&view=stream&labels=a,b&annotations=x,y&alertname=A"
  );
  assert.deepEqual(paramsToPills(params), [
    { key: "alertname", op: "=", values: ["A"] },
  ]);
});

test("stage 1 while no operator is typed", () => {
  assert.deepEqual(parseInputState("  label.en"), { stage: "key", keyQuery: "label.en" });
  assert.deepEqual(parseInputState(""), { stage: "key", keyQuery: "" });
});

test("stage 2 after = or !=, with the active segment after the last pipe", () => {
  assert.deepEqual(parseInputState("job=node|bla"), {
    stage: "value",
    key: "job",
    op: "=",
    head: "job=node|",
    selectedSegments: ["node"],
    activeSegment: "bla",
  });
  const negated = parseInputState("label.env!=pr");
  assert.equal(negated.stage === "value" && negated.op, "!=");
  assert.equal(negated.stage === "value" && negated.key, "label.env");
});

test("segments are trimmed and deduplicated; empty pipes are ignored", () => {
  const state = parseInputState("job= a | a || b|");
  assert.equal(state.stage, "value");
  if (state.stage !== "value") return;
  assert.deepEqual(state.selectedSegments, ["a", "b"]);
  assert.equal(state.activeSegment, "");
});

test("suggestion replaces the key stage with key=", () => {
  assert.equal(applySuggestion("lab", "label.env"), "label.env=");
});

test("suggestion replaces only the active segment", () => {
  assert.equal(applySuggestion("job=node|bla", "blackbox"), "job=node|blackbox");
  assert.equal(applySuggestion("job=", "node"), "job=node");
});

test("text converts to a pill and back", () => {
  assert.deepEqual(textToPill("job=node|blackbox"), {
    key: "job",
    op: "|",
    values: ["node", "blackbox"],
  });
  assert.deepEqual(textToPill("label.env!=prod"), {
    key: "label.env",
    op: "!=",
    values: ["prod"],
  });
  assert.equal(pillToText({ key: "job", op: "|", values: ["node", "blackbox"] }), "job=node|blackbox");
  assert.equal(pillToText({ key: "label.env", op: "!=", values: ["prod"] }), "label.env!=prod");
});

test("incomplete text does not become a pill", () => {
  assert.equal(textToPill("job"), null);
  assert.equal(textToPill("job="), null);
  assert.equal(textToPill("=node"), null);
});

test("typed OR becomes a pill and encodes as the joined form", () => {
  const pill = textToPill("job=a|b");
  assert.deepEqual(pill, { key: "job", op: "|", values: ["a", "b"] });
  assert.deepEqual(pillsToParams([pill!]).getAll("job"), ["a|b"]);
});

test("spaces around the operator and value are trimmed", () => {
  const state = parseInputState("state = FIRING ");
  assert.equal(state.stage, "value");
  if (state.stage !== "value") return;
  assert.equal(state.key, "state");
  assert.equal(state.op, "=");
  assert.equal(state.activeSegment, "FIRING");
  assert.deepEqual(textToPill("state = FIRING "), { key: "state", op: "=", values: ["FIRING"] });
  assert.deepEqual(textToPill("label.env != prod"), { key: "label.env", op: "!=", values: ["prod"] });
});

test("after a pipe, the already selected value is in selectedSegments", () => {
  const state = parseInputState("job=node|");
  assert.equal(state.stage, "value");
  if (state.stage !== "value") return;
  assert.deepEqual(state.selectedSegments, ["node"]);
  assert.equal(state.activeSegment, "");
});
