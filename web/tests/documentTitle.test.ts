import { test } from "node:test";
import assert from "node:assert/strict";
import { formatDocumentTitle } from "../src/utils/documentTitle.ts";

test("shows project name and active thread title on the stream tab", () => {
  assert.equal(
    formatDocumentTitle({
      project: "args0",
      tab: "stream",
      threadTitle: "Thread bug fixes",
    }),
    "args0 — Thread bug fixes"
  );
});

test("falls back to Stream when thread title is missing or blank", () => {
  assert.equal(
    formatDocumentTitle({
      project: "args0",
      tab: "stream",
      threadTitle: "   ",
    }),
    "args0 — Stream"
  );
  assert.equal(
    formatDocumentTitle({
      project: "args0",
      tab: "stream",
      threadTitle: null,
    }),
    "args0 — Stream"
  );
});

test("shows project name and focused navigation item for non-stream tabs", () => {
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "files",
      threadTitle: "Ignored Thread",
    }),
    "my-repo — Files"
  );
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "review",
      threadTitle: "Ignored Thread",
    }),
    "my-repo — Review"
  );
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "ledger",
    }),
    "my-repo — Ledger"
  );
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "kernel",
    }),
    "my-repo — Kernel"
  );
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "vault",
    }),
    "my-repo — Artifacts & Backups"
  );
  assert.equal(
    formatDocumentTitle({
      project: "my-repo",
      tab: "settings",
    }),
    "my-repo — Settings"
  );
});

test("falls back to default project label when project is empty", () => {
  assert.equal(
    formatDocumentTitle({
      project: "  ",
      tab: "review",
    }),
    "args[0] — Review"
  );
});

test("prefixes the number of waiting threads only when there are any", () => {
  const title = (waiting: number) =>
    formatDocumentTitle({ project: "args0", tab: "review", waiting });
  assert.equal(title(2), "(2) args0 — Review");
  assert.equal(title(0), "args0 — Review");
});
