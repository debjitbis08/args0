import test from "node:test";
import assert from "node:assert/strict";
import type { Message } from "../src/types";
import {
  applyPinnedMessageUpdate,
  isMessagePinned,
  pinnedAtTimestamp,
  sortPinnedMessages,
  withMessagePinned,
} from "../src/utils/pinnedMessages";

function makeMessage(
  id: number,
  conversation_id: string,
  meta?: Record<string, unknown>,
  content = `msg ${id}`
): Message {
  return {
    id,
    conversation_id,
    kind: "result",
    role: "Coder",
    content,
    refs: [],
    meta,
    created_at: id * 10,
  };
}

test("isMessagePinned and pinnedAtTimestamp handle valid and invalid values", () => {
  assert.equal(isMessagePinned(makeMessage(1, "main")), false);
  assert.equal(isMessagePinned(makeMessage(1, "main", { pinned_at: "123" })), false);
  assert.equal(isMessagePinned(makeMessage(1, "main", { pinned_at: Number.NaN })), false);
  assert.equal(isMessagePinned(makeMessage(1, "main", { pinned_at: Infinity })), false);
  assert.equal(isMessagePinned(makeMessage(1, "main", { pinned_at: 42 })), true);

  assert.equal(pinnedAtTimestamp(makeMessage(1, "main")), 0);
  assert.equal(pinnedAtTimestamp(makeMessage(1, "main", { pinned_at: "bad" })), 0);
  assert.equal(pinnedAtTimestamp(makeMessage(1, "main", { pinned_at: Number.NaN })), 0);
  assert.equal(pinnedAtTimestamp(makeMessage(1, "main", { pinned_at: 1234 })), 1234);
});

test("sortPinnedMessages orders newest pinned first with id desc tiebreak and drops unpinned", () => {
  const msgs = [
    makeMessage(1, "main", { pinned_at: 100 }),
    makeMessage(2, "main", {}),
    makeMessage(3, "main", { pinned_at: 200 }),
    makeMessage(5, "main", { pinned_at: 200 }),
    makeMessage(4, "main", { pinned_at: 50 }),
  ];

  assert.deepEqual(
    sortPinnedMessages(msgs).map((m) => m.id),
    [5, 3, 1, 4]
  );
});

test("withMessagePinned preserves meta, is idempotent on re-pin, and removes pinned_at on unpin", () => {
  const base = makeMessage(10, "main", { title: "Keep me", tags: ["a"] });
  const pinned = withMessagePinned(base, true, 5000);
  assert.deepEqual(pinned.meta, { title: "Keep me", tags: ["a"], pinned_at: 5000 });
  assert.equal(base.meta?.pinned_at, undefined);

  const repinned = withMessagePinned(pinned, true, 9999);
  assert.equal(repinned.meta?.pinned_at, 5000);
  assert.equal(repinned.meta?.title, "Keep me");

  const unpinned = withMessagePinned(repinned, false, 10000);
  assert.deepEqual(unpinned.meta, { title: "Keep me", tags: ["a"] });
  assert.equal("pinned_at" in (unpinned.meta ?? {}), false);
});

test("applyPinnedMessageUpdate handles pin, update, unpin, and other conversations", () => {
  const a = makeMessage(1, "t1", { pinned_at: 100 }, "old");
  const b = makeMessage(2, "t1", { pinned_at: 200 }, "second");
  const initial = [b, a];

  // Add pin
  const c = makeMessage(3, "t1", { pinned_at: 300 }, "third");
  assert.deepEqual(
    applyPinnedMessageUpdate(initial, c, "t1").map((m) => m.id),
    [3, 2, 1]
  );

  // Update existing pinned message content in place
  const aUpdated = makeMessage(1, "t1", { pinned_at: 100 }, "updated");
  const afterEdit = applyPinnedMessageUpdate(initial, aUpdated, "t1");
  assert.deepEqual(afterEdit.map((m) => [m.id, m.content]), [
    [2, "second"],
    [1, "updated"],
  ]);

  // Unpin removes it
  const bUnpinned = makeMessage(2, "t1", {}, "second");
  assert.deepEqual(
    applyPinnedMessageUpdate(initial, bUnpinned, "t1").map((m) => m.id),
    [1]
  );

  // Ignore message from another conversation
  const other = makeMessage(9, "t2", { pinned_at: 999 });
  assert.deepEqual(
    applyPinnedMessageUpdate(initial, other, "t1").map((m) => m.id),
    [2, 1]
  );

  // Remove if a matching id somehow switched conversation
  const moved = makeMessage(1, "t2", { pinned_at: 999 });
  assert.deepEqual(
    applyPinnedMessageUpdate(initial, moved, "t1").map((m) => m.id),
    [2]
  );
});
