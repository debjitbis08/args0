import type { ChecksReadiness } from "../types";
import { readinessNeedsConfirm } from "./checksReadiness";

/** Identifies one merge verification: the worktree it targets and the gate generation. */
export interface MergeTicket {
  slug: string;
  gen: number;
}

/**
 * Guards asynchronous pre-merge verification against selection changes: any worktree
 * switch or status reload calls `invalidate()`, and a verification result is only applied
 * if its ticket is still current for the same selected worktree.
 */
export class MergeVerificationGate {
  private gen = 0;

  invalidate(): void {
    this.gen += 1;
  }

  begin(slug: string): MergeTicket {
    return { slug, gen: this.gen };
  }

  isCurrent(ticket: MergeTicket, currentSlug: string | null | undefined): boolean {
    return ticket.gen === this.gen && currentSlug === ticket.slug;
  }
}

export type MergeDecision =
  | { action: "stale" }
  | { action: "confirm"; readiness: ChecksReadiness }
  | { action: "merge"; readiness: ChecksReadiness };

/**
 * Verifies readiness for `slug` and decides what to do once the (possibly slow) answer
 * arrives: `stale` if the selection changed meanwhile, `confirm` if checks aren't verified
 * as passing (fails closed), otherwise `merge` — always for the verified `slug` only.
 */
export async function verifyMergeTarget(
  gate: MergeVerificationGate,
  slug: string,
  currentSlug: () => string | null | undefined,
  verify: (slug: string) => Promise<ChecksReadiness>
): Promise<MergeDecision> {
  const ticket = gate.begin(slug);
  if (!gate.isCurrent(ticket, currentSlug())) return { action: "stale" };
  const readiness = await verify(slug);
  if (!gate.isCurrent(ticket, currentSlug())) return { action: "stale" };
  return readinessNeedsConfirm(readiness)
    ? { action: "confirm", readiness }
    : { action: "merge", readiness };
}
