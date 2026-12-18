import { test } from "node:test";
import assert from "node:assert/strict";
import {
  backgroundHeaderSummary,
  filterVisibleRecentJobs,
  formatElapsed,
  mergeLogSnapshot,
  RECENT_JOB_WINDOW_MS,
  shortJobId,
  taskLabel,
} from "../src/utils/backgroundTasks.ts";

test("taskLabel separates jobs from checks", () => {
  assert.deepEqual(taskLabel("job:train"), { kind: "job", name: "train" });
  assert.deepEqual(taskLabel("cargo-test"), { kind: "check", name: "cargo-test" });
});

test("formatElapsed scales units", () => {
  assert.equal(formatElapsed(-5), "0s");
  assert.equal(formatElapsed(42_000), "42s");
  assert.equal(formatElapsed(185_000), "3m 5s");
  assert.equal(formatElapsed(3_725_000), "1h 2m");
});

test("mergeLogSnapshot appends all streamed lines when nothing overlaps", () => {
  assert.equal(mergeLogSnapshot("a\nb\n", ["c", "d"], 100), "a\nb\nc\nd\n");
});

test("mergeLogSnapshot drops streamed lines already in the snapshot", () => {
  assert.equal(mergeLogSnapshot("a\nb\nc\n", ["b", "c"], 100), "a\nb\nc\n");
  assert.equal(mergeLogSnapshot("a\nb\n", ["a", "b"], 100), "a\nb\n");
});

test("mergeLogSnapshot joins a partial overlap seamlessly", () => {
  assert.equal(mergeLogSnapshot("a\nb\nc\n", ["b", "c", "d", "e"], 100), "a\nb\nc\nd\ne\n");
  // A snapshot without a trailing newline behaves the same.
  assert.equal(mergeLogSnapshot("a\nb\nc", ["c", "d"], 100), "a\nb\nc\nd\n");
});

test("mergeLogSnapshot handles an empty snapshot and empty stream", () => {
  assert.equal(mergeLogSnapshot("", ["x", "y"], 100), "x\ny\n");
  assert.equal(mergeLogSnapshot("a\n", [], 100), "a\n");
  assert.equal(mergeLogSnapshot("", [], 100), "");
});

test("mergeLogSnapshot keeps only the newest maxLines lines", () => {
  const snapshot = Array.from({ length: 8 }, (_, i) => `s${i}`).join("\n") + "\n";
  assert.equal(mergeLogSnapshot(snapshot, ["s7", "n0", "n1"], 4), "s6\ns7\nn0\nn1\n");
  assert.equal(mergeLogSnapshot(snapshot, ["n0", "n1"], 3), "s7\nn0\nn1\n");
});

test("shortJobId truncates long ids to 8 chars", () => {
  assert.equal(shortJobId("abcdef0123456789"), "abcdef01");
  assert.equal(shortJobId("abc"), "abc");
});

test("backgroundHeaderSummary distinguishes awaiting permission from running", () => {
  assert.equal(backgroundHeaderSummary(0, 0), "");
  assert.equal(backgroundHeaderSummary(1, 0), "1 awaiting permission");
  assert.equal(backgroundHeaderSummary(0, 2), "2 running");
  assert.equal(backgroundHeaderSummary(1, 2), "1 awaiting permission, 2 running");
});

test("filterVisibleRecentJobs respects window, explicit dismiss, interaction, and open log", () => {
  const now = 1_000_000;
  const jobs = [
    { id: "recent", finished_at: now - 10_000 },
    { id: "expired", finished_at: now - RECENT_JOB_WINDOW_MS - 1 },
    { id: "dismissed", finished_at: now - 5_000 },
    { id: "no-ts", finished_at: null },
  ];

  // Default: only non-expired, non-dismissed jobs with finished_at show.
  assert.deepEqual(
    filterVisibleRecentJobs(jobs, {
      now,
      dismissedIds: new Set(["dismissed"]),
      openRunId: null,
    }).map((j) => j.id),
    ["recent"]
  );

  // An open log keeps an expired job visible until closed (unless explicitly dismissed).
  assert.deepEqual(
    filterVisibleRecentJobs(jobs, {
      now,
      dismissedIds: new Set(["dismissed"]),
      openRunId: "expired",
    }).map((j) => j.id),
    ["recent", "expired"]
  );

  // User interaction after finish hides older finished jobs, unless their log is open.
  assert.deepEqual(
    filterVisibleRecentJobs(jobs, {
      now,
      dismissedIds: new Set(),
      openRunId: null,
      lastInteractionAt: now - 8_000,
    }).map((j) => j.id),
    ["dismissed"]
  );
  assert.deepEqual(
    filterVisibleRecentJobs(jobs, {
      now,
      dismissedIds: new Set(),
      openRunId: "recent",
      lastInteractionAt: now - 8_000,
    }).map((j) => j.id),
    ["recent", "dismissed"]
  );
});
