import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  effectiveRoleBindings,
  formatBindingBadge,
  formatRoutingTooltip,
  parseComposerRouteValue,
  seedModelPoolFromRole,
} from "../src/utils/roleRouting";
import type { Role } from "../src/types";

const baseRole: Role = {
  name: "Coder",
  provider: "codex",
  model: "gpt-6.3-astra",
  role_class: "worker",
  default_mode: "continue",
  git_policy: "review-gated",
  kernel_access: false,
  want_verdict: false,
  standing_discipline: "",
};

describe("roleRouting helpers", () => {
  it("synthesizes default binding for legacy roles and seeds model pool", () => {
    const eff = effectiveRoleBindings(baseRole);
    assert.equal(eff.length, 1);
    assert.equal(eff[0].id, "default");
    assert.equal(eff[0].tier, "standard");

    const seeded = seedModelPoolFromRole(baseRole);
    assert.equal(seeded.length, 1);
    assert.equal(seeded[0].id, "gpt-6-3-astra");
    assert.equal(seeded[0].provider, "codex");
  });

  it("formats binding badges and routing tooltips", () => {
    assert.equal(formatBindingBadge("hydrogen", "light"), "hydrogen · light");
    assert.equal(formatBindingBadge("opus", null), "opus");
    assert.equal(formatBindingBadge(null, "heavy"), null);
    assert.equal(
      formatRoutingTooltip("cross-family-review", ["No claude peer; using gemini"]),
      "Selection: cross-family-review\nNo claude peer; using gemini"
    );
  });

  it("parses composer route selector values", () => {
    assert.deepEqual(parseComposerRouteValue("auto"), {});
    assert.deepEqual(parseComposerRouteValue("tier:light"), { tier: "light" });
    assert.deepEqual(parseComposerRouteValue("tier:heavy"), { tier: "heavy" });
    assert.deepEqual(parseComposerRouteValue("binding:hydrogen"), {
      binding_id: "hydrogen",
    });
  });
});
