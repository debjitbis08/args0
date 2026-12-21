import type { Message } from "../types";

export function isMessagePinned(msg: Pick<Message, "meta">): boolean {
  return typeof msg.meta?.pinned_at === "number" && Number.isFinite(msg.meta.pinned_at);
}

export function pinnedAtTimestamp(msg: Pick<Message, "meta">): number {
  const val = msg.meta?.pinned_at;
  return typeof val === "number" && Number.isFinite(val) ? val : 0;
}

export function sortPinnedMessages(msgs: readonly Message[]): Message[] {
  return msgs
    .filter((m) => isMessagePinned(m))
    .sort((a, b) => pinnedAtTimestamp(b) - pinnedAtTimestamp(a) || b.id - a.id);
}

export function withMessagePinned(
  msg: Message,
  pinned: boolean,
  nowMs = Date.now()
): Message {
  const nextMeta: Record<string, unknown> = { ...(msg.meta ?? {}) };
  if (pinned) {
    if (!isMessagePinned(msg)) {
      nextMeta.pinned_at = nowMs;
    }
  } else {
    delete nextMeta.pinned_at;
  }
  return { ...msg, meta: nextMeta };
}

export function applyPinnedMessageUpdate(
  current: readonly Message[],
  updated: Message,
  conversationId: string
): Message[] {
  if (updated.conversation_id !== conversationId) {
    return current.some((m) => m.id === updated.id)
      ? current.filter((m) => m.id !== updated.id)
      : [...current];
  }
  const without = current.filter((m) => m.id !== updated.id);
  if (!isMessagePinned(updated)) {
    return without;
  }
  return sortPinnedMessages([...without, updated]);
}
