import { test } from "node:test";
import assert from "node:assert/strict";
import {
  decodeSelection,
  defaultInspectorSelection,
  encodeSelection,
  liveWorktreeOptions,
  reconcileLiveSelection,
  reconcileTurnSelection,
} from "../src/utils/inspectorSelection.ts";

const convs = [{ id: "main" }, { id: "bug fixes" }, { id: "other" }];

test("selection values round-trip, including slugs with colons/dashes", () => {
  for (const sel of [
    { kind: "live", slug: "thread-bug-fixes", diffKind: "uncommitted" },
    { kind: "live", slug: "a:b", diffKind: "committed" },
    { kind: "turn", id: 42 },
  ] as const) {
    assert.deepEqual(decodeSelection(encodeSelection(sel)), sel);
  }
  assert.equal(decodeSelection(""), null);
  assert.equal(decodeSelection("turn:x"), null);
});

test("live options only include worktrees owned by the conversation, thread first", () => {
  const wts = [
    { slug: "bug-fixes-coder", dirty_files: 1, ahead_of_repo_head: 0 },
    { slug: "thread-bug-fixes", dirty_files: 0, ahead_of_repo_head: 2 },
    { slug: "thread-other", dirty_files: 5 },
  ];
  assert.deepEqual(liveWorktreeOptions("bug fixes", wts, convs, "Coder"), [
    { slug: "thread-bug-fixes", diffKind: "uncommitted", count: 0 },
    { slug: "thread-bug-fixes", diffKind: "committed", count: 2 },
    { slug: "bug-fixes-coder", diffKind: "uncommitted", count: 1 },
  ]);
  assert.deepEqual(liveWorktreeOptions("main", wts, convs, "Coder"), []);
});

test("defaults to a live worktree with changes, else newest turn", () => {
  const turns = [{ id: 9 }, { id: 3 }];
  const clean = [{ slug: "thread-x", diffKind: "uncommitted" as const, count: 0 }];
  assert.deepEqual(defaultInspectorSelection(clean, turns), { kind: "turn", id: 9 });
  assert.equal(defaultInspectorSelection(clean, []), null);
  assert.deepEqual(
    defaultInspectorSelection(
      [...clean, { slug: "thread-x", diffKind: "committed", count: 1 }],
      turns
    ),
    { kind: "live", slug: "thread-x", diffKind: "committed" }
  );
  assert.deepEqual(
    defaultInspectorSelection([{ slug: "thread-x", diffKind: "uncommitted", count: 2 }], turns),
    { kind: "live", slug: "thread-x", diffKind: "uncommitted" }
  );
});

test("reconcile drops selections from another conversation or removed worktrees", () => {
  assert.equal(reconcileTurnSelection(5, [{ id: 5 }]), 5);
  assert.equal(reconcileTurnSelection(5, [{ id: 6 }]), null);
  assert.equal(reconcileTurnSelection(null, [{ id: 6 }]), null);
  const live = [{ slug: "thread-x", diffKind: "uncommitted" as const, count: 0 }];
  assert.deepEqual(
    reconcileLiveSelection({ slug: "thread-x", diffKind: "committed" }, live),
    { slug: "thread-x", diffKind: "uncommitted" }
  );
  assert.equal(reconcileLiveSelection({ slug: "thread-y", diffKind: "uncommitted" }, live), null);
});
