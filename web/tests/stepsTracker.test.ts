import { test } from "node:test";
import assert from "node:assert/strict";
import {
  defaultStepsCollapsed,
  deriveThreadSteps,
  latestStepsCall,
  stepsHeaderHeadline,
  stepsStateEquals,
} from "../src/utils/stepsTracker.ts";
import type { ActiveRunView, Message, ToolCallState } from "../src/types.ts";

function makeRun(overrides: Partial<ActiveRunView> = {}): ActiveRunView {
  return {
    run_id: "run-1",
    conversation_id: "conv-1",
    invocation_id: 1,
    role: "Coder",
    provider: "agy",
    session_mode: "resume",
    worktree: "wt",
    status: "running",
    text: "",
    thinking: "",
    tool_calls: [],
    usage: null,
    started_at: 1_000,
    ...overrides,
  };
}

function makeMsg(overrides: Partial<Message> = {}): Message {
  return {
    id: 10,
    conversation_id: "conv-1",
    kind: "result",
    role: "Coder",
    content: "Done.",
    refs: [],
    created_at: 2_000,
    ...overrides,
  };
}

function stepsCall(
  id: string,
  steps: { title: string; status: string }[],
  overrides: Partial<ToolCallState> = {}
): ToolCallState {
  return {
    tool_call_id: id,
    title: "update_steps",
    kind: "other",
    status: "completed",
    input: { steps },
    ...overrides,
  };
}

test("latestStepsCall picks newest valid call, skips failed calls, and honors clears", () => {
  const calls: ToolCallState[] = [
    stepsCall("c1", [{ title: "Step 1", status: "in_progress" }]),
    stepsCall("c2", [{ title: "Step 1", status: "done" }], { status: "failed" }),
    stepsCall("c3", [{ title: "Step 1", status: "done" }], {
      status: "completed",
      output: { isError: true },
    }),
  ];
  const latest = latestStepsCall(calls);
  assert.ok(latest);
  assert.equal(latest.callKey, "c1");
  assert.equal(latest.steps[0].status, "in_progress");

  const cleared = latestStepsCall([...calls, stepsCall("c4", [])]);
  assert.ok(cleared);
  assert.equal(cleared.callKey, "c4");
  assert.equal(cleared.steps.length, 0);
});

test("deriveThreadSteps returns latest live snapshot, ignores failed calls, and clears on empty", () => {
  const run = makeRun({
    tool_calls: [
      stepsCall("c1", [
        { title: "Read code", status: "in_progress" },
        { title: "Edit file", status: "pending" },
      ]),
      stepsCall("c2", [
        { title: "Read code", status: "done" },
        { title: "Edit file", status: "in_progress" },
      ]),
      stepsCall("c3", [{ title: "Broken", status: "failed" }], { status: "failed" }),
    ],
  });

  const live = deriveThreadSteps("conv-1", [run], []);
  assert.ok(live);
  assert.equal(live.key, "run:run-1:c2");
  assert.equal(live.live, true);
  assert.equal(live.role, "Coder");
  assert.equal(live.runId, "run-1");
  assert.equal(live.messageId, null);
  assert.equal(live.summary.done, 1);
  assert.equal(live.summary.inProgress, 1);

  const clearedRun = makeRun({
    tool_calls: [...run.tool_calls, stepsCall("c4", [])],
  });
  assert.equal(deriveThreadSteps("conv-1", [clearedRun], []), null);
});

test("deriveThreadSteps shows newest result message steps and does not look back past newer results", () => {
  const olderWithSteps = makeMsg({
    id: 1,
    meta: {
      tool_calls: [stepsCall("m1", [{ title: "Pause point", status: "pending" }])],
    },
  });
  const idle = deriveThreadSteps("conv-1", [], [olderWithSteps]);
  assert.ok(idle);
  assert.equal(idle.key, "msg:1:m1");
  assert.equal(idle.live, false);
  assert.equal(idle.messageId, 1);

  const newerWithoutSteps = makeMsg({ id: 2, meta: { tool_calls: [] } });
  assert.equal(
    deriveThreadSteps("conv-1", [], [olderWithSteps, newerWithoutSteps]),
    null
  );
});

test("deriveThreadSteps handles resuming runs before they emit update_steps", () => {
  const incompleteMsg = makeMsg({
    id: 5,
    role: "Coder",
    meta: {
      tool_calls: [
        stepsCall("s1", [
          { title: "Step 1", status: "done" },
          { title: "Step 2", status: "pending" },
        ]),
      ],
    },
  });
  const completeMsg = makeMsg({
    id: 6,
    role: "Coder",
    meta: {
      tool_calls: [
        stepsCall("s2", [
          { title: "Step 1", status: "done" },
          { title: "Step 2", status: "done" },
        ]),
      ],
    },
  });

  // Same role resuming an incomplete checklist keeps it visible until replaced.
  const sameRoleRun = makeRun({ run_id: "r2", role: "coder", tool_calls: [] });
  const kept = deriveThreadSteps("conv-1", [sameRoleRun], [incompleteMsg]);
  assert.ok(kept);
  assert.equal(kept.key, "msg:5:s1");
  assert.equal(kept.live, false);

  // Different role running hides the previous role's incomplete checklist.
  const otherRoleRun = makeRun({ run_id: "r3", role: "Reviewer", tool_calls: [] });
  assert.equal(
    deriveThreadSteps("conv-1", [otherRoleRun], [incompleteMsg]),
    null
  );

  // Any new run hides an already-complete persisted checklist.
  assert.equal(
    deriveThreadSteps("conv-1", [sameRoleRun], [completeMsg]),
    null
  );
});

test("deriveThreadSteps picks the latest update_steps call across concurrent active runs", () => {
  const earlierRun = makeRun({
    run_id: "r-early",
    role: "Planner",
    started_at: 1_000,
    tool_calls: [
      stepsCall("a1", [{ title: "Plan", status: "done" }], {
        started_at_ms: 1_200,
      }),
    ],
  });
  const laterRun = makeRun({
    run_id: "r-late",
    role: "Coder",
    started_at: 1_500,
    tool_calls: [
      stepsCall("b1", [{ title: "Implement", status: "in_progress" }], {
        started_at_ms: 1_800,
      }),
    ],
  });

  const picked = deriveThreadSteps("conv-1", [earlierRun, laterRun], []);
  assert.ok(picked);
  assert.equal(picked.runId, "r-late");
  assert.equal(picked.role, "Coder");

  // If the earlier run subsequently emitted a fresher update_steps call, it wins.
  const refreshedEarly = makeRun({
    ...earlierRun,
    tool_calls: [
      ...earlierRun.tool_calls,
      stepsCall("a2", [{ title: "Re-plan", status: "in_progress" }], {
        started_at_ms: 2_500,
      }),
    ],
  });
  const pickedRefreshed = deriveThreadSteps(
    "conv-1",
    [refreshedEarly, laterRun],
    []
  );
  assert.ok(pickedRefreshed);
  assert.equal(pickedRefreshed.runId, "r-early");
  assert.equal(pickedRefreshed.key, "run:r-early:a2");
});

test("stepsStateEquals, defaultStepsCollapsed, and stepsHeaderHeadline", () => {
  const baseRun = makeRun({
    tool_calls: [
      stepsCall("c1", [
        { title: "One", status: "done" },
        { title: "Two", status: "in_progress" },
      ]),
    ],
  });
  const a = deriveThreadSteps("conv-1", [baseRun], []);
  const b = deriveThreadSteps(
    "conv-1",
    [{ ...baseRun, text: "streaming chunk..." }],
    []
  );
  assert.ok(a && b);
  assert.equal(stepsStateEquals(a, b), true);
  assert.equal(stepsStateEquals(a, null), false);

  const changedStatus = deriveThreadSteps(
    "conv-1",
    [
      makeRun({
        tool_calls: [
          stepsCall("c1", [
            { title: "One", status: "done" },
            { title: "Two", status: "done" },
          ]),
        ],
      }),
    ],
    []
  );
  assert.equal(stepsStateEquals(a, changedStatus), false);

  assert.equal(defaultStepsCollapsed(a), false);
  assert.equal(stepsHeaderHeadline(a), "Two");

  const doneMsg = makeMsg({
    meta: {
      tool_calls: [
        stepsCall("c1", [
          { title: "One", status: "done" },
          { title: "Two", status: "skipped" },
        ]),
      ],
    },
  });
  const doneState = deriveThreadSteps("conv-1", [], [doneMsg]);
  assert.ok(doneState);
  assert.equal(defaultStepsCollapsed(doneState), true);
  assert.equal(stepsHeaderHeadline(doneState), "All steps completed · 1 skipped");

  const failedMsg = makeMsg({
    meta: {
      tool_calls: [
        stepsCall("c1", [
          { title: "One", status: "done" },
          { title: "Verify fix", status: "failed" },
        ]),
      ],
    },
  });
  const failedState = deriveThreadSteps("conv-1", [], [failedMsg]);
  assert.ok(failedState);
  assert.equal(defaultStepsCollapsed(failedState), false);
  assert.equal(stepsHeaderHeadline(failedState), "Verify fix");

  const pendingMsg = makeMsg({
    meta: {
      tool_calls: [
        stepsCall("c1", [
          { title: "One", status: "done" },
          { title: "Follow up", status: "pending" },
        ]),
      ],
    },
  });
  const pendingState = deriveThreadSteps("conv-1", [], [pendingMsg]);
  assert.ok(pendingState);
  assert.equal(defaultStepsCollapsed(pendingState), false);
  assert.equal(stepsHeaderHeadline(pendingState), "Next: Follow up");
});
