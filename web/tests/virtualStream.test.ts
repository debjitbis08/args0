import { test } from "node:test";
import assert from "node:assert/strict";
import {
  buildVirtualLayout,
  classifyScrollEvent,
  computeScrollAdjustment,
  computeVirtualRange,
  createVirtualStreamCache,
  estimateMessageHeight,
  findFirstVisibleIndex,
  findLastVisibleIndex,
  resetVirtualStreamCache,
  selectMountedItems,
  VIRTUAL_ITEM_GAP,
} from "../src/utils/virtualStream.ts";

interface SimMessage {
  id: number;
  content: string;
  actualHeight: number;
  verdict?: { ok: boolean };
  meta?: Record<string, unknown>;
}

function makeVariableMessages(count: number): SimMessage[] {
  const heights = [84, 140, 210, 320, 480, 92, 760, 1200, 165, 290];
  return Array.from({ length: count }, (_, i) => {
    const actualHeight = heights[(i * 7 + (i % 5)) % heights.length];
    const lineCount = Math.max(1, Math.floor((actualHeight - 80) / 20));
    const content = Array.from(
      { length: Math.min(30, lineCount) },
      (__, line) => `Message ${i + 1} line ${line + 1}`
    ).join("\n");
    return {
      id: i + 1,
      content,
      actualHeight,
      ...(i % 13 === 0 ? { verdict: { ok: true } } : {}),
      ...(i % 9 === 0 ? { meta: { tool_calls: [{ id: "t1" }] } } : {}),
    };
  });
}

test("estimateMessageHeight is deterministic and bounded in [96, 640]", () => {
  const tiny = estimateMessageHeight({ content: "" });
  const short = estimateMessageHeight({ content: "hello" });
  const rich = estimateMessageHeight({
    content: Array.from({ length: 60 }, (_, i) => `line ${i}`).join("\n"),
    verdict: { verdict: "pass" },
    meta: { tool_calls: [{ tool_call_id: "1" }] },
  });

  assert.ok(tiny >= 96 && tiny <= 640);
  assert.equal(short, estimateMessageHeight({ content: "hello" }));
  assert.ok(rich <= 640 && rich > short);
});

test("buildVirtualLayout handles empty, single, and multi-item gap math", () => {
  const emptyLayout = buildVirtualLayout([], new Map());
  assert.equal(emptyLayout.count, 0);
  assert.equal(emptyLayout.totalHeight, 0);
  assert.deepEqual(Array.from(emptyLayout.offsets), [0]);

  const single = buildVirtualLayout([{ id: 10 }], new Map([[10, 150]]));
  assert.equal(single.count, 1);
  assert.equal(single.totalHeight, 150);
  assert.deepEqual(Array.from(single.offsets), [0, 150]);

  const multi = buildVirtualLayout(
    [{ id: 1 }, { id: 2 }, { id: 3 }],
    new Map([
      [1, 100],
      [2, 200],
      [3, Number.NaN], // ignored -> fallback estimate
    ]),
    { gap: VIRTUAL_ITEM_GAP, estimateHeight: () => 150 }
  );
  assert.deepEqual(Array.from(multi.heights), [100, 200, 150]);
  assert.deepEqual(Array.from(multi.offsets), [0, 110, 320, 470]);
  assert.equal(multi.totalHeight, 470);
  assert.equal(multi.indexById.get(2), 1);
});

test("binary search helpers find exact visible bounds", () => {
  const items = Array.from({ length: 5 }, (_, i) => ({ id: i + 1 }));
  const measured = new Map(items.map((item) => [item.id, 100]));
  // offsets: [0, 110, 220, 330, 440, 540]
  const layout = buildVirtualLayout(items, measured, { gap: 10 });

  assert.equal(findFirstVisibleIndex(layout, 0), 0);
  assert.equal(findFirstVisibleIndex(layout, 99), 0);
  assert.equal(findFirstVisibleIndex(layout, 105), 1); // inside gap after item 0
  assert.equal(findFirstVisibleIndex(layout, 110), 1);
  assert.equal(findFirstVisibleIndex(layout, 540), 5);

  assert.equal(findLastVisibleIndex(layout, 0), -1);
  assert.equal(findLastVisibleIndex(layout, 100), 0);
  assert.equal(findLastVisibleIndex(layout, 110), 0);
  assert.equal(findLastVisibleIndex(layout, 111), 1);
  assert.equal(findLastVisibleIndex(layout, 1000), 4);
});

test("computeVirtualRange bounds mounted slice across empty, short, bottom, middle, and tall-tail states", () => {
  const emptyLayout = buildVirtualLayout([], new Map());
  assert.deepEqual(
    computeVirtualRange(emptyLayout, { viewportTop: 0, viewportHeight: 800 }),
    { startIndex: 0, endIndex: -1 }
  );

  const shortItems = [{ id: 1 }, { id: 2 }, { id: 3 }];
  const shortLayout = buildVirtualLayout(shortItems, new Map(), {
    estimateHeight: () => 120,
  });
  assert.deepEqual(
    computeVirtualRange(shortLayout, {
      viewportTop: 0,
      viewportHeight: 800,
      pinnedToBottom: true,
    }),
    { startIndex: 0, endIndex: 2 }
  );

  const longMessages = makeVariableMessages(200);
  const longLayout = buildVirtualLayout(longMessages, new Map(), {
    estimateHeight: estimateMessageHeight,
  });
  const bottomRange = computeVirtualRange(longLayout, {
    viewportTop: 0,
    viewportHeight: 800,
    pinnedToBottom: true,
  });
  assert.equal(bottomRange.endIndex, 199);
  assert.ok(bottomRange.startIndex > 0);
  assert.ok(bottomRange.endIndex - bottomRange.startIndex + 1 < 20);

  const midRange = computeVirtualRange(longLayout, {
    viewportTop: longLayout.offsets[100],
    viewportHeight: 800,
    pinnedToBottom: false,
  });
  assert.ok(midRange.startIndex <= 100 && midRange.endIndex >= 100);
  assert.ok(midRange.startIndex > 0 && midRange.endIndex < 199);

  // Tall tail while pinned keeps the latest cards mounted above the tail.
  const pinnedTailRange = computeVirtualRange(longLayout, {
    viewportTop: 0,
    viewportHeight: 800,
    pinnedToBottom: true,
    tailHeight: 4000,
  });
  assert.equal(pinnedTailRange.endIndex, 199);
  assert.ok(pinnedTailRange.startIndex >= 195);

  // Unpinned scrolled completely inside a very tall tail mounts zero message cards.
  const unpinnedTailRange = computeVirtualRange(longLayout, {
    viewportTop: longLayout.totalHeight + 1200,
    viewportHeight: 800,
    pinnedToBottom: false,
    tailHeight: 4000,
  });
  assert.deepEqual(unpinnedTailRange, { startIndex: 0, endIndex: -1 });

  // Very tall single card (3000px) still honors minOverscanCount on both sides.
  const tallItems = Array.from({ length: 10 }, (_, i) => ({ id: i + 1 }));
  const tallMeasured = new Map<number, number>([[5, 3000]]);
  const tallLayout = buildVirtualLayout(tallItems, tallMeasured, {
    estimateHeight: () => 200,
  });
  const tallRange = computeVirtualRange(tallLayout, {
    viewportTop: tallLayout.offsets[4] + 1000,
    viewportHeight: 800,
    overscanPx: 0,
    minOverscanCount: 2,
  });
  assert.equal(tallRange.startIndex, 2);
  assert.equal(tallRange.endIndex, 6);
});

test("selectMountedItems preserves chronological order, pinnedIds, and SolidJS reference identity", async () => {
  const messages = Array.from({ length: 20 }, (_, i) => ({ id: i + 1 }));
  const pinned = new Set([2, 10, 19]);
  const selected = selectMountedItems(
    messages,
    { startIndex: 9, endIndex: 12 },
    pinned
  );

  assert.deepEqual(
    selected.map((m) => m.id),
    [2, 10, 11, 12, 13, 19]
  );
  assert.equal(selected[0], messages[1]);
  assert.equal(selected[1], messages[9]);

  // Verify with the browser SolidJS runtime that appending and scrolling within the same
  // slice keep exact <For> item identity without tearing down cards.
  const browserRuntime = "solid-js/dist/solid.js";
  const { createComputed, createMemo, createRoot, createSignal, mapArray } =
    (await import(browserRuntime)) as typeof import("solid-js");

  createRoot((dispose) => {
    const [items, setItems] = createSignal(messages);
    const [range, setRange] = createSignal({ startIndex: 15, endIndex: 19 });
    const actionableIds = new Set([2]);

    const mounted = createMemo(
      () => selectMountedItems(items(), range(), actionableIds),
      undefined,
      {
        equals: (prev, next) =>
          prev.length === next.length && prev.every((v, i) => v === next[i]),
      }
    );

    let mapRuns = 0;
    const cards = mapArray(mounted, (m) => {
      mapRuns++;
      return { id: m.id };
    });
    const snapshots: number[][] = [];
    createComputed(() => snapshots.push(cards().map((c) => c.id)));

    const actionableCard = cards()[0];
    assert.equal(actionableCard.id, 2);
    const initialMapRuns = mapRuns;

    // Re-setting an identical range does not trigger <For> work.
    setRange({ startIndex: 15, endIndex: 19 });
    assert.equal(mapRuns, initialMapRuns);

    // Appending a new message keeps the actionable card instance intact.
    setItems((cur) => [...cur, { id: 21 }]);
    setRange({ startIndex: 16, endIndex: 20 });
    assert.equal(cards()[0], actionableCard);
    assert.equal(snapshots.at(-1)?.includes(21), true);
    dispose();
  });
});

test("computeScrollAdjustment handles deadbands, pin-to-bottom, and directional anchoring", () => {
  const items = Array.from({ length: 6 }, (_, i) => ({ id: i + 1 }));
  const measured = new Map<number, number>([
    [1, 100],
    [2, 100],
    [3, 100],
  ]);
  // offsets: [0, 110, 220, 330, 440, 550, 650]
  const layout = buildVirtualLayout(items, measured, {
    gap: 10,
    estimateHeight: () => 100,
  });

  // Sub-pixel change and non-positive values are ignored.
  assert.deepEqual(
    computeScrollAdjustment({
      layout,
      measuredIds: measured,
      updates: [
        { id: 1, height: 100.4 },
        { id: 2, height: 0 },
        { id: 2, height: -5 },
      ],
      scrollTop: 300,
      listOffsetTop: 0,
      pinnedToBottom: false,
    }),
    {
      changed: false,
      filteredUpdates: [],
      pinToBottom: false,
      scrollDelta: 0,
    }
  );

  // Pinned to bottom always requests pinToBottom without scrollDelta.
  const pinnedAdj = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 6, height: 220 }],
    scrollTop: 300,
    listOffsetTop: 0,
    pinnedToBottom: true,
  });
  assert.equal(pinnedAdj.changed, true);
  assert.equal(pinnedAdj.pinToBottom, true);
  assert.equal(pinnedAdj.scrollDelta, 0);

  // Scrolling down: newly measured item below viewportTop does not shift scrollTop.
  const belowAdj = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 5, height: 260 }],
    scrollTop: 150,
    listOffsetTop: 0,
    pinnedToBottom: false,
  });
  assert.equal(belowAdj.changed, true);
  assert.equal(belowAdj.scrollDelta, 0);

  // Scrolling up: items completely above viewportTop compensate exactly.
  const aboveAdj = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 1, height: 180 }],
    scrollTop: 260,
    listOffsetTop: 12,
    pinnedToBottom: false,
  });
  assert.equal(aboveAdj.scrollDelta, 80);

  // Fast scroll up into unmeasured straddling item (id 4: [330, 430], viewportTop=350):
  // compensates so items below stay anchored.
  const unmeasuredStraddle = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 4, height: 240 }],
    scrollTop: 350,
    listOffsetTop: 0,
    pinnedToBottom: false,
  });
  assert.equal(unmeasuredStraddle.scrollDelta, 140);

  // Already-measured straddling item (id 3: [220, 320], viewportTop=250) e.g. user
  // toggling <details>: does NOT jump scrollTop.
  const measuredStraddle = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 3, height: 240 }],
    scrollTop: 250,
    listOffsetTop: 0,
    pinnedToBottom: false,
  });
  assert.equal(measuredStraddle.scrollDelta, 0);

  // At scrollTop === 0, never shifts downward.
  const topZero = computeScrollAdjustment({
    layout,
    measuredIds: measured,
    updates: [{ id: 1, height: 240 }],
    scrollTop: 0,
    listOffsetTop: 0,
    pinnedToBottom: false,
  });
  assert.equal(topZero.scrollDelta, 0);
});

test("classifyScrollEvent distinguishes programmatic, gentle scroll-up, shrink-clamp, and repin", () => {
  // Programmatic scroll match
  assert.deepEqual(
    classifyScrollEvent({
      scrollTop: 1200,
      scrollHeight: 2000,
      clientHeight: 800,
      pinnedToBottom: true,
      lastObservedScrollTop: 900,
      lastObservedScrollHeight: 2000,
      programmaticScrollTarget: 1200,
      now: 1050,
      programmaticScrollUntil: 1120,
    }),
    {
      action: "ignore_programmatic",
      nextPinnedToBottom: true,
      clearUnread: true,
      clearProgrammaticTarget: true,
    }
  );

  // Gentle 20px upward scroll from bottom inside 48px threshold MUST unpin.
  const gentleUp = classifyScrollEvent({
    scrollTop: 1180,
    scrollHeight: 2000,
    clientHeight: 800,
    pinnedToBottom: true,
    lastObservedScrollTop: 1200,
    lastObservedScrollHeight: 2000,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(gentleUp.nextPinnedToBottom, false);

  // Shrink-clamp when pinned stays pinned even though scrollTop dropped.
  const shrinkClamp = classifyScrollEvent({
    scrollTop: 1000,
    scrollHeight: 1800,
    clientHeight: 800,
    pinnedToBottom: true,
    lastObservedScrollTop: 1200,
    lastObservedScrollHeight: 2000,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(shrinkClamp.nextPinnedToBottom, true);

  // macOS bottom elastic bounce settle stays pinned.
  const elasticSettle = classifyScrollEvent({
    scrollTop: 1200,
    scrollHeight: 2000,
    clientHeight: 800,
    pinnedToBottom: true,
    lastObservedScrollTop: 1215,
    lastObservedScrollHeight: 2000,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(elasticSettle.nextPinnedToBottom, true);

  // Height growth while pinned triggers repin_bottom.
  const heightGrew = classifyScrollEvent({
    scrollTop: 1200,
    scrollHeight: 2200,
    clientHeight: 800,
    pinnedToBottom: true,
    lastObservedScrollTop: 1200,
    lastObservedScrollHeight: 2000,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(heightGrew.action, "repin_bottom");
  assert.equal(heightGrew.nextPinnedToBottom, true);

  // Scrolling down into bottom threshold re-pins and clears unread.
  const scrolledToBottom = classifyScrollEvent({
    scrollTop: 1170,
    scrollHeight: 2000,
    clientHeight: 800,
    pinnedToBottom: false,
    lastObservedScrollTop: 1000,
    lastObservedScrollHeight: 2000,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(scrolledToBottom.nextPinnedToBottom, true);
  assert.equal(scrolledToBottom.clearUnread, true);

  // Short content always stays pinned.
  const shortContent = classifyScrollEvent({
    scrollTop: 0,
    scrollHeight: 500,
    clientHeight: 800,
    pinnedToBottom: false,
    lastObservedScrollTop: 2,
    lastObservedScrollHeight: 500,
    programmaticScrollTarget: null,
    now: 2000,
    programmaticScrollUntil: 0,
  });
  assert.equal(shortContent.nextPinnedToBottom, true);
  assert.equal(shortContent.clearUnread, true);
});

test("simulation: opening previous 200-message stream at bottom converges with bounded DOM", () => {
  const messages = makeVariableMessages(200);
  const cache = createVirtualStreamCache();
  const viewportHeight = 800;
  let pinnedToBottom = true;
  let scrollTop = 0;

  let passes = 0;
  let mountedCount = 0;
  while (passes < 6) {
    passes++;
    const layout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    const range = computeVirtualRange(layout, {
      viewportTop: scrollTop,
      viewportHeight,
      pinnedToBottom,
    });
    const mounted = selectMountedItems(messages, range);
    mountedCount = mounted.length;
    scrollTop = Math.max(0, layout.totalHeight - viewportHeight);

    const updates = mounted.map((m) => ({
      id: m.id,
      height: m.actualHeight,
    }));
    const adj = computeScrollAdjustment({
      layout,
      measuredIds: cache.measuredHeights,
      updates,
      scrollTop,
      listOffsetTop: 0,
      pinnedToBottom,
    });
    if (!adj.changed) break;
    for (const u of adj.filteredUpdates) {
      cache.measuredHeights.set(u.id, u.height);
    }
  }

  const finalLayout = buildVirtualLayout(messages, cache.measuredHeights, {
    estimateHeight: estimateMessageHeight,
  });
  scrollTop = Math.max(0, finalLayout.totalHeight - viewportHeight);

  assert.ok(passes <= 4, `expected <= 4 passes, got ${passes}`);
  assert.ok(mountedCount < 25, `expected < 25 mounted cards, got ${mountedCount}`);
  assert.equal(scrollTop, finalLayout.totalHeight - viewportHeight);
  assert.equal(
    selectMountedItems(
      messages,
      computeVirtualRange(finalLayout, {
        viewportTop: scrollTop,
        viewportHeight,
        pinnedToBottom,
      })
    ).at(-1),
    messages.at(-1)
  );

  resetVirtualStreamCache(cache);
  assert.equal(cache.measuredHeights.size, 0);
  assert.equal(cache.scrollTop, 0);
});

test("simulation: Jump to bottom from top converges to exact bottom", () => {
  const messages = makeVariableMessages(200);
  const cache = createVirtualStreamCache();
  const viewportHeight = 800;

  // User starts at top and measures top items first.
  let layout = buildVirtualLayout(messages, cache.measuredHeights, {
    estimateHeight: estimateMessageHeight,
  });
  let range = computeVirtualRange(layout, {
    viewportTop: 0,
    viewportHeight,
    pinnedToBottom: false,
  });
  for (const m of selectMountedItems(messages, range)) {
    cache.measuredHeights.set(m.id, m.actualHeight);
  }

  // User clicks "Jump to bottom".
  const pinnedToBottom = true;
  let scrollTop = 0;
  for (let pass = 0; pass < 6; pass++) {
    layout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    range = computeVirtualRange(layout, {
      viewportTop: scrollTop,
      viewportHeight,
      pinnedToBottom,
    });
    const mounted = selectMountedItems(messages, range);
    scrollTop = Math.max(0, layout.totalHeight - viewportHeight);

    const adj = computeScrollAdjustment({
      layout,
      measuredIds: cache.measuredHeights,
      updates: mounted.map((m) => ({ id: m.id, height: m.actualHeight })),
      scrollTop,
      listOffsetTop: 0,
      pinnedToBottom,
    });
    if (!adj.changed) break;
    for (const u of adj.filteredUpdates) {
      cache.measuredHeights.set(u.id, u.height);
    }
  }

  const finalLayout = buildVirtualLayout(messages, cache.measuredHeights, {
    estimateHeight: estimateMessageHeight,
  });
  assert.equal(scrollTop, finalLayout.totalHeight - viewportHeight);
});

test("simulation: scrolling down step-by-step is strictly monotonic with zero upward jumps", () => {
  const messages = makeVariableMessages(200);
  const cache = createVirtualStreamCache();
  const viewportHeight = 800;
  let scrollTop = 0;
  let maxObservedTop = 0;

  // Settle initial top viewport measurements first.
  for (let i = 0; i < 3; i++) {
    const layout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    const mounted = selectMountedItems(
      messages,
      computeVirtualRange(layout, {
        viewportTop: scrollTop,
        viewportHeight,
        pinnedToBottom: false,
      })
    );
    for (const m of mounted) {
      cache.measuredHeights.set(m.id, m.actualHeight);
    }
  }

  let reachedBottom = false;
  for (let step = 0; step < 1000; step++) {
    const prevLayout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    const prevMaxTop = Math.max(0, prevLayout.totalHeight - viewportHeight);
    if (scrollTop >= prevMaxTop) {
      reachedBottom = true;
      break;
    }

    const nextTop = Math.min(prevMaxTop, scrollTop + 260);
    assert.ok(nextTop >= scrollTop, "downward scroll must never decrease scrollTop");
    scrollTop = nextTop;

    const range = computeVirtualRange(prevLayout, {
      viewportTop: scrollTop,
      viewportHeight,
      pinnedToBottom: false,
    });
    const mounted = selectMountedItems(messages, range);
    const adj = computeScrollAdjustment({
      layout: prevLayout,
      measuredIds: cache.measuredHeights,
      updates: mounted.map((m) => ({ id: m.id, height: m.actualHeight })),
      scrollTop,
      listOffsetTop: 0,
      pinnedToBottom: false,
    });

    for (const u of adj.filteredUpdates) {
      cache.measuredHeights.set(u.id, u.height);
    }
    scrollTop = Math.max(0, scrollTop + adj.scrollDelta);
    assert.ok(
      scrollTop >= maxObservedTop,
      `scrollTop jumped backward from ${maxObservedTop} to ${scrollTop}`
    );
    maxObservedTop = scrollTop;

    // Unmounting top items never alters measuredHeights or totalHeight.
    const nextLayout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    const mountedAfter = selectMountedItems(
      messages,
      computeVirtualRange(nextLayout, {
        viewportTop: scrollTop,
        viewportHeight,
        pinnedToBottom: false,
      })
    );
    assert.ok(mountedAfter.length < 30);
    const layoutAgain = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    assert.equal(layoutAgain.totalHeight, nextLayout.totalHeight);
  }
  assert.equal(reachedBottom, true);
});

test("simulation: scrolling up from bottom keeps visual anchor stable across unmeasured cards", () => {
  const messages = makeVariableMessages(200);
  const cache = createVirtualStreamCache();
  const viewportHeight = 800;

  // Converge at bottom first.
  let layout = buildVirtualLayout(messages, cache.measuredHeights, {
    estimateHeight: estimateMessageHeight,
  });
  let scrollTop = Math.max(0, layout.totalHeight - viewportHeight);
  for (let pass = 0; pass < 4; pass++) {
    layout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    scrollTop = Math.max(0, layout.totalHeight - viewportHeight);
    const mounted = selectMountedItems(
      messages,
      computeVirtualRange(layout, {
        viewportTop: scrollTop,
        viewportHeight,
        pinnedToBottom: true,
      })
    );
    for (const m of mounted) {
      cache.measuredHeights.set(m.id, m.actualHeight);
    }
  }

  // Scroll upward in 250px steps until reaching top.
  for (let step = 0; step < 1000 && scrollTop > 0; step++) {
    scrollTop = Math.max(0, scrollTop - 250);
    layout = buildVirtualLayout(messages, cache.measuredHeights, {
      estimateHeight: estimateMessageHeight,
    });
    const anchorIdx = Math.min(
      messages.length - 1,
      findFirstVisibleIndex(layout, scrollTop)
    );
    const anchorId = messages[anchorIdx].id;
    const anchorOffsetBefore = layout.offsets[anchorIdx] - scrollTop;

    const mounted = selectMountedItems(
      messages,
      computeVirtualRange(layout, {
        viewportTop: scrollTop,
        viewportHeight,
        pinnedToBottom: false,
      })
    );
    const adj = computeScrollAdjustment({
      layout,
      measuredIds: cache.measuredHeights,
      updates: mounted.map((m) => ({ id: m.id, height: m.actualHeight })),
      scrollTop,
      listOffsetTop: 0,
      pinnedToBottom: false,
    });

    if (adj.changed) {
      for (const u of adj.filteredUpdates) {
        cache.measuredHeights.set(u.id, u.height);
      }
      const nextScrollTop = Math.max(0, scrollTop + adj.scrollDelta);
      const nextLayout = buildVirtualLayout(messages, cache.measuredHeights, {
        estimateHeight: estimateMessageHeight,
      });
      const anchorOffsetAfter = nextLayout.offsets[anchorIdx] - nextScrollTop;

      // Unless clamped at scrollTop === 0, the anchor card keeps its exact viewport position.
      if (nextScrollTop > 0 && scrollTop > 0) {
        assert.ok(
          Math.abs(anchorOffsetAfter - anchorOffsetBefore) < 1,
          `anchor #${anchorId} drifted by ${anchorOffsetAfter - anchorOffsetBefore}px at step ${step}`
        );
      }
      scrollTop = nextScrollTop;
    }
  }

  assert.equal(scrollTop, 0);
});
