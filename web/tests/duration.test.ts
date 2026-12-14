import { test } from "node:test";
import assert from "node:assert/strict";
import {
  formatDurationMs,
  isTerminalToolStatus,
  toolCallElapsedMs,
  totalToolDurationMs,
} from "../src/utils/duration.ts";

test("formatDurationMs uses ms, seconds, then minutes", () => {
  assert.equal(formatDurationMs(0), "0ms");
  assert.equal(formatDurationMs(140), "140ms");
  assert.equal(formatDurationMs(999), "999ms");
  assert.equal(formatDurationMs(1000), "1.0s");
  assert.equal(formatDurationMs(3240), "3.2s");
  assert.equal(formatDurationMs(59_960), "1m 0s");
  assert.equal(formatDurationMs(72_000), "1m 12s");
  assert.equal(formatDurationMs(-5), "0ms");
});

test("isTerminalToolStatus matches server semantics", () => {
  for (const s of ["completed", "FAILED", " cancelled ", "error", "denied"]) {
    assert.equal(isTerminalToolStatus(s), true, s);
  }
  for (const s of ["pending", "in_progress", "", undefined, null]) {
    assert.equal(isTerminalToolStatus(s), false, String(s));
  }
});

test("toolCallElapsedMs prefers duration, else ticks from start", () => {
  assert.equal(
    toolCallElapsedMs({ status: "completed", duration_ms: 1200, started_at_ms: 1 }, 99_999),
    1200
  );
  assert.equal(
    toolCallElapsedMs({ status: "in_progress", started_at_ms: 1000 }, 3500),
    2500
  );
  assert.equal(
    toolCallElapsedMs({ status: "completed", started_at_ms: 1000, finished_at_ms: 1800 }, 9999),
    800
  );
  assert.equal(toolCallElapsedMs({ status: "completed" }, 5000), null);
});

test("totalToolDurationMs sums only timed calls", () => {
  assert.equal(totalToolDurationMs([{}, { duration_ms: null }]), null);
  assert.equal(
    totalToolDurationMs([{ duration_ms: 400 }, {}, { duration_ms: 12_000 }]),
    12_400
  );
});
