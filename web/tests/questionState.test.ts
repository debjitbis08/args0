import { test } from "node:test";
import assert from "node:assert/strict";
import type {
  ActiveRunView,
  Message,
  PendingQuestionView,
  QaInteractionRecord,
  QuestionPrompt,
} from "../src/types.ts";
import {
  applyTurnEndQuestionEvent,
  buildLocalQaRecord,
  findTurnEndAnswer,
  isHumanInvocation,
  messageQaInteractions,
  turnEndQuestionFromMessage,
  unansweredTurnEndQuestions,
  upsertRunQaInteraction,
} from "../src/utils/questionState.ts";

function makePrompt(id: string, question: string): QuestionPrompt {
  return {
    id,
    question,
    context: null,
    options: [
      { id: "a", label: "Option A", description: null, recommended: true },
      { id: "b", label: "Option B", description: null, recommended: false },
    ],
    multi_select: false,
    allow_other: true,
    other_placeholder: null,
  };
}

function makeRecord(
  prompt: QuestionPrompt,
  source: string,
  requestId = `req-${prompt.id}`
): QaInteractionRecord {
  return {
    request_id: requestId,
    source,
    prompt,
    response: {
      status: "answered",
      selected_ids: ["a"],
      selected_labels: ["Option A"],
      other_text: null,
    },
    answered_at: 1700000000,
  };
}

test("unansweredTurnEndQuestions returns all prompts in order when none are answered", () => {
  const q1 = makePrompt("q1", "First question?");
  const q2 = makePrompt("q2", "Second question?");
  assert.deepEqual(unansweredTurnEndQuestions(42, [q1, q2], undefined, {}), [
    q1,
    q2,
  ]);
});

test("unansweredTurnEndQuestions filters out prompts answered in qa_interactions", () => {
  const q1 = makePrompt("q1", "First question?");
  const q2 = makePrompt("q2", "Second question?");
  const rec = makeRecord(q1, "turn_end_block");
  assert.deepEqual(unansweredTurnEndQuestions(42, [q1, q2], [rec], {}), [q2]);
  assert.equal(findTurnEndAnswer(42, q1, [rec], {}), rec);
});

test("unansweredTurnEndQuestions filters out prompts present in optimistic localAnswers", () => {
  const q1 = makePrompt("q1", "First question?");
  const q2 = makePrompt("q2", "Second question?");
  const localRec = makeRecord(q2, "turn_end_block", "42:q2");
  assert.deepEqual(
    unansweredTurnEndQuestions(42, [q1, q2], [], { "42:q2": localRec }),
    [q1]
  );
  assert.equal(
    findTurnEndAnswer(42, q2, [], { "42:q2": localRec }),
    localRec
  );
});

test("multi-question message hides only answered questions and keeps remaining ones", () => {
  const q1 = makePrompt("q1", "Pick target");
  const q2 = makePrompt("q2", "Pick strategy");
  const q3 = makePrompt("q3", "Confirm?");
  const persisted = makeRecord(q1, "turn_end_block");
  const local = makeRecord(q3, "turn_end_block", "7:q3");

  assert.deepEqual(
    unansweredTurnEndQuestions(7, [q1, q2, q3], [persisted], { "7:q3": local }),
    [q2]
  );
  assert.deepEqual(
    unansweredTurnEndQuestions(
      7,
      [q1, q2, q3],
      [persisted, makeRecord(q2, "turn_end_block"), local],
      {}
    ),
    []
  );
});

test("mid-turn mcp_ask_user or acp_elicit record with colliding q1 id does not hide turn-end q1", () => {
  const midTurnPrompt = makePrompt("q1", "Mid-turn clarification?");
  const turnEndPrompt = makePrompt("q1", "Turn-end follow-up?");
  const mcpRecord = makeRecord(midTurnPrompt, "mcp_ask_user", "req-mcp");
  const acpRecord = makeRecord(midTurnPrompt, "acp_elicit", "req-acp");

  assert.equal(
    findTurnEndAnswer(10, turnEndPrompt, [mcpRecord, acpRecord], {}),
    null
  );
  assert.deepEqual(
    unansweredTurnEndQuestions(
      10,
      [turnEndPrompt],
      [mcpRecord, acpRecord],
      {}
    ),
    [turnEndPrompt]
  );
});

test("legacy record without source matches only when both id and question match", () => {
  const prompt = makePrompt("q1", "Legacy question?");
  const differentPrompt = makePrompt("q1", "New turn-end question?");
  const legacySame = makeRecord(prompt, "");
  const legacyDiff = makeRecord(differentPrompt, "");

  assert.equal(findTurnEndAnswer(5, prompt, [legacySame], {}), legacySame);
  assert.equal(findTurnEndAnswer(5, prompt, [legacyDiff], {}), null);
});

function makeMessage(
  id: number,
  conversation_id: string,
  kind: string,
  content: string,
  meta: Record<string, unknown> = {}
): Message {
  return {
    id,
    conversation_id,
    kind,
    role: "Coder",
    content,
    refs: [],
    meta,
    created_at: id,
  };
}

test("turnEndQuestionFromMessage lists only unanswered prompts on result messages", () => {
  const questions = [makePrompt("q1", "First?"), makePrompt("q2", "Second?")];
  const result = makeMessage(10, "t1", "result", "pick", { questions });
  assert.deepEqual(turnEndQuestionFromMessage(result)?.question_ids, ["q1", "q2"]);

  const partly = makeMessage(10, "t1", "result", "pick", {
    questions,
    qa_interactions: [
      { source: "mcp_ask_user", prompt: { id: "q1", question: "First?" } },
      { source: "turn_end_block", prompt: { id: "q2", question: "Second?" } },
    ],
  });
  assert.deepEqual(turnEndQuestionFromMessage(partly)?.question_ids, ["q1"]);

  assert.equal(
    turnEndQuestionFromMessage(
      makeMessage(11, "t1", "invocation", "x", { questions })
    ),
    null
  );
  assert.equal(turnEndQuestionFromMessage(makeMessage(12, "t1", "result", "x")), null);
});

test("isHumanInvocation excludes handoffs and args0 follow-ups", () => {
  assert.equal(isHumanInvocation(makeMessage(1, "t", "invocation", "@Coder go")), true);
  assert.equal(
    isHumanInvocation(
      makeMessage(2, "t", "invocation", "@Referee check", {
        delegated_by_role: "Planner",
      })
    ),
    false
  );
  assert.equal(
    isHumanInvocation(makeMessage(3, "t", "invocation", "[args0 delegation result] ok")),
    false
  );
  assert.equal(isHumanInvocation(makeMessage(4, "t", "result", "@Coder go")), false);
});

test("applyTurnEndQuestionEvent tracks turn-end questions across message events", () => {
  const questions = [makePrompt("q1", "First?")];
  let state = applyTurnEndQuestionEvent(
    [],
    "created",
    makeMessage(10, "t1", "result", "pick", { questions })
  );
  state = applyTurnEndQuestionEvent(
    state,
    "created",
    makeMessage(11, "t2", "result", "pick", { questions })
  );
  assert.deepEqual(
    state.map((q) => q.message_id),
    [10, 11]
  );

  // Handoffs and unrelated results keep the question waiting.
  const before = state;
  state = applyTurnEndQuestionEvent(
    state,
    "created",
    makeMessage(12, "t1", "invocation", "@Referee", { delegated_by_role: "Coder" })
  );
  state = applyTurnEndQuestionEvent(
    state,
    "updated",
    makeMessage(99, "t1", "result", "other", { questions })
  );
  assert.deepEqual(state, before);

  // Answering drops the entry.
  state = applyTurnEndQuestionEvent(
    state,
    "updated",
    makeMessage(11, "t2", "result", "pick", {
      questions,
      qa_interactions: [{ source: "turn_end_block", prompt: { id: "q1" } }],
    })
  );
  assert.deepEqual(
    state.map((q) => q.message_id),
    [10]
  );

  // A new human message in the thread supersedes it.
  state = applyTurnEndQuestionEvent(
    state,
    "created",
    makeMessage(13, "t1", "invocation", "@Coder something else")
  );
  assert.deepEqual(state, []);

  state = applyTurnEndQuestionEvent(
    [],
    "created",
    makeMessage(14, "t3", "result", "pick", { questions })
  );
  assert.deepEqual(applyTurnEndQuestionEvent(state, "deleted", { id: 14 }), []);
});

function makePending(overrides: Partial<PendingQuestionView> = {}): PendingQuestionView {
  return {
    request_id: "req-1",
    run_id: "run-1",
    conversation_id: "main",
    role: "Coder",
    source: "mcp_ask_user",
    prompt: makePrompt("q1", "Choose target?"),
    created_at: 1700000000,
    ...overrides,
  };
}

function makeRun(overrides: Partial<ActiveRunView> = {}): ActiveRunView {
  return {
    run_id: "run-1",
    conversation_id: "main",
    invocation_id: 1,
    role: "Coder",
    provider: "agy",
    session_mode: "continue",
    worktree: "thread-main",
    status: "running",
    text: "",
    thinking: "",
    tool_calls: [],
    usage: null,
    started_at: 1700000000,
    ...overrides,
  };
}

test("buildLocalQaRecord mirrors server answer/cancel normalization", () => {
  const pending = makePending();
  const explicit = buildLocalQaRecord(pending, ["a"], ["Option A"], "  extra note  ", false, 123);
  assert.deepEqual(explicit, {
    request_id: "req-1",
    source: "mcp_ask_user",
    prompt: pending.prompt,
    response: {
      status: "answered",
      selected_ids: ["a"],
      selected_labels: ["Option A"],
      other_text: "extra note",
    },
    answered_at: 123,
  });

  // Resolves missing labels from prompt options or falls back to id, and normalizes blank otherText.
  const fallback = buildLocalQaRecord(pending, ["b", "custom"], [], "   ", false, 124);
  assert.deepEqual(fallback.response, {
    status: "answered",
    selected_ids: ["b", "custom"],
    selected_labels: ["Option B", "custom"],
    other_text: null,
  });

  const cancelled = buildLocalQaRecord(pending, ["a"], ["Option A"], "ignored", true, 125);
  assert.deepEqual(cancelled.response, { status: "cancelled" });
  assert.equal(cancelled.answered_at, 125);
});

test("upsertRunQaInteraction appends, reconciles by request_id, and preserves unknown runs", () => {
  const run1 = makeRun({ run_id: "run-1" });
  const run2 = makeRun({ run_id: "run-2" });
  const runs = [run1, run2];

  // Unknown run returns exact reference.
  const q1 = makeRecord(makePrompt("q1", "First?"), "mcp_ask_user", "req-1");
  assert.equal(upsertRunQaInteraction(runs, "missing", q1), runs);

  // Optimistic append onto run-1.
  const afterFirst = upsertRunQaInteraction(runs, "run-1", q1);
  assert.deepEqual(afterFirst[0].qa_interactions, [q1]);
  assert.equal(afterFirst[1], run2);

  // Append second Q&A on same run.
  const q2 = makeRecord(makePrompt("q2", "Second?"), "acp_elicit", "req-2");
  const afterSecond = upsertRunQaInteraction(afterFirst, "run-1", q2);
  assert.deepEqual(afterSecond[0].qa_interactions, [q1, q2]);

  // Canonical server record replaces optimistic entry in place without duplicating or reordering.
  const canonicalQ1: QaInteractionRecord = { ...q1, answered_at: 1700000999 };
  const afterCanonical = upsertRunQaInteraction(afterSecond, "run-1", canonicalQ1);
  assert.deepEqual(afterCanonical[0].qa_interactions, [canonicalQ1, q2]);
});

test("messageQaInteractions merges persisted and unpersisted optimistic turn-end answers", () => {
  const p1 = makePrompt("q1", "Turn-end Q1?");
  const p2 = makePrompt("q2", "Turn-end Q2?");
  const persistedQ1 = makeRecord(p1, "turn_end_block", "req-te-1");
  const midTurnColliding = makeRecord(
    makePrompt("q1", "Mid-turn Q1?"),
    "mcp_ask_user",
    "req-mid-1"
  );

  // Persisted only -> returns exact persisted array when no matching local entries.
  const persistedList = [persistedQ1];
  assert.equal(messageQaInteractions(42, persistedList, {}), persistedList);

  // Appends unpersisted local turn-end answer for message 42, ignores other messages.
  const localQ2 = makeRecord(p2, "turn_end_block", "42:q2");
  const otherMsg = makeRecord(p1, "turn_end_block", "99:q1");
  assert.deepEqual(
    messageQaInteractions(42, [persistedQ1], { "42:q2": localQ2, "99:q1": otherMsg }),
    [persistedQ1, localQ2]
  );

  // Does not duplicate once persisted.
  assert.deepEqual(
    messageQaInteractions(42, [persistedQ1, localQ2], { "42:q2": localQ2 }),
    [persistedQ1, localQ2]
  );

  // Colliding mid-turn mcp_ask_user q1 does not suppress local turn-end q1.
  const localTurnEndQ1 = makeRecord(p1, "turn_end_block", "42:q1");
  assert.deepEqual(
    messageQaInteractions(42, [midTurnColliding], { "42:q1": localTurnEndQ1 }),
    [midTurnColliding, localTurnEndQ1]
  );
});
