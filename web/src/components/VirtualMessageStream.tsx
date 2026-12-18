import {
  batch,
  createEffect,
  createMemo,
  createSignal,
  For,
  type JSX,
  onCleanup,
  onMount,
  Show,
} from "solid-js";
import {
  buildVirtualLayout,
  classifyScrollEvent,
  computeScrollAdjustment,
  computeVirtualRange,
  findFirstVisibleIndex,
  type HeightMeasurement,
  selectMountedItems,
  VIRTUAL_ITEM_GAP,
  type VirtualStreamCache,
} from "../utils/virtualStream";

export interface StreamScrollHandle {
  scrollToBottom: (force?: boolean) => void;
  scrollToItem: (id: number) => boolean;
}

export interface VirtualMessageStreamProps<T extends { id: number }> {
  items: readonly T[];
  conversationId: string;
  pinnedIds?: ReadonlySet<number>;
  empty: boolean;
  emptyFallback: JSX.Element;
  renderItem: (item: T) => JSX.Element;
  tail?: JSX.Element;
  hasTail: boolean;
  pinnedToBottom: boolean;
  onPinnedToBottomChange: (pinned: boolean) => void;
  onHasUnreadBelowChange: (hasUnread: boolean) => void;
  cache: VirtualStreamCache;
  estimateHeight?: (item: T) => number;
  onHandle?: (handle: StreamScrollHandle | null) => void;
}

function TailBox(props: {
  onHeightChange: (height: number) => void;
  children: JSX.Element;
}) {
  let el: HTMLDivElement | undefined;

  onMount(() => {
    if (!el) return;
    const measure = () => {
      if (!el || !el.isConnected) return;
      props.onHeightChange(el.getBoundingClientRect().height);
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(el);
    onCleanup(() => observer.disconnect());
  });

  onCleanup(() => {
    props.onHeightChange(0);
  });

  return (
    <div class="stream-tail" ref={el}>
      {props.children}
    </div>
  );
}

/**
 * Variable-height virtualized scroll container for stream messages.
 * Measures mounted cards via ResizeObserver and compensates scrollTop deterministically
 * so scrolling down never jumps and scrolling up preserves the visual anchor.
 */
export default function VirtualMessageStream<T extends { id: number }>(
  props: VirtualMessageStreamProps<T>
) {
  let scrollEl: HTMLElement | undefined;
  let listEl: HTMLDivElement | undefined;

  const [scrollTop, setScrollTop] = createSignal(
    props.pinnedToBottom ? 0 : props.cache.scrollTop
  );
  const [viewportHeight, setViewportHeight] = createSignal(800);
  const [listOffsetTop, setListOffsetTop] = createSignal(12);
  const [tailHeight, setTailHeight] = createSignal(0);
  const [layoutVersion, setLayoutVersion] = createSignal(0);

  let lastObservedScrollTop = props.pinnedToBottom ? 0 : props.cache.scrollTop;
  let lastObservedScrollHeight = 0;
  let programmaticScrollTarget: number | null = null;
  let programmaticScrollUntil = 0;
  let scrollRafId: number | null = null;
  let activeTouchY: number | null = null;

  const itemElements = new Map<number, HTMLElement>();
  const elementToId = new Map<HTMLElement, number>();
  let itemResizeObserver: ResizeObserver | undefined;
  let containerResizeObserver: ResizeObserver | undefined;

  const layout = createMemo(() => {
    layoutVersion();
    return buildVirtualLayout(props.items, props.cache.measuredHeights, {
      gap: VIRTUAL_ITEM_GAP,
      estimateHeight: props.estimateHeight,
    });
  });

  const range = createMemo(() =>
    computeVirtualRange(layout(), {
      viewportTop: Math.max(0, scrollTop() - listOffsetTop()),
      viewportHeight: viewportHeight(),
      pinnedToBottom: props.pinnedToBottom,
      tailHeight: props.hasTail ? tailHeight() + VIRTUAL_ITEM_GAP : 0,
    })
  );

  // Preserve original T object references and skip <For> reconciliation whenever
  // scrolling stays within the same mounted slice.
  const mountedItems = createMemo(
    () => selectMountedItems(props.items, range(), props.pinnedIds),
    undefined,
    {
      equals: (prev, next) => {
        if (prev === next) return true;
        if (prev.length !== next.length) return false;
        for (let i = 0; i < prev.length; i++) {
          if (prev[i] !== next[i]) return false;
        }
        return true;
      },
    }
  );

  const cancelPendingScroll = () => {
    if (scrollRafId !== null) {
      cancelAnimationFrame(scrollRafId);
      scrollRafId = null;
    }
  };

  const applyProgrammaticScroll = (el: HTMLElement, targetTop: number) => {
    const clampedTarget = Math.max(0, targetTop);
    programmaticScrollTarget = clampedTarget;
    programmaticScrollUntil = performance.now() + 120;
    el.scrollTop = clampedTarget;
    const actualTop = el.scrollTop;
    programmaticScrollTarget = actualTop;
    lastObservedScrollTop = actualTop;
    lastObservedScrollHeight = el.scrollHeight;
    props.cache.scrollTop = actualTop;
    setScrollTop(actualTop);
  };

  const pinToBottomNow = () => {
    const el = scrollEl;
    if (!el || !el.isConnected) return;
    const maxTop = Math.max(0, el.scrollHeight - el.clientHeight);
    applyProgrammaticScroll(el, maxTop);
  };

  const scheduleScrollToBottom = (force = false) => {
    if (!force && !props.pinnedToBottom) {
      props.onHasUnreadBelowChange(true);
      return;
    }
    if (force) {
      props.onPinnedToBottomChange(true);
      props.onHasUnreadBelowChange(false);
    }

    pinToBottomNow();
    cancelPendingScroll();
    scrollRafId = requestAnimationFrame(() => {
      scrollRafId = null;
      if (!scrollEl || !scrollEl.isConnected) return;
      if (!force && !props.pinnedToBottom) {
        props.onHasUnreadBelowChange(true);
        return;
      }
      if (!props.pinnedToBottom) return;
      pinToBottomNow();
    });
  };

  const unpinFromUserInteraction = () => {
    cancelPendingScroll();
    programmaticScrollTarget = null;
    programmaticScrollUntil = 0;
    if (props.pinnedToBottom) {
      props.onPinnedToBottomChange(false);
    }
  };

  const handleWheel = (e: WheelEvent) => {
    const el = scrollEl;
    if (!el) return;
    if (e.deltaY < 0 && el.scrollHeight > el.clientHeight + 4) {
      unpinFromUserInteraction();
    }
  };

  const handleTouchStart = (e: TouchEvent) => {
    activeTouchY = e.touches.length === 1 ? e.touches[0].clientY : null;
  };

  const handleTouchMove = (e: TouchEvent) => {
    const el = scrollEl;
    if (!el || activeTouchY === null || e.touches.length !== 1) return;
    const nextY = e.touches[0].clientY;
    if (nextY > activeTouchY + 4 && el.scrollHeight > el.clientHeight + 4) {
      unpinFromUserInteraction();
    }
    activeTouchY = nextY;
  };

  const handleTouchEnd = () => {
    activeTouchY = null;
  };

  const handlePointerDown = (e: PointerEvent) => {
    const el = scrollEl;
    if (!el) return;
    const rect = el.getBoundingClientRect();
    if (e.clientX >= rect.left + el.clientWidth) {
      programmaticScrollTarget = null;
      programmaticScrollUntil = 0;
    }
  };

  const handleScroll = () => {
    const el = scrollEl;
    if (!el) return;
    const curTop = el.scrollTop;
    const curHeight = el.scrollHeight;
    const curClientHeight = el.clientHeight;

    const result = classifyScrollEvent({
      scrollTop: curTop,
      scrollHeight: curHeight,
      clientHeight: curClientHeight,
      pinnedToBottom: props.pinnedToBottom,
      lastObservedScrollTop,
      lastObservedScrollHeight,
      programmaticScrollTarget,
      now: performance.now(),
      programmaticScrollUntil,
    });

    if (result.clearProgrammaticTarget) {
      programmaticScrollTarget = null;
    }

    lastObservedScrollTop = curTop;
    lastObservedScrollHeight = curHeight;
    props.cache.scrollTop = curTop;
    setScrollTop(curTop);

    if (result.action === "ignore_programmatic") {
      if (result.clearUnread) props.onHasUnreadBelowChange(false);
      return;
    }

    if (result.action === "repin_bottom") {
      props.onPinnedToBottomChange(true);
      props.onHasUnreadBelowChange(false);
      pinToBottomNow();
      return;
    }

    if (result.nextPinnedToBottom !== props.pinnedToBottom) {
      props.onPinnedToBottomChange(result.nextPinnedToBottom);
    }
    if (!result.nextPinnedToBottom) {
      cancelPendingScroll();
    }
    if (result.clearUnread) {
      props.onHasUnreadBelowChange(false);
    }
  };

  const handleItemResize = (entries: ResizeObserverEntry[]) => {
    const el = scrollEl;
    if (!el || !el.isConnected) return;

    const updates: HeightMeasurement[] = [];
    for (const entry of entries) {
      const target = entry.target as HTMLElement;
      const id = elementToId.get(target);
      if (id === undefined) continue;
      const height =
        entry.borderBoxSize?.[0]?.blockSize ??
        target.getBoundingClientRect().height;
      if (Number.isFinite(height) && height > 0) {
        updates.push({ id, height });
      }
    }
    if (updates.length === 0) return;

    const currentLayout = layout();
    const prevScrollTop = el.scrollTop;
    const curListOffsetTop = listEl ? listEl.offsetTop : listOffsetTop();

    const adjustment = computeScrollAdjustment({
      layout: currentLayout,
      measuredIds: props.cache.measuredHeights,
      updates,
      scrollTop: prevScrollTop,
      listOffsetTop: curListOffsetTop,
      pinnedToBottom: props.pinnedToBottom,
    });

    if (!adjustment.changed) return;

    for (const u of adjustment.filteredUpdates) {
      props.cache.measuredHeights.set(u.id, u.height);
    }

    // Flush list height and card transforms synchronously before adjusting scrollTop.
    batch(() => {
      setLayoutVersion((v) => v + 1);
    });

    if (adjustment.pinToBottom) {
      pinToBottomNow();
    } else if (Math.abs(adjustment.scrollDelta) >= 0.5) {
      applyProgrammaticScroll(
        el,
        Math.max(0, prevScrollTop + adjustment.scrollDelta)
      );
    }
  };

  const handleContainerResize = () => {
    const el = scrollEl;
    if (!el || !el.isConnected) return;

    const nextHeight = el.clientHeight;
    if (nextHeight > 0 && Math.abs(nextHeight - viewportHeight()) >= 1) {
      setViewportHeight(nextHeight);
    }
    if (listEl) {
      const nextOffset = listEl.offsetTop;
      if (nextOffset !== listOffsetTop()) {
        setListOffsetTop(nextOffset);
      }
    }

    const nextWidth = listEl?.clientWidth || el.clientWidth;
    if (nextWidth > 0) {
      const prevWidth = props.cache.measuredWidth;
      if (prevWidth > 0 && Math.abs(nextWidth - prevWidth) >= 2) {
        props.cache.measuredWidth = nextWidth;
        const curTop = el.scrollTop;
        const curLayout = layout();
        const curListOffset = listEl ? listEl.offsetTop : listOffsetTop();
        const anchorIdx = !props.pinnedToBottom
          ? findFirstVisibleIndex(
              curLayout,
              Math.max(0, curTop - curListOffset)
            )
          : -1;
        const anchorItem =
          anchorIdx >= 0 && anchorIdx < props.items.length
            ? props.items[anchorIdx]
            : null;
        const anchorScreenOffset =
          anchorItem !== null
            ? curListOffset + curLayout.offsets[anchorIdx] - curTop
            : 0;

        props.cache.measuredHeights.clear();
        for (const [id, itemEl] of itemElements) {
          if (!itemEl.isConnected) continue;
          const h = itemEl.getBoundingClientRect().height;
          if (Number.isFinite(h) && h > 0) {
            props.cache.measuredHeights.set(id, h);
          }
        }

        batch(() => {
          setLayoutVersion((v) => v + 1);
        });

        if (props.pinnedToBottom) {
          pinToBottomNow();
        } else if (anchorItem) {
          const nextLayout = layout();
          const nextIdx = nextLayout.indexById.get(anchorItem.id);
          if (nextIdx !== undefined) {
            const targetTop = Math.max(
              0,
              curListOffset + nextLayout.offsets[nextIdx] - anchorScreenOffset
            );
            applyProgrammaticScroll(el, targetTop);
          }
        }
        return;
      }
      props.cache.measuredWidth = nextWidth;
    }

    if (props.pinnedToBottom) {
      pinToBottomNow();
    }
  };

  const handleTailHeightChange = (nextHeight: number) => {
    const safeHeight = Number.isFinite(nextHeight) ? Math.max(0, nextHeight) : 0;
    if (Math.abs(safeHeight - tailHeight()) < 0.5) return;
    setTailHeight(safeHeight);
    if (props.pinnedToBottom) {
      pinToBottomNow();
    }
  };

  const scrollToItem = (id: number): boolean => {
    const el = scrollEl;
    if (!el || !el.isConnected) return false;
    const curLayout = layout();
    const idx = curLayout.indexById.get(id);
    if (idx === undefined) return false;
    cancelPendingScroll();
    if (props.pinnedToBottom) {
      props.onPinnedToBottomChange(false);
    }
    const baseTop = listEl ? listEl.offsetTop : listOffsetTop();
    const targetTop = Math.max(0, baseTop + curLayout.offsets[idx] - 24);
    applyProgrammaticScroll(el, targetTop);
    return true;
  };

  onMount(() => {
    if (typeof ResizeObserver !== "undefined") {
      itemResizeObserver = new ResizeObserver(handleItemResize);
      for (const itemEl of itemElements.values()) {
        itemResizeObserver.observe(itemEl);
      }
      containerResizeObserver = new ResizeObserver(handleContainerResize);
      if (scrollEl) {
        containerResizeObserver.observe(scrollEl);
      }
    }

    props.onHandle?.({ scrollToBottom: scheduleScrollToBottom, scrollToItem });

    const el = scrollEl;
    if (!el) return;

    if (el.clientHeight > 0) {
      setViewportHeight(el.clientHeight);
    }
    if (listEl) {
      setListOffsetTop(listEl.offsetTop);
    }

    const currentWidth = listEl?.clientWidth || el.clientWidth;
    if (currentWidth > 0) {
      if (
        props.cache.measuredWidth > 0 &&
        Math.abs(currentWidth - props.cache.measuredWidth) >= 2
      ) {
        props.cache.measuredHeights.clear();
        setLayoutVersion((v) => v + 1);
      }
      props.cache.measuredWidth = currentWidth;
    }

    if (props.pinnedToBottom) {
      scheduleScrollToBottom(true);
    } else if (props.cache.scrollTop > 0) {
      const targetTop = Math.min(
        props.cache.scrollTop,
        Math.max(0, el.scrollHeight - el.clientHeight)
      );
      applyProgrammaticScroll(el, targetTop);
    } else {
      lastObservedScrollTop = el.scrollTop;
      lastObservedScrollHeight = el.scrollHeight;
    }
  });

  onCleanup(() => {
    cancelPendingScroll();
    itemResizeObserver?.disconnect();
    containerResizeObserver?.disconnect();
    itemElements.clear();
    elementToId.clear();
    props.onHandle?.(null);
  });

  createEffect((prevConv: string | undefined) => {
    const cid = props.conversationId;
    if (prevConv !== undefined && prevConv !== cid) {
      cancelPendingScroll();
      lastObservedScrollTop = 0;
      lastObservedScrollHeight = 0;
      programmaticScrollTarget = null;
      programmaticScrollUntil = 0;
      setScrollTop(0);
      setLayoutVersion((v) => v + 1);
    }
    return cid;
  });

  createEffect((prevEmpty: boolean | undefined) => {
    const empty = props.empty;
    if (empty && !prevEmpty) {
      lastObservedScrollTop = 0;
      lastObservedScrollHeight = 0;
      programmaticScrollTarget = null;
      setScrollTop(0);
    }
    return empty;
  });

  createEffect((prevPinned: boolean | undefined) => {
    const pinned = props.pinnedToBottom;
    if (pinned && prevPinned === false && !props.empty) {
      scheduleScrollToBottom(true);
    }
    return pinned;
  });

  createEffect(() => {
    const items = props.items;
    const hasTail = props.hasTail;
    const empty = props.empty;

    if (props.cache.measuredHeights.size > items.length + 128) {
      const validIds = new Set(items.map((item) => item.id));
      for (const id of props.cache.measuredHeights.keys()) {
        if (!validIds.has(id)) {
          props.cache.measuredHeights.delete(id);
        }
      }
    }

    if (!empty && props.pinnedToBottom && (items.length > 0 || hasTail)) {
      scheduleScrollToBottom(false);
    }
  });

  return (
    <section
      class="stream"
      ref={(el) => {
        scrollEl = el;
      }}
      onWheel={handleWheel}
      onTouchStart={handleTouchStart}
      onTouchMove={handleTouchMove}
      onTouchEnd={handleTouchEnd}
      onTouchCancel={handleTouchEnd}
      onPointerDown={handlePointerDown}
      onScroll={handleScroll}
    >
      <Show when={!props.empty} fallback={props.emptyFallback}>
        <Show when={props.items.length > 0}>
          <div
            class="stream-virtual-list"
            ref={(el) => {
              listEl = el;
              onCleanup(() => {
                if (listEl === el) listEl = undefined;
              });
              queueMicrotask(() => {
                if (listEl !== el || !el.isConnected) return;
                setListOffsetTop(el.offsetTop);
                const w = el.clientWidth;
                if (w > 0 && props.cache.measuredWidth === 0) {
                  props.cache.measuredWidth = w;
                }
              });
            }}
            style={{ height: `${layout().totalHeight}px` }}
          >
            <For each={mountedItems()}>
              {(item) => {
                let wrapperEl: HTMLDivElement | undefined;
                const offset = createMemo(() => {
                  const currentLayout = layout();
                  const idx = currentLayout.indexById.get(item.id);
                  return idx !== undefined ? currentLayout.offsets[idx] : 0;
                });

                onCleanup(() => {
                  if (!wrapperEl) return;
                  itemResizeObserver?.unobserve(wrapperEl);
                  elementToId.delete(wrapperEl);
                  if (itemElements.get(item.id) === wrapperEl) {
                    itemElements.delete(item.id);
                  }
                });

                return (
                  <div
                    class="stream-virtual-item"
                    style={{ transform: `translateY(${offset()}px)` }}
                    ref={(el) => {
                      wrapperEl = el;
                      itemElements.set(item.id, el);
                      elementToId.set(el, item.id);
                      itemResizeObserver?.observe(el);
                    }}
                  >
                    {props.renderItem(item)}
                  </div>
                );
              }}
            </For>
          </div>
        </Show>

        <Show when={props.hasTail}>
          <TailBox onHeightChange={handleTailHeightChange}>
            {props.tail}
          </TailBox>
        </Show>
      </Show>
    </section>
  );
}
