import test from "node:test";
import assert from "node:assert/strict";
import type { ScratchpadItem } from "../src/types";
import {
  formatScratchpadThreadText,
  pruneSelectedIds,
  sortScratchpadItems,
} from "../src/utils/scratchpad";

function makeItem(
  id: string,
  text: string,
  created_at: number,
  done = false
): ScratchpadItem {
  return { id, text, done, created_at, updated_at: created_at };
}

test("sortScratchpadItems orders newest first regardless of done flag", () => {
  const items = [
    makeItem("a", "older", 100, false),
    makeItem("b", "newest", 300, true),
    makeItem("c", "middle", 200, false),
  ];

  const sorted = sortScratchpadItems(items);
  assert.deepEqual(
    sorted.map((it) => it.id),
    ["b", "c", "a"]
  );
});

test("pruneSelectedIds drops IDs that no longer exist", () => {
  const items = [makeItem("a", "one", 100), makeItem("c", "three", 300)];
  const pruned = pruneSelectedIds(new Set(["a", "b", "c"]), items);
  assert.deepEqual([...pruned], ["a", "c"]);
});

test("formatScratchpadThreadText returns plain trimmed text for a single note", () => {
  const items = [makeItem("a", "  Fix sidebar scroll  ", 100)];
  assert.equal(formatScratchpadThreadText(items), "Fix sidebar scroll");
});

test("formatScratchpadThreadText returns empty string for no notes", () => {
  assert.equal(formatScratchpadThreadText([]), "");
});

test("formatScratchpadThreadText formats multiple notes as a bulleted list", () => {
  const items = [
    makeItem("a", "Fix sidebar scroll", 300),
    makeItem("b", "- Already bulleted", 200),
    makeItem("c", "Multiline note\nsecond line\n\nthird line", 100),
  ];

  assert.equal(
    formatScratchpadThreadText(items),
    [
      "- Fix sidebar scroll",
      "- Already bulleted",
      "- Multiline note",
      "  second line",
      "",
      "  third line",
    ].join("\n")
  );
});
