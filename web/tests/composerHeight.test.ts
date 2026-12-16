import { test } from "node:test";
import assert from "node:assert/strict";
import {
  COMPOSER_MAX_HEIGHT_PX,
  COMPOSER_MIN_HEIGHT_PX,
  computeComposerLayout,
  computeComposerMaxHeight,
} from "../src/utils/composerHeight.ts";

test("computeComposerLayout clamps small, zero, and non-finite scrollHeight to minHeight", () => {
  assert.deepEqual(computeComposerLayout(0), {
    heightPx: COMPOSER_MIN_HEIGHT_PX,
    overflowY: "hidden",
  });
  assert.deepEqual(computeComposerLayout(24), {
    heightPx: COMPOSER_MIN_HEIGHT_PX,
    overflowY: "hidden",
  });
  assert.deepEqual(computeComposerLayout(Number.NaN), {
    heightPx: COMPOSER_MIN_HEIGHT_PX,
    overflowY: "hidden",
  });
  assert.deepEqual(computeComposerLayout(Number.POSITIVE_INFINITY), {
    heightPx: COMPOSER_MIN_HEIGHT_PX,
    overflowY: "hidden",
  });
});

test("computeComposerLayout rounds fractional mid-range heights up with hidden overflow", () => {
  assert.deepEqual(computeComposerLayout(92.2), {
    heightPx: 93,
    overflowY: "hidden",
  });
});

test("computeComposerLayout keeps overflow hidden at exact maxHeight and enables auto scroll above it", () => {
  assert.deepEqual(computeComposerLayout(COMPOSER_MAX_HEIGHT_PX), {
    heightPx: COMPOSER_MAX_HEIGHT_PX,
    overflowY: "hidden",
  });
  assert.deepEqual(computeComposerLayout(COMPOSER_MAX_HEIGHT_PX + 1), {
    heightPx: COMPOSER_MAX_HEIGHT_PX,
    overflowY: "auto",
  });
  assert.deepEqual(computeComposerLayout(600, 40, 180), {
    heightPx: 180,
    overflowY: "auto",
  });
});

test("computeComposerMaxHeight respects viewport ratio, floor, cap, and invalid heights", () => {
  assert.equal(computeComposerMaxHeight(0), COMPOSER_MAX_HEIGHT_PX);
  assert.equal(computeComposerMaxHeight(-500), COMPOSER_MAX_HEIGHT_PX);
  assert.equal(computeComposerMaxHeight(Number.NaN), COMPOSER_MAX_HEIGHT_PX);
  // Small viewport clamps at COMPOSER_MIN_MAX_HEIGHT_PX (120)
  assert.equal(computeComposerMaxHeight(250), 120);
  // Mid viewport scales linearly at 35%
  assert.equal(computeComposerMaxHeight(500), 175);
  // Large viewport caps at capPx (240)
  assert.equal(computeComposerMaxHeight(1080), 240);
  assert.equal(computeComposerMaxHeight(1080, 200), 200);
});
