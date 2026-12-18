export const DEFAULT_ESTIMATED_ITEM_HEIGHT = 180;
export const VIRTUAL_ITEM_GAP = 10;
export const VIRTUAL_OVERSCAN_PX = 500;
export const VIRTUAL_MIN_OVERSCAN_COUNT = 2;
export const BOTTOM_PIN_THRESHOLD_PX = 48;
export const HEIGHT_CHANGE_EPSILON_PX = 0.5;

export interface VirtualStreamCache {
  scrollTop: number;
  measuredHeights: Map<number, number>;
  measuredWidth: number;
}

export function createVirtualStreamCache(): VirtualStreamCache {
  return {
    scrollTop: 0,
    measuredHeights: new Map<number, number>(),
    measuredWidth: 0,
  };
}

export function resetVirtualStreamCache(cache: VirtualStreamCache): void {
  cache.scrollTop = 0;
  cache.measuredHeights.clear();
  cache.measuredWidth = 0;
}

export interface VirtualLayout {
  count: number;
  offsets: Float64Array;
  heights: Float64Array;
  totalHeight: number;
  indexById: Map<number, number>;
}

export interface VirtualRange {
  startIndex: number;
  endIndex: number;
}

export interface HeightMeasurement {
  id: number;
  height: number;
}

export interface BuildVirtualLayoutOptions<T> {
  gap?: number;
  estimateHeight?: (item: T) => number;
}

export function estimateMessageHeight(message: {
  content?: string;
  verdict?: unknown;
  meta?: Record<string, unknown>;
}): number {
  const content = typeof message.content === "string" ? message.content : "";
  let newlineCount = 0;
  for (let i = 0; i < content.length; i++) {
    if (content.charCodeAt(i) === 10) newlineCount++;
  }
  const wrappedLines = Math.ceil(content.length / 80);
  const estimatedLines = Math.min(
    26,
    Math.max(1, Math.round(newlineCount * 0.6 + wrappedLines))
  );

  let estimate = 88 + estimatedLines * 19;
  if (message.verdict) {
    estimate += 120;
  }
  if (
    Array.isArray(message.meta?.tool_calls) &&
    message.meta.tool_calls.length > 0
  ) {
    estimate += 42;
  }
  return Math.min(640, Math.max(96, estimate));
}

/**
 * Computes prefix-sum offsets and heights for all items in a single O(N) pass.
 * Gaps are placed strictly between adjacent items so totalHeight does not include
 * trailing spacing after the last card.
 */
export function buildVirtualLayout<T extends { id: number }>(
  items: readonly T[],
  measuredHeights: ReadonlyMap<number, number>,
  options?: BuildVirtualLayoutOptions<T>
): VirtualLayout {
  const count = items.length;
  const offsets = new Float64Array(count + 1);
  const heights = new Float64Array(count);
  const indexById = new Map<number, number>();
  const rawGap = options?.gap ?? VIRTUAL_ITEM_GAP;
  const gap = Number.isFinite(rawGap) ? Math.max(0, rawGap) : VIRTUAL_ITEM_GAP;

  let y = 0;
  for (let i = 0; i < count; i++) {
    const item = items[i];
    indexById.set(item.id, i);
    offsets[i] = y;

    const measured = measuredHeights.get(item.id);
    const fallback =
      options?.estimateHeight?.(item) ?? DEFAULT_ESTIMATED_ITEM_HEIGHT;
    const rawHeight =
      measured !== undefined && Number.isFinite(measured) && measured > 0
        ? measured
        : fallback;
    const height = Math.max(
      1,
      Number.isFinite(rawHeight) ? rawHeight : DEFAULT_ESTIMATED_ITEM_HEIGHT
    );
    heights[i] = height;
    y += height + (i < count - 1 ? gap : 0);
  }
  offsets[count] = y;

  return {
    count,
    offsets,
    heights,
    totalHeight: y,
    indexById,
  };
}

/**
 * Binary-searches for the smallest item index whose bottom extends below `viewportTop`.
 */
export function findFirstVisibleIndex(
  layout: VirtualLayout,
  viewportTop: number
): number {
  const { count, offsets, heights, totalHeight } = layout;
  if (count === 0) return 0;
  if (viewportTop <= 0) return 0;
  if (viewportTop >= totalHeight) return count;

  let lo = 0;
  let hi = count;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid] + heights[mid] > viewportTop) {
      hi = mid;
    } else {
      lo = mid + 1;
    }
  }
  return lo;
}

/**
 * Binary-searches for the largest item index whose top starts before `viewportBottom`.
 */
export function findLastVisibleIndex(
  layout: VirtualLayout,
  viewportBottom: number
): number {
  const { count, offsets } = layout;
  if (count === 0 || viewportBottom <= 0) return -1;

  let lo = 0;
  let hi = count - 1;
  let ans = -1;
  while (lo <= hi) {
    const mid = (lo + hi) >>> 1;
    if (offsets[mid] < viewportBottom) {
      ans = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  return ans;
}

export function computeVirtualRange(
  layout: VirtualLayout,
  params: {
    viewportTop: number;
    viewportHeight: number;
    pinnedToBottom?: boolean;
    tailHeight?: number;
    overscanPx?: number;
    minOverscanCount?: number;
  }
): VirtualRange {
  if (layout.count === 0) {
    return { startIndex: 0, endIndex: -1 };
  }

  const safeViewportHeight = Math.max(
    1,
    Number.isFinite(params.viewportHeight) ? params.viewportHeight : 800
  );
  const safeTailHeight = Math.max(
    0,
    Number.isFinite(params.tailHeight ?? 0) ? (params.tailHeight ?? 0) : 0
  );
  const overscanPx = Math.max(
    0,
    Number.isFinite(params.overscanPx ?? VIRTUAL_OVERSCAN_PX)
      ? (params.overscanPx ?? VIRTUAL_OVERSCAN_PX)
      : VIRTUAL_OVERSCAN_PX
  );
  const minOverscanCount = Math.max(
    0,
    Math.floor(
      Number.isFinite(params.minOverscanCount ?? VIRTUAL_MIN_OVERSCAN_COUNT)
        ? (params.minOverscanCount ?? VIRTUAL_MIN_OVERSCAN_COUNT)
        : VIRTUAL_MIN_OVERSCAN_COUNT
    )
  );

  const effectiveViewportTop = params.pinnedToBottom
    ? Math.max(0, layout.totalHeight + safeTailHeight - safeViewportHeight)
    : Math.max(0, Number.isFinite(params.viewportTop) ? params.viewportTop : 0);
  const effectiveViewportBottom = effectiveViewportTop + safeViewportHeight;

  const rangeTop = Math.max(0, effectiveViewportTop - overscanPx);
  const rangeBottom = effectiveViewportBottom + overscanPx;

  let lo = 0;
  let hi = layout.count;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (layout.offsets[mid] + layout.heights[mid] >= rangeTop) {
      hi = mid;
    } else {
      lo = mid + 1;
    }
  }
  const startByPx = lo;

  let endLo = 0;
  let endHi = layout.count - 1;
  let endByPx = -1;
  while (endLo <= endHi) {
    const mid = (endLo + endHi) >>> 1;
    if (layout.offsets[mid] <= rangeBottom) {
      endByPx = mid;
      endLo = mid + 1;
    } else {
      endHi = mid - 1;
    }
  }

  const firstVisible = findFirstVisibleIndex(layout, effectiveViewportTop);
  const lastVisible = findLastVisibleIndex(layout, effectiveViewportBottom);

  if (params.pinnedToBottom) {
    const endIndex = layout.count - 1;
    const anchor = firstVisible < layout.count ? firstVisible : layout.count - 1;
    const startIndex = Math.max(
      0,
      Math.min(startByPx, anchor - minOverscanCount)
    );
    return { startIndex, endIndex };
  }

  if (startByPx > endByPx) {
    return { startIndex: 0, endIndex: -1 };
  }

  const clampedFirst = Math.min(layout.count - 1, Math.max(0, firstVisible));
  const clampedLast = Math.min(layout.count - 1, Math.max(0, lastVisible));
  const startIndex = Math.max(
    0,
    Math.min(startByPx, clampedFirst - minOverscanCount)
  );
  const endIndex = Math.min(
    layout.count - 1,
    Math.max(endByPx, clampedLast + minOverscanCount)
  );
  return { startIndex, endIndex };
}

/**
 * Selects the virtual range union any pinned IDs (e.g. unanswered interactive cards)
 * in ascending chronological order while preserving the exact item object references
 * required by SolidJS `<For>` keying.
 */
export function selectMountedItems<T extends { id: number }>(
  items: readonly T[],
  range: VirtualRange,
  pinnedIds?: ReadonlySet<number>
): T[] {
  const hasRange =
    range.endIndex >= range.startIndex && range.startIndex < items.length;
  const start = hasRange ? Math.max(0, range.startIndex) : 0;
  const end = hasRange ? Math.min(items.length - 1, range.endIndex) : -1;

  if (!pinnedIds || pinnedIds.size === 0) {
    return hasRange ? items.slice(start, end + 1) : [];
  }

  const mounted: T[] = [];
  for (let i = 0; i < items.length; i++) {
    if ((hasRange && i >= start && i <= end) || pinnedIds.has(items[i].id)) {
      mounted.push(items[i]);
    }
  }
  return mounted;
}

export interface ScrollAdjustmentResult {
  changed: boolean;
  filteredUpdates: HeightMeasurement[];
  pinToBottom: boolean;
  scrollDelta: number;
}

/**
 * Computes how scrollTop should compensate when newly observed card heights differ from
 * their previous estimates/measurements, preventing visual jumps when scrolling up while
 * leaving downward scrolling monotonic.
 */
export function computeScrollAdjustment(params: {
  layout: VirtualLayout;
  measuredIds: ReadonlyMap<number, number> | ReadonlySet<number>;
  updates: ReadonlyArray<HeightMeasurement>;
  scrollTop: number;
  listOffsetTop: number;
  pinnedToBottom: boolean;
}): ScrollAdjustmentResult {
  const { layout, measuredIds, updates, scrollTop, listOffsetTop, pinnedToBottom } =
    params;

  const deduped = new Map<number, number>();
  for (const update of updates) {
    if (!Number.isFinite(update.height) || update.height <= 0) continue;
    const idx = layout.indexById.get(update.id);
    if (idx === undefined) continue;
    deduped.set(update.id, update.height);
  }

  const filteredUpdates: HeightMeasurement[] = [];
  for (const [id, height] of deduped) {
    const idx = layout.indexById.get(id)!;
    if (Math.abs(height - layout.heights[idx]) >= HEIGHT_CHANGE_EPSILON_PX) {
      filteredUpdates.push({ id, height });
    }
  }

  if (filteredUpdates.length === 0) {
    return {
      changed: false,
      filteredUpdates: [],
      pinToBottom: false,
      scrollDelta: 0,
    };
  }

  if (pinnedToBottom) {
    return {
      changed: true,
      filteredUpdates,
      pinToBottom: true,
      scrollDelta: 0,
    };
  }

  if (scrollTop <= 0) {
    return {
      changed: true,
      filteredUpdates,
      pinToBottom: false,
      scrollDelta: 0,
    };
  }

  const viewportTop = scrollTop - listOffsetTop;
  let scrollDelta = 0;

  for (const { id, height } of filteredUpdates) {
    const idx = layout.indexById.get(id)!;
    const oldTop = layout.offsets[idx];
    const oldHeight = layout.heights[idx];
    const oldBottom = oldTop + oldHeight;
    const delta = height - oldHeight;
    const wasMeasured = measuredIds.has(id);

    if (oldBottom <= viewportTop + 0.5) {
      scrollDelta += delta;
    } else if (oldTop < viewportTop && !wasMeasured) {
      // Newly mounted unmeasured item straddling the top edge as the user scrolls up:
      // compensate so already-visible cards below stay anchored in place.
      scrollDelta += delta;
    }
  }

  return {
    changed: true,
    filteredUpdates,
    pinToBottom: false,
    scrollDelta,
  };
}

export interface ScrollClassification {
  action: "ignore_programmatic" | "repin_bottom" | "update_state";
  nextPinnedToBottom: boolean;
  clearUnread: boolean;
  clearProgrammaticTarget: boolean;
}

export function classifyScrollEvent(params: {
  scrollTop: number;
  scrollHeight: number;
  clientHeight: number;
  pinnedToBottom: boolean;
  lastObservedScrollTop: number;
  lastObservedScrollHeight: number;
  programmaticScrollTarget: number | null;
  now: number;
  programmaticScrollUntil: number;
  bottomThresholdPx?: number;
}): ScrollClassification {
  const {
    scrollTop,
    scrollHeight,
    clientHeight,
    pinnedToBottom,
    lastObservedScrollTop,
    lastObservedScrollHeight,
    programmaticScrollTarget,
    now,
    programmaticScrollUntil,
  } = params;
  const bottomThresholdPx =
    params.bottomThresholdPx ?? BOTTOM_PIN_THRESHOLD_PX;
  const maxTop = Math.max(0, scrollHeight - clientHeight);
  const nearBottom = maxTop - scrollTop <= bottomThresholdPx;
  const movedUp = scrollTop < lastObservedScrollTop - 1;
  const grewHeight = scrollHeight > lastObservedScrollHeight + 1;

  if (
    programmaticScrollTarget !== null &&
    now <= programmaticScrollUntil &&
    Math.abs(scrollTop - programmaticScrollTarget) <= 2
  ) {
    return {
      action: "ignore_programmatic",
      nextPinnedToBottom: pinnedToBottom,
      clearUnread: pinnedToBottom,
      clearProgrammaticTarget: true,
    };
  }

  if (maxTop <= 4) {
    return {
      action: "update_state",
      nextPinnedToBottom: true,
      clearUnread: true,
      clearProgrammaticTarget: false,
    };
  }

  // Keep pinned when browser clamping lowers scrollTop after height shrinks or macOS
  // elastic overscroll settles back onto maxTop.
  if (
    pinnedToBottom &&
    maxTop - scrollTop <= 2 &&
    (scrollHeight < lastObservedScrollHeight - 1 ||
      lastObservedScrollTop > maxTop)
  ) {
    return {
      action: "update_state",
      nextPinnedToBottom: true,
      clearUnread: true,
      clearProgrammaticTarget: false,
    };
  }

  if (pinnedToBottom && !movedUp && grewHeight) {
    return {
      action: "repin_bottom",
      nextPinnedToBottom: true,
      clearUnread: true,
      clearProgrammaticTarget: false,
    };
  }

  if (nearBottom && !movedUp) {
    return {
      action: "update_state",
      nextPinnedToBottom: true,
      clearUnread: true,
      clearProgrammaticTarget: true,
    };
  }

  if (movedUp || (!nearBottom && now > programmaticScrollUntil)) {
    return {
      action: "update_state",
      nextPinnedToBottom: false,
      clearUnread: false,
      clearProgrammaticTarget: true,
    };
  }

  return {
    action: "update_state",
    nextPinnedToBottom: pinnedToBottom,
    clearUnread: false,
    clearProgrammaticTarget: false,
  };
}
