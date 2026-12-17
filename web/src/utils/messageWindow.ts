export const INITIAL_MESSAGE_RENDER_LIMIT = 50;
export const MESSAGE_RENDER_BATCH_SIZE = 50;

export interface MessageRenderWindow<T> {
  items: T[];
  hiddenCount: number;
}

/**
 * Bounds the number of message cards mounted in the stream while retaining chronological
 * order. Older messages remain in state and can be revealed by increasing the limit.
 */
export function messageRenderWindow<T extends { id: number }>(
  messages: readonly T[],
  limit: number,
  actionableIds?: ReadonlySet<number>
): MessageRenderWindow<T> {
  const safeLimit = Number.isFinite(limit) ? Math.max(0, Math.floor(limit)) : 0;
  const boundedStart = Math.max(0, messages.length - safeLimit);
  const oldestActionableIndex = actionableIds?.size
    ? messages.findIndex((message) => actionableIds.has(message.id))
    : -1;
  const start = oldestActionableIndex >= 0
    ? Math.min(boundedStart, oldestActionableIndex)
    : boundedStart;
  return {
    items: messages.slice(start),
    hiddenCount: start,
  };
}

export function increaseMessageRenderLimit(
  currentLimit: number,
  messageCount: number
): number {
  return Math.min(
    messageCount,
    Math.max(0, currentLimit) + MESSAGE_RENDER_BATCH_SIZE
  );
}
