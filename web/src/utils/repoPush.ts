import type { PushResult, RepoStatusInfo } from "../types";

export type RepoPushBadgeTone = "muted" | "ok-pill" | "warning";

export interface RepoPushDescription {
  visible: boolean;
  canPush: boolean;
  hasUnpushed: boolean;
  behind: number;
  badgeText: string;
  badgeTone: RepoPushBadgeTone;
  disabledReason: string | null;
}

export function describeRepoPush(
  status: RepoStatusInfo | null
): RepoPushDescription {
  if (!status || !status.is_git) {
    return {
      visible: false,
      canPush: false,
      hasUnpushed: false,
      behind: 0,
      badgeText: "",
      badgeTone: "muted",
      disabledReason: "Repository is not a git repo with commits",
    };
  }
  if (!status.has_origin) {
    return {
      visible: true,
      canPush: false,
      hasUnpushed: false,
      behind: 0,
      badgeText: "no origin remote",
      badgeTone: "muted",
      disabledReason: "No origin remote configured in target repository",
    };
  }
  if (!status.has_main_branch) {
    return {
      visible: true,
      canPush: false,
      hasUnpushed: false,
      behind: 0,
      badgeText: "no local main",
      badgeTone: "muted",
      disabledReason: "Local branch main does not exist in target repository",
    };
  }

  const ahead = status.origin_main_ahead;
  const behind = status.origin_main_behind;
  if (ahead == null || behind == null) {
    return {
      visible: true,
      canPush: true,
      hasUnpushed: false,
      behind: 0,
      badgeText: "not tracked yet",
      badgeTone: "muted",
      disabledReason: null,
    };
  }
  if (ahead > 0 && behind > 0) {
    return {
      visible: true,
      canPush: true,
      hasUnpushed: true,
      behind,
      badgeText: `+${ahead} ahead · ↓${behind} behind`,
      badgeTone: "warning",
      disabledReason: null,
    };
  }
  if (behind > 0) {
    return {
      visible: true,
      canPush: true,
      hasUnpushed: false,
      behind,
      badgeText: `↓${behind} behind`,
      badgeTone: "warning",
      disabledReason: null,
    };
  }
  if (ahead > 0) {
    return {
      visible: true,
      canPush: true,
      hasUnpushed: true,
      behind: 0,
      badgeText: `+${ahead} to push`,
      badgeTone: "ok-pill",
      disabledReason: null,
    };
  }
  return {
    visible: true,
    canPush: true,
    hasUnpushed: false,
    behind: 0,
    badgeText: "up to date",
    badgeTone: "muted",
    disabledReason: null,
  };
}

export function formatPushNotice(result: PushResult): string {
  return result.up_to_date
    ? `origin/main is already up to date (${result.commit_short})`
    : `Pushed main to origin/main (${result.commit_short})`;
}
