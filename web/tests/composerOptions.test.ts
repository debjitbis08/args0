import { test } from "node:test";
import assert from "node:assert/strict";
import {
  countActiveComposerOverrides,
  formatComposerOptionsSummary,
  formatComposerOptionsTooltip,
  formatComposerRouteLabel,
} from "../src/utils/composerOptions.ts";

test("formatComposerRouteLabel maps auto, tiers, bindings, and fallbacks", () => {
  assert.equal(formatComposerRouteLabel("auto"), "Auto");
  assert.equal(formatComposerRouteLabel(""), "Auto");
  assert.equal(formatComposerRouteLabel("tier:light"), "Light");
  assert.equal(formatComposerRouteLabel("tier:standard"), "Standard");
  assert.equal(formatComposerRouteLabel("tier:heavy"), "Heavy");
  assert.equal(formatComposerRouteLabel("binding:opus-high"), "opus-high");
  assert.equal(formatComposerRouteLabel("binding:"), "Auto");
  assert.equal(formatComposerRouteLabel("binding:   "), "Auto");
  assert.equal(formatComposerRouteLabel("custom-route"), "custom-route");
});

test("countActiveComposerOverrides ignores unavailable model/node controls", () => {
  assert.equal(
    countActiveComposerOverrides({
      mode: "auto",
      route: "auto",
      node: "auto",
      hasModels: true,
      hasNodes: true,
    }),
    0
  );
  assert.equal(
    countActiveComposerOverrides({
      mode: "auto",
      route: "tier:heavy",
      node: "gpu-1",
      hasModels: false,
      hasNodes: false,
    }),
    0
  );
  assert.equal(
    countActiveComposerOverrides({
      mode: "fresh",
      route: "auto",
      node: "auto",
      hasModels: true,
      hasNodes: false,
    }),
    1
  );
  assert.equal(
    countActiveComposerOverrides({
      mode: "fresh",
      route: "binding:opus",
      node: "local",
      hasModels: true,
      hasNodes: true,
    }),
    3
  );
});

test("formatComposerOptionsSummary prioritizes route, then mode, then node, then Auto/empty", () => {
  assert.equal(
    formatComposerOptionsSummary({
      mode: "auto",
      route: "auto",
      node: "auto",
      hasModels: true,
      hasNodes: false,
    }),
    "Auto"
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "auto",
      route: "auto",
      node: "auto",
      hasModels: false,
      hasNodes: false,
    }),
    ""
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "fresh",
      route: "tier:heavy",
      node: "gpu-1",
      hasModels: true,
      hasNodes: true,
    }),
    "Heavy"
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "fresh",
      route: "binding:opus",
      node: "gpu-1",
      hasModels: false,
      hasNodes: true,
    }),
    "Fresh"
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "continue",
      route: "auto",
      node: "auto",
      hasModels: true,
      hasNodes: true,
    }),
    "Continue"
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "auto",
      route: "auto",
      node: "local",
      hasModels: false,
      hasNodes: true,
    }),
    "Local"
  );
  assert.equal(
    formatComposerOptionsSummary({
      mode: "auto",
      route: "auto",
      node: "gpu-1",
      hasModels: true,
      hasNodes: true,
    }),
    "gpu-1"
  );
});

test("formatComposerOptionsTooltip formats defaults and overrides cleanly", () => {
  assert.equal(
    formatComposerOptionsTooltip({
      mode: "auto",
      route: "auto",
      node: "auto",
      hasModels: true,
      hasNodes: false,
    }),
    "Composer options · Model: Auto · Mode: role default"
  );
  assert.equal(
    formatComposerOptionsTooltip({
      mode: "fresh",
      route: "binding:opus",
      node: "gpu-1",
      hasModels: true,
      hasNodes: true,
    }),
    "Composer options · Model: opus · Mode: fresh · Node: gpu-1"
  );
  assert.equal(
    formatComposerOptionsTooltip({
      mode: "continue",
      route: "auto",
      node: "local",
      hasModels: false,
      hasNodes: true,
    }),
    "Composer options · Mode: continue · Node: local"
  );
});
