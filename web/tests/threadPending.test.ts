import { test } from "node:test";
import assert from "node:assert/strict";
import {
  countPendingByThread,
  describePendingCounts,
  pendingItems,
  sumPendingCounts,
} from "../src/utils/threadPending.ts";

test("countPendingByThread groups each kind by conversation", () => {
  const counts = countPendingByThread(
    [{ conversation_id: "a" }, { conversation_id: "b" }],
    [{ conversation_id: "a" }],
    [{ conversation_id: "a" }, { conversation_id: "a" }]
  );
  assert.deepEqual(counts.get("a"), {
    permissions: 1,
    questions: 1,
    delegations: 2,
    total: 4,
  });
  assert.deepEqual(counts.get("b"), {
    permissions: 1,
    questions: 0,
    delegations: 0,
    total: 1,
  });
  assert.equal(counts.has("c"), false);
});

test("sumPendingCounts skips threads with nothing pending", () => {
  const counts = countPendingByThread(
    [{ conversation_id: "a" }],
    [{ conversation_id: "b" }],
    []
  );
  const sum = sumPendingCounts(["a", "b", "c"].map((id) => counts.get(id)));
  assert.deepEqual(sum, { permissions: 1, questions: 1, delegations: 0, total: 2 });
});

test("describePendingCounts builds a pluralized breakdown", () => {
  assert.equal(
    describePendingCounts({ permissions: 1, questions: 1, delegations: 0, total: 2 }),
    "2 waiting approval (1 permission, 1 question)"
  );
  assert.equal(
    describePendingCounts({ permissions: 0, questions: 0, delegations: 3, total: 3 }),
    "3 waiting approval (3 handoffs)"
  );
  assert.equal(
    describePendingCounts({ permissions: 0, questions: 0, delegations: 0, total: 0 }),
    ""
  );
});

test("countPendingByThread counts each unanswered turn-end prompt as a question", () => {
  const counts = countPendingByThread(
    [],
    [{ conversation_id: "a" }],
    [],
    [
      { conversation_id: "a", question_ids: ["q1", "q2"] },
      { conversation_id: "b", question_ids: ["q1"] },
      { conversation_id: "c", question_ids: [] },
    ]
  );
  assert.deepEqual(counts.get("a"), {
    permissions: 0,
    questions: 3,
    delegations: 0,
    total: 3,
  });
  assert.equal(counts.get("b")?.questions, 1);
  assert.equal(counts.has("c"), false);
});

test("pendingItems keeps one stable id per prompt and skips answered blocks", () => {
  const turnEnd = (question_ids: string[]) =>
    pendingItems(
      [{ conversation_id: "a", request_id: "p1" }],
      [],
      [],
      [{ conversation_id: "b", message_id: 7, question_ids }]
    ).map((i) => [i.id, i.conversation_id]);
  const both = [["p1", "a"], ["message-7", "b"]];
  assert.deepEqual(turnEnd(["q1", "q2"]), both);
  assert.deepEqual(turnEnd(["q2"]), both);
  assert.deepEqual(turnEnd([]), [["p1", "a"]]);
});
