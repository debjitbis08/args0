import type { ActiveRunView } from "../types";

type RoleToken = {
  role: string;
  endedWithColon: boolean;
};

const trimTokenPunctuation = (token: string) =>
  token.replace(/^[,.;()?!`'"]+|[,.;()?!`'"]+$/g, "");

/** Parses the same leading @Role prefix that dispatch uses, including route selectors. */
const parseRoleToken = (token: string): RoleToken | null => {
  const outer = trimTokenPunctuation(token);
  const endedWithColon = outer.endsWith(":");
  const body = trimTokenPunctuation(
    endedWithColon ? outer.slice(0, -1) : outer
  );
  if (!body.startsWith("@")) return null;

  const rest = body.slice(1);
  let role = rest;
  const openBinding = rest.indexOf("[");
  const tierSeparator = rest.indexOf(":");
  if (openBinding >= 0) {
    if (!rest.endsWith("]")) return null;
    role = rest.slice(0, openBinding);
  } else if (tierSeparator >= 0) {
    role = rest.slice(0, tierSeparator);
    const tier = rest.slice(tierSeparator + 1).toLowerCase();
    if (!["light", "standard", "heavy"].includes(tier)) return null;
  }
  if (!/^[A-Za-z0-9_-]+$/.test(role)) return null;
  return { role, endedWithColon };
};

/** Role recipients of a draft, falling back to the configured default role. */
export function leadingRoleTargets(content: string, defaultRole: string): string[] {
  const firstLine = content.trimStart().split(/\r?\n/, 1)[0] ?? "";
  const tokens = firstLine.split(/\s+/).filter(Boolean);
  const roles: string[] = [];
  const addRole = (role: string) => {
    if (!roles.some((existing) => existing.toLowerCase() === role.toLowerCase())) {
      roles.push(role);
    }
  };

  for (let i = 0; i < tokens.length; ) {
    const parsed = parseRoleToken(tokens[i]);
    if (parsed) {
      addRole(parsed.role);
      i += 1;
      if (parsed.endedWithColon) break;
      continue;
    }
    if (
      roles.length > 0 &&
      /^(?:and|&|,)$/i.test(tokens[i]) &&
      tokens[i + 1] &&
      parseRoleToken(tokens[i + 1])
    ) {
      i += 1;
      continue;
    }
    break;
  }

  const fallback = defaultRole.trim().replace(/^@+/, "");
  if (roles.length === 0 && fallback) roles.push(fallback);
  return roles;
}

/** Foreground runs block every draft; delegated children block only their own role. */
export function runBlocksDraft(
  run: Pick<ActiveRunView, "role" | "delegation_depth">,
  targets: string[]
): boolean {
  if (!run.delegation_depth) return true;
  return targets.some(
    (target) => target.toLowerCase() === run.role.toLowerCase()
  );
}

/**
 * Ensures a dispatched message is routed to `selectedRole` when the draft does not
 * already begin with an explicit leading `@Role` mention. Leaves unadorned messages
 * targeting `defaultRole` untouched so backend default routing stays clean.
 */
export function applyComposerRole(
  content: string,
  selectedRole: string,
  defaultRole: string
): string {
  const trimmed = content.trim();
  if (!trimmed) return "";
  if (leadingRoleTargets(trimmed, "").length > 0) return trimmed;
  const target = selectedRole.trim().replace(/^@+/, "");
  const fallback = defaultRole.trim().replace(/^@+/, "");
  if (target && target.toLowerCase() !== fallback.toLowerCase()) {
    return `@${target} ${trimmed}`;
  }
  return trimmed;
}

/**
 * Strips a single plain leading `@Role` prefix (e.g. `@Coder hello` -> `hello`)
 * when the user switches roles via the composer segmented control. Preserves
 * multi-role prefixes and explicit tier/binding selectors (`@Coder:light`, `@Coder[opus]`).
 */
export function stripSingleLeadingRole(content: string): string {
  const match = content.match(/^\s*@([A-Za-z0-9_-]+)(?::)?(?:\s+|$)/);
  if (!match) return content;
  const rest = content.slice(match[0].length);
  // Don't strip if the remainder starts with another role mention (`@A @B` or `@A and @B`).
  if (/^(?:(?:and|&|,)\s+)?@[A-Za-z0-9_-]+/i.test(rest)) return content;
  return rest;
}
