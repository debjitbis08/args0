import { test } from "node:test";
import assert from "node:assert/strict";
import {
  displayPath,
  effectiveToolStatus,
  extractSteps,
  formatStepsPreview,
  normalizeStepStatus,
  summarizeSteps,
  toolDisplayTitle,
  toolExitCode,
  toolInputView,
  toolOutputView,
  toolPreview,
  truncateLines,
} from "../src/utils/toolFormat.ts";

test("commands are recognized across provider spellings", () => {
  const claude = { title: "Bash", kind: "execute", input: { command: "ls -la", description: "List" } };
  assert.deepEqual(toolInputView(claude), {
    kind: "command", command: "ls -la", cwd: null, description: "List",
  });
  assert.equal(toolPreview(claude), "ls -la");
  const gemini = { title: "cd web && npm test", kind: "execute", input: { CommandLine: "cd web && npm test", toolSummary: "Run tests" } };
  assert.equal(toolInputView(gemini).kind, "command");
  // Title already shows the command: no duplicate preview.
  assert.equal(toolPreview(gemini), null);
  const nested = { title: "Guardian Review", kind: "think", input: { action: { command: "cargo test", cwd: "/x" } } };
  assert.deepEqual(toolInputView(nested), { kind: "command", command: "cargo test", cwd: "/x", description: null });
});

test("file reads show worktree-relative path and line range", () => {
  const read = {
    title: "File web/src/App.tsx",
    kind: "read",
    input: { Path: "/home/u/.local/share/args0/projects/p/worktrees/thread-x/web/src/App.tsx", StartLine: 115, EndLine: 210 },
  };
  assert.deepEqual(toolInputView(read), {
    kind: "file", path: read.input.Path, lines: "115-210",
  });
  assert.equal(toolPreview(read), "web/src/App.tsx:115-210");
  const claudeRead = { title: "Read", kind: "read", input: { file_path: "/repo/a.rs", offset: 10, limit: 5 } };
  assert.equal(toolPreview(claudeRead), "/repo/a.rs:10-14");
  assert.equal(displayPath("/home/me/notes/x.md"), "~/notes/x.md");
});

test("edits expose old/new text; unknown inputs fall back to fields", () => {
  const edit = { title: "Edit", kind: "edit", input: { Path: "/r/a.ts", Target: "old", Replacement: "new" } };
  assert.deepEqual(toolInputView(edit), { kind: "edit", path: "/r/a.ts", oldText: "old", newText: "new" });
  const search = { title: "Search", kind: "search", input: { query: "rate limit" } };
  assert.deepEqual(toolInputView(search), { kind: "query", query: "rate limit" });
  const other = { title: "manage_task", kind: "other", input: { Action: "status", Opts: { a: 1 } } };
  const v = toolInputView(other);
  assert.equal(v.kind, "fields");
  assert.deepEqual(v.kind === "fields" && v.fields[0], { key: "Action", value: "status", multiline: false });
  assert.deepEqual(toolInputView({ title: "x", kind: "edit", input: {} }), { kind: "none" });
});

test("outputs normalize strings, exit codes, ACP content blocks and diffs", () => {
  assert.deepEqual(toolOutputView("hi").text, "hi");
  const exec = toolOutputView({ exit_code: 2, output: "boom" });
  assert.equal(exec.text, "boom");
  assert.equal(exec.exitCode, 2);
  assert.equal(toolOutputView({ exit_code: 0 }).exitCode, 0);
  assert.equal(toolOutputView({ exit_code: 0 }).json, undefined);
  const blocks = toolOutputView([
    { type: "content", content: { type: "text", text: "line a" } },
    { type: "diff", path: "/r/b.ts", oldText: "x", newText: "y" },
  ]);
  assert.equal(blocks.text, "line a");
  assert.deepEqual(blocks.diffs, [{ path: "/r/b.ts", oldText: "x", newText: "y" }]);
  const structured = toolOutputView([{ tool_name: "t", type: "tool_reference" }]);
  assert.equal(structured.text, null);
  assert.ok(Array.isArray(structured.json));
  assert.deepEqual(toolOutputView({}), { text: null, exitCode: null, diffs: [], json: undefined });
  assert.equal(toolOutputView({ stdout: "o", stderr: "e" }).text, "o\n[stderr]\ne");
});

test("truncateLines caps lines and characters", () => {
  const t = truncateLines("a\nb\nc\n", 2);
  assert.deepEqual(t, { shown: "a\nb", totalLines: 3, truncated: true });
  assert.equal(truncateLines("a\r\nb", 5).truncated, false);
  const long = truncateLines("x".repeat(500), 10, 100);
  assert.equal(long.shown.length, 100);
  assert.equal(long.truncated, true);
});

test("effectiveToolStatus treats completed calls with non-zero exit codes or isError as failed", () => {
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { exit_code: 128, output: "fatal" } }),
    "failed"
  );
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { exitCode: 1 } }),
    "failed"
  );
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { ExitCode: 2 } }),
    "failed"
  );
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { isError: true } }),
    "failed"
  );
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { is_error: true } }),
    "failed"
  );

  assert.equal(
    effectiveToolStatus({ status: "completed", output: { exit_code: 0, output: "ok" } }),
    "completed"
  );
  assert.equal(
    effectiveToolStatus({ status: "completed", output: { isError: false } }),
    "completed"
  );
  assert.equal(effectiveToolStatus({ status: "completed", output: "ok" }), "completed");
  assert.equal(effectiveToolStatus({ status: "completed", output: null }), "completed");

  assert.equal(
    effectiveToolStatus({ status: "in_progress", output: { exit_code: 1 } }),
    "in_progress"
  );
  assert.equal(
    effectiveToolStatus({ status: "pending", output: { exit_code: 128 } }),
    "pending"
  );
  assert.equal(
    effectiveToolStatus({ status: "cancelled", output: { exit_code: 1 } }),
    "cancelled"
  );
  assert.equal(
    effectiveToolStatus({ status: "denied", output: { exit_code: 1 } }),
    "denied"
  );
  assert.equal(toolExitCode({ exit_code: 128 }), 128);
  assert.equal(toolExitCode(null), null);
});

test("update_steps parses all statuses, provider spellings, stringified arrays, clears, and output fallback", () => {
  assert.equal(normalizeStepStatus("pending"), "pending");
  assert.equal(normalizeStepStatus("IN-PROGRESS"), "in_progress");
  assert.equal(normalizeStepStatus("completed"), "done");
  assert.equal(normalizeStepStatus("canceled"), "skipped");
  assert.equal(normalizeStepStatus("error"), "failed");
  assert.equal(normalizeStepStatus("unknown"), null);

  const agyCall = {
    title: "default_api:update_steps",
    kind: "other",
    input: {
      steps: [
        { title: "Inspect protocol", status: "done" },
        { title: "Update UI", status: "in_progress" },
        { title: "Write tests", status: "pending" },
        { title: "Legacy step", status: "skipped" },
        { title: "Check edge", status: "failed" },
      ],
    },
  };
  assert.equal(toolDisplayTitle(agyCall), "Update steps");
  assert.equal(toolDisplayTitle({ title: "Bash" }), "Bash");

  const view = toolInputView(agyCall);
  assert.equal(view.kind, "steps");
  if (view.kind === "steps") {
    assert.equal(view.steps.length, 5);
    assert.deepEqual(view.summary, {
      total: 5,
      done: 1,
      inProgress: 1,
      pending: 1,
      skipped: 1,
      failed: 1,
      active: [{ title: "Update UI", status: "in_progress" }],
      allComplete: false,
    });
  }
  assert.equal(toolPreview(agyCall), "1/5 done · Update UI");

  // PascalCase + completed -> done + JSON-stringified steps
  const pascal = {
    title: "update_steps",
    input: {
      Steps: JSON.stringify([
        { Title: "One", Status: "completed" },
        { Title: "Two", Status: "IN PROGRESS" },
      ]),
    },
  };
  assert.deepEqual(extractSteps(pascal), [
    { title: "One", status: "done" },
    { title: "Two", status: "in_progress" },
  ]);

  // Explicit empty steps clear on update_steps
  const cleared = { title: "update_steps", input: { steps: [] } };
  const clearedView = toolInputView(cleared);
  assert.equal(clearedView.kind, "steps");
  if (clearedView.kind === "steps") {
    assert.equal(clearedView.steps.length, 0);
    assert.equal(clearedView.summary.allComplete, false);
  }
  assert.equal(toolPreview(cleared), "Cleared");

  // Fallback to output when input is absent on update_steps
  const fromOutput = {
    title: "update_steps",
    input: null,
    output: { steps: [{ title: "Recover", status: "done" }] },
  };
  assert.deepEqual(extractSteps(fromOutput), [{ title: "Recover", status: "done" }]);
});

test("formatStepsPreview covers multi-active, failed, complete, skipped, and pending states", () => {
  const multi = [
    { title: "A", status: "done" as const },
    { title: "B", status: "in_progress" as const },
    { title: "C", status: "in_progress" as const },
  ];
  assert.equal(
    formatStepsPreview(summarizeSteps(multi), multi),
    "1/3 done · B (+1 active)"
  );

  const failed = [
    { title: "A", status: "done" as const },
    { title: "B", status: "failed" as const },
    { title: "C", status: "pending" as const },
  ];
  assert.equal(
    formatStepsPreview(summarizeSteps(failed), failed),
    "1/3 done · 1 failed · B"
  );

  const doneAll = [
    { title: "A", status: "done" as const },
    { title: "B", status: "done" as const },
  ];
  assert.equal(formatStepsPreview(summarizeSteps(doneAll), doneAll), "2/2 done");

  const doneSkipped = [
    { title: "A", status: "done" as const },
    { title: "B", status: "skipped" as const },
  ];
  assert.equal(
    formatStepsPreview(summarizeSteps(doneSkipped), doneSkipped),
    "1/2 done · 1 skipped"
  );

  const pendingOnly = [
    { title: "A", status: "done" as const },
    { title: "Next up", status: "pending" as const },
  ];
  assert.equal(
    formatStepsPreview(summarizeSteps(pendingOnly), pendingOnly),
    "1/2 done · Next: Next up"
  );
});

test("TodoWrite and update_plan are title-gated and non-step payloads stay fields", () => {
  const todo = {
    title: "TodoWrite",
    input: { todos: [{ content: "Check logs", status: "in_progress" }] },
  };
  assert.equal(toolInputView(todo).kind, "steps");

  const plan = {
    title: "update_plan",
    input: { plan: [{ step: "Verify fix", status: "pending" }] },
  };
  assert.equal(toolInputView(plan).kind, "steps");

  // Non-matching titles or invalid element shapes must not become steps
  const stringSteps = { title: "manage_task", input: { steps: ["a", "b"] } };
  assert.equal(toolInputView(stringSteps).kind, "fields");

  const arbitraryPlan = {
    title: "explain_plan",
    input: { plan: [{ step: "Scan", status: "pending" }] },
  };
  assert.equal(toolInputView(arbitraryPlan).kind, "fields");

  const nonStepsEmpty = { title: "custom_tool", input: { steps: [] } };
  assert.equal(toolInputView(nonStepsEmpty).kind, "fields");
});
