import assert from "node:assert/strict";
import test from "node:test";
import {
  leadingRoleTargets,
  runBlocksDraft,
} from "../src/utils/threadQueue.ts";

test("leadingRoleTargets follows dispatch prefixes and the default role", () => {
  assert.deepEqual(leadingRoleTargets("fix the tests", "Coder"), ["Coder"]);
  assert.deepEqual(leadingRoleTargets("@Reviewer check this", "Coder"), [
    "Reviewer",
  ]);
  assert.deepEqual(
    leadingRoleTargets("@Coder and @Reviewer: verify #12", "Planner"),
    ["Coder", "Reviewer"]
  );
  assert.deepEqual(leadingRoleTargets("@Coder:light fix this", "Planner"), [
    "Coder",
  ]);
  assert.deepEqual(leadingRoleTargets("@Reviewer[opus]: check", "Coder"), [
    "Reviewer",
  ]);
  assert.deepEqual(
    leadingRoleTargets("please ask @Reviewer to check", "Coder"),
    ["Coder"],
    "only the leading role prefix selects a recipient"
  );
});

test("delegated runs block only drafts targeting their role", () => {
  const child = { role: "Reviewer", delegation_depth: 1 };
  assert.equal(runBlocksDraft(child, ["Coder"]), false);
  assert.equal(runBlocksDraft(child, ["Coder", "reviewer"]), true);
  assert.equal(
    runBlocksDraft({ role: "Reviewer", delegation_depth: 0 }, ["Coder"]),
    true
  );
  assert.equal(runBlocksDraft({ role: "Reviewer" }, ["Coder"]), true);
});
