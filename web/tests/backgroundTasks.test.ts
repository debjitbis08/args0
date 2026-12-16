import { test } from "node:test";
import assert from "node:assert/strict";
import { formatElapsed, mergeLogSnapshot, taskLabel } from "../src/utils/backgroundTasks.ts";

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
