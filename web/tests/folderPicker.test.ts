import { test } from "node:test";
import assert from "node:assert/strict";
import {
  buildBrowseUrl,
  filterBrowseEntries,
  parentDirectory,
  resolveTargetFolder,
  type BrowseDirEntry,
} from "../src/utils/folderPicker.ts";

function makeEntry(overrides: Partial<BrowseDirEntry> & { name: string }): BrowseDirEntry {
  return {
    path: `/workspace/${overrides.name}`,
    is_git_repo: false,
    is_args0_project: false,
    is_loaded: false,
    loaded_project_id: null,
    is_symlink: false,
    ...overrides,
  };
}

test("buildBrowseUrl encodes path and show_hidden cleanly", () => {
  assert.equal(buildBrowseUrl(), "/api/projects/browse");
  assert.equal(buildBrowseUrl("   ", false), "/api/projects/browse");
  assert.equal(
    buildBrowseUrl(null, true),
    "/api/projects/browse?show_hidden=true"
  );
  assert.equal(
    buildBrowseUrl(" /home/alice/my repo ", false),
    "/api/projects/browse?path=%2Fhome%2Falice%2Fmy+repo"
  );
  assert.equal(
    buildBrowseUrl("/home/alice/code", true),
    "/api/projects/browse?path=%2Fhome%2Falice%2Fcode&show_hidden=true"
  );
});

test("parentDirectory resolves Unix and Windows parent paths", () => {
  assert.equal(parentDirectory(undefined), undefined);
  assert.equal(parentDirectory(null), undefined);
  assert.equal(parentDirectory("   "), undefined);

  assert.equal(parentDirectory("/"), undefined);
  assert.equal(parentDirectory("///"), undefined);
  assert.equal(parentDirectory("/home"), "/");
  assert.equal(parentDirectory("/home/"), "/");
  assert.equal(parentDirectory("/home/alice/code"), "/home/alice");
  assert.equal(parentDirectory("/home/alice/code/"), "/home/alice");

  assert.equal(parentDirectory("C:\\"), undefined);
  assert.equal(parentDirectory("C:"), undefined);
  assert.equal(parentDirectory("C:\\repo"), "C:\\");
  assert.equal(parentDirectory("C:\\Users\\alice\\repo\\"), "C:\\Users\\alice");
  assert.equal(parentDirectory("C:/repo/"), "C:/");
  assert.equal(parentDirectory("C:/Users/alice"), "C:/Users");
});

test("filterBrowseEntries performs trimmed case-insensitive substring matching", () => {
  const entries = [
    makeEntry({ name: "args0" }),
    makeEntry({ name: "My-Service" }),
    makeEntry({ name: "docs" }),
  ];

  assert.deepEqual(filterBrowseEntries(entries, ""), entries);
  assert.deepEqual(filterBrowseEntries(entries, "   "), entries);
  assert.deepEqual(
    filterBrowseEntries(entries, "  SERV ").map((e) => e.name),
    ["My-Service"]
  );
  assert.deepEqual(
    filterBrowseEntries(entries, "ARGS").map((e) => e.name),
    ["args0"]
  );
  assert.deepEqual(filterBrowseEntries(entries, "missing"), []);
});

test("resolveTargetFolder prioritizes selected row, then modified draft, then current folder", () => {
  const selected = makeEntry({
    name: "beta",
    path: "/workspace/beta",
    is_loaded: true,
    loaded_project_id: "beta-1234",
  });

  assert.deepEqual(
    resolveTargetFolder({
      currentPath: "/workspace",
      currentLoadedProjectId: null,
      selectedEntry: selected,
      pathDraft: "/other/path",
    }),
    {
      path: "/workspace/beta",
      loadedProjectId: "beta-1234",
      source: "selected",
    }
  );

  assert.deepEqual(
    resolveTargetFolder({
      currentPath: "/workspace",
      currentLoadedProjectId: "ws-id",
      selectedEntry: null,
      pathDraft: "  /custom/project  ",
    }),
    {
      path: "/custom/project",
      loadedProjectId: null,
      source: "draft",
    }
  );

  assert.deepEqual(
    resolveTargetFolder({
      currentPath: "/workspace",
      currentLoadedProjectId: "ws-id",
      selectedEntry: null,
      pathDraft: " /workspace ",
    }),
    {
      path: "/workspace",
      loadedProjectId: "ws-id",
      source: "current",
    }
  );

  assert.deepEqual(
    resolveTargetFolder({
      currentPath: null,
      currentLoadedProjectId: null,
      selectedEntry: null,
      pathDraft: "   ",
    }),
    {
      path: "",
      loadedProjectId: null,
      source: "current",
    }
  );
});
