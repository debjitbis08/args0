import test from "node:test";
import assert from "node:assert/strict";
import type { PushResult, RepoStatusInfo } from "../src/types";
import { describeRepoPush, formatPushNotice } from "../src/utils/repoPush";

function baseRepo(overrides: Partial<RepoStatusInfo> = {}): RepoStatusInfo {
  return {
    is_git: true,
    branch: "main",
    head: "0123456789abcdef0123456789abcdef01234567",
    head_short: "01234567",
    is_detached: false,
    is_clean: true,
    dirty_files: 0,
    has_origin: true,
    has_main_branch: true,
    origin_main_ahead: 0,
    origin_main_behind: 0,
    ...overrides,
  };
}

test("describeRepoPush hides bar when status is null or non-git", () => {
  assert.equal(describeRepoPush(null).visible, false);
  const nonGit = describeRepoPush(baseRepo({ is_git: false }));
  assert.equal(nonGit.visible, false);
  assert.equal(nonGit.canPush, false);
});

test("describeRepoPush disables push without origin or local main", () => {
  const noOrigin = describeRepoPush(baseRepo({ has_origin: false }));
  assert.equal(noOrigin.visible, true);
  assert.equal(noOrigin.canPush, false);
  assert.equal(noOrigin.badgeText, "no origin remote");
  assert.equal(noOrigin.badgeTone, "muted");
  assert.ok(noOrigin.disabledReason);

  const noMain = describeRepoPush(baseRepo({ has_main_branch: false }));
  assert.equal(noMain.visible, true);
  assert.equal(noMain.canPush, false);
  assert.equal(noMain.badgeText, "no local main");
  assert.equal(noMain.badgeTone, "muted");
  assert.ok(noMain.disabledReason);
});

test("describeRepoPush reports untracked, up to date, ahead, behind, and diverged", () => {
  const untracked = describeRepoPush(
    baseRepo({ origin_main_ahead: null, origin_main_behind: null })
  );
  assert.equal(untracked.canPush, true);
  assert.equal(untracked.badgeText, "not tracked yet");
  assert.equal(untracked.badgeTone, "muted");
  assert.equal(untracked.disabledReason, null);

  const upToDate = describeRepoPush(
    baseRepo({ origin_main_ahead: 0, origin_main_behind: 0 })
  );
  assert.equal(upToDate.canPush, true);
  assert.equal(upToDate.hasUnpushed, false);
  assert.equal(upToDate.behind, 0);
  assert.equal(upToDate.badgeText, "up to date");
  assert.equal(upToDate.badgeTone, "muted");

  const ahead = describeRepoPush(
    baseRepo({ origin_main_ahead: 3, origin_main_behind: 0 })
  );
  assert.equal(ahead.hasUnpushed, true);
  assert.equal(ahead.behind, 0);
  assert.equal(ahead.badgeText, "+3 to push");
  assert.equal(ahead.badgeTone, "ok-pill");

  const behind = describeRepoPush(
    baseRepo({ origin_main_ahead: 0, origin_main_behind: 2 })
  );
  assert.equal(behind.hasUnpushed, false);
  assert.equal(behind.behind, 2);
  assert.equal(behind.badgeText, "↓2 behind");
  assert.equal(behind.badgeTone, "warning");

  const diverged = describeRepoPush(
    baseRepo({ origin_main_ahead: 1, origin_main_behind: 4 })
  );
  assert.equal(diverged.hasUnpushed, true);
  assert.equal(diverged.behind, 4);
  assert.equal(diverged.badgeText, "+1 ahead · ↓4 behind");
  assert.equal(diverged.badgeTone, "warning");
});

test("formatPushNotice formats pushed and up-to-date results", () => {
  const pushed: PushResult = {
    remote: "origin",
    branch: "main",
    commit_sha: "abcdef0123456789abcdef0123456789abcdef01",
    commit_short: "abcdef01",
    up_to_date: false,
    summary: "1234567..abcdef0 main -> main",
  };
  assert.equal(formatPushNotice(pushed), "Pushed main to origin/main (abcdef01)");
  assert.equal(
    formatPushNotice({ ...pushed, up_to_date: true }),
    "origin/main is already up to date (abcdef01)"
  );
});
