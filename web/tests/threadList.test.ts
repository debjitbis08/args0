import { test } from "node:test";
import assert from "node:assert/strict";
import {
  bumpThreadActivity,
  mergeThreads,
  threadIdFromWorktreeSlug,
} from "../src/utils/threadList.ts";

const t = (id: string, last: number, created = 1) => ({
  id,
  created_at: created,
  last_activity_at: last,
});

test("main stays first; the rest sort newest activity first", () => {
  const merged = mergeThreads([t("main", 1)], [t("a", 10), t("b", 30), t("c", 20)]);
  assert.deepEqual(merged.map((c) => c.id), ["main", "b", "c", "a"]);
});

test("merging a page dedupes and keeps newer local activity", () => {
  const loaded = mergeThreads([], [t("main", 1), t("a", 50), t("b", 40)]);
  const merged = mergeThreads(loaded, [t("a", 20), t("z", 5)]);
  assert.deepEqual(merged.map((c) => c.id), ["main", "a", "b", "z"]);
  assert.equal(merged.find((c) => c.id === "a")?.last_activity_at, 50);
});

test("ties break by id descending, matching the server cursor", () => {
  const merged = mergeThreads([], [t("a", 7), t("b", 7)]);
  assert.deepEqual(merged.map((c) => c.id), ["b", "a"]);
});

test("activity moves a loaded thread to the top; unknown threads return null", () => {
  const loaded = mergeThreads([], [t("main", 1), t("a", 50), t("b", 40)]);
  const bumped = bumpThreadActivity(loaded, "b", 60);
  assert.deepEqual(bumped?.map((c) => c.id), ["main", "b", "a"]);
  assert.equal(bumpThreadActivity(loaded, "a", 10), loaded);
  assert.equal(bumpThreadActivity(loaded, "missing", 99), null);
});

test("legacy threads without last_activity_at fall back to created_at", () => {
  const merged = mergeThreads([], [{ id: "old", created_at: 100 }, t("new", 50)]);
  assert.deepEqual(merged.map((c) => c.id), ["old", "new"]);
});

test("thread ids are recovered only from thread-scoped worktree slugs", () => {
  assert.equal(threadIdFromWorktreeSlug("thread-t-00e4c4"), "t-00e4c4");
  assert.equal(threadIdFromWorktreeSlug("abc-coder"), null);
  assert.equal(threadIdFromWorktreeSlug("thread-"), null);
});
