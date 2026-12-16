import { test } from "node:test";
import assert from "node:assert/strict";
import { buildTurnSegments, lastToolGroupIndex } from "../src/utils/turnSegments.ts";
import type { ToolCallState } from "../src/types.ts";

const tc = (id: string, text_offset?: number): ToolCallState => ({
  tool_call_id: id,
  title: id,
  status: "completed",
  text_offset,
});

test("interleaves text and tool groups in arrival order", () => {
  const text = "Looking.Found it.Done.";
  const segs = buildTurnSegments(text, [tc("a", 8), tc("b", 8), tc("c", 17)]);
  assert.deepEqual(
    segs.map((s) => (s.kind === "text" ? s.text : s.calls.map((c) => c.tool_call_id).join(","))),
    ["Looking.", "a,b", "Found it.", "c", "Done."]
  );
  assert.equal(lastToolGroupIndex(segs), 3);
});

test("whitespace or stripped text between calls merges groups", () => {
  const text = "Hi\n\n<x>\n";
  const segs = buildTurnSegments(
    text,
    [tc("a", 2), tc("b", 4), tc("c", 8)],
    (s) => s.replace("<x>", "")
  );
  assert.deepEqual(segs.map((s) => s.kind), ["text", "tools"]);
  assert.equal(segs[1].kind === "tools" && segs[1].calls.length, 3);
});

test("legacy calls without offsets lead; offsets are clamped and monotonic", () => {
  const segs = buildTurnSegments("final", [tc("old"), tc("x", 99), tc("y", 2)]);
  assert.deepEqual(segs.map((s) => s.kind), ["tools", "text", "tools"]);
  assert.equal(segs[1].kind === "text" && segs[1].text, "final");
  assert.equal(lastToolGroupIndex(buildTurnSegments("only text", [])), -1);
});
