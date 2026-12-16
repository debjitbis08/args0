export const COMPOSER_MIN_HEIGHT_PX = 40;
export const COMPOSER_MAX_HEIGHT_PX = 240;
export const COMPOSER_VIEWPORT_MAX_RATIO = 0.35;
export const COMPOSER_MIN_MAX_HEIGHT_PX = 120;

export interface ComposerLayout {
  heightPx: number;
  overflowY: "hidden" | "auto";
}

/**
 * Computes the maximum composer textarea height for a given viewport height,
 * keeping it bounded so long drafts scroll internally without crowding the stream.
 */
export function computeComposerMaxHeight(
  viewportHeight: number,
  capPx = COMPOSER_MAX_HEIGHT_PX
): number {
  if (!Number.isFinite(viewportHeight) || viewportHeight <= 0) {
    return capPx;
  }
  return Math.min(
    capPx,
    Math.max(
      COMPOSER_MIN_MAX_HEIGHT_PX,
      Math.floor(viewportHeight * COMPOSER_VIEWPORT_MAX_RATIO)
    )
  );
}

/**
 * Computes the clamped composer height and vertical overflow policy from the
 * textarea's measured `scrollHeight`.
 */
export function computeComposerLayout(
  scrollHeight: number,
  minHeight = COMPOSER_MIN_HEIGHT_PX,
  maxHeight = COMPOSER_MAX_HEIGHT_PX
): ComposerLayout {
  const safeMax = Math.max(minHeight, maxHeight);
  const raw = Number.isFinite(scrollHeight) ? scrollHeight : minHeight;
  if (raw > safeMax) {
    return { heightPx: safeMax, overflowY: "auto" };
  }
  return {
    heightPx: Math.max(minHeight, Math.ceil(raw)),
    overflowY: "hidden",
  };
}
