import { test } from "node:test";
import assert from "node:assert/strict";
import { MergeVerificationGate, verifyMergeTarget } from "../src/utils/mergeGate.ts";
import { readinessNeedsConfirm } from "../src/utils/checksReadiness.ts";
import type { ChecksReadiness } from "../src/types.ts";

const ready: ChecksReadiness = {
  kind: "summary",
  summary: { ready: true, running: false, blocking: [] } as any,
};
const failing: ChecksReadiness = {
  kind: "summary",
  summary: { ready: false, running: false, blocking: ["test"] } as any,
};

function deferred<T>() {
  let resolve!: (v: T) => void;
  const promise = new Promise<T>((r) => (resolve = r));
  return { promise, resolve };
}

test("selection change during verification makes the result stale (never merges B)", async () => {
  const gate = new MergeVerificationGate();
  let selected = "thread-a";
  const pending = deferred<ChecksReadiness>();
  const verified: string[] = [];
  const decision = verifyMergeTarget(gate, "thread-a", () => selected, (slug) => {
    verified.push(slug);
    return pending.promise;
  });
  // User switches to worktree B while A is being verified; B happens to be ready.
  selected = "thread-b";
  gate.invalidate();
  pending.resolve(ready);
  assert.deepEqual(await decision, { action: "stale" });
  assert.deepEqual(verified, ["thread-a"]);
});

test("switching away and back still invalidates the outstanding verification", async () => {
  const gate = new MergeVerificationGate();
  let selected = "thread-a";
  const pending = deferred<ChecksReadiness>();
  const decision = verifyMergeTarget(gate, "thread-a", () => selected, () => pending.promise);
  selected = "thread-b";
  gate.invalidate();
  selected = "thread-a";
  gate.invalidate();
  pending.resolve(ready);
  assert.equal((await decision).action, "stale");
});

test("status reload alone invalidates the verification", async () => {
  const gate = new MergeVerificationGate();
  const pending = deferred<ChecksReadiness>();
  const decision = verifyMergeTarget(gate, "thread-a", () => "thread-a", () => pending.promise);
  gate.invalidate();
  pending.resolve(ready);
  assert.equal((await decision).action, "stale");
});

test("target not current at start is stale without verifying", async () => {
  const gate = new MergeVerificationGate();
  let calls = 0;
  const decision = await verifyMergeTarget(gate, "thread-a", () => null, async () => {
    calls += 1;
    return ready;
  });
  assert.equal(decision.action, "stale");
  assert.equal(calls, 0);
});

test("unchanged selection: ready merges, not-ready asks for confirmation", async () => {
  const gate = new MergeVerificationGate();
  assert.deepEqual(
    await verifyMergeTarget(gate, "thread-a", () => "thread-a", async () => ready),
    { action: "merge", readiness: ready }
  );
  assert.deepEqual(
    await verifyMergeTarget(gate, "thread-a", () => "thread-a", async () => failing),
    { action: "confirm", readiness: failing }
  );
});

test("readiness fails closed", () => {
  assert.equal(readinessNeedsConfirm({ kind: "loading" } as ChecksReadiness), true);
  assert.equal(readinessNeedsConfirm({ kind: "unavailable", error: "x" } as ChecksReadiness), true);
  assert.equal(readinessNeedsConfirm({ kind: "none" }), false);
  assert.equal(readinessNeedsConfirm(failing), true);
  assert.equal(readinessNeedsConfirm(ready), false);
});
