import { test } from "node:test";
import assert from "node:assert/strict";
import { conversationOwningWorktree, sanitizeSlug } from "../src/utils/worktreeOwner.ts";

test("sanitizeSlug mirrors the Rust implementation", () => {
  assert.equal(sanitizeSlug("m7"), "m7");
  assert.equal(sanitizeSlug("a b/c"), "a-b-c");
  assert.equal(sanitizeSlug("--x--"), "x");
  assert.equal(sanitizeSlug("é"), "worktree");
});

test("routes comments to the owning conversation, not the selected one", () => {
  const convs = [{ id: "other" }, { id: "m7" }, { id: "abc" }];
  assert.equal(conversationOwningWorktree("thread-m7", convs, "coder"), "m7");
  assert.equal(conversationOwningWorktree("abc-coder", convs, "Coder"), "abc");
  assert.equal(conversationOwningWorktree("thread-missing", convs, "coder"), null);
  assert.equal(conversationOwningWorktree("abc-coder", convs, null), null);
});
