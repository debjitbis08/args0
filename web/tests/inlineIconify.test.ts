import assert from "node:assert/strict";
import { readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import {
  extractIconifyCssImports,
  inlineIconifyComponent,
  isIconifySolidComponentId,
  parseIconifyCssRules,
  scaleSvgDimension,
} from "../src/utils/inlineIconify";

const WEB_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

function collectSourceFiles(dir: string): string[] {
  const out: string[] = [];
  for (const entry of readdirSync(dir)) {
    const full = join(dir, entry);
    if (statSync(full).isDirectory()) {
      out.push(...collectSourceFiles(full));
    } else if (/\.[tj]sx?$/.test(entry)) {
      out.push(full);
    }
  }
  return out;
}

test("isIconifySolidComponentId matches @iconify-solid components only", () => {
  assert.equal(
    isIconifySolidComponentId(
      "/repo/web/node_modules/@iconify-solid/mdi/components/a/archive-outline.jsx"
    ),
    true
  );
  assert.equal(
    isIconifySolidComponentId(
      "C:\\repo\\web\\node_modules\\@iconify-solid\\mdi\\components\\f\\forum-outline.jsx?raw"
    ),
    true
  );
  assert.equal(
    isIconifySolidComponentId(
      "/repo/web/node_modules/.pnpm/@iconify-solid+mdi@1.0.4/node_modules/@iconify-solid/mdi/components/c/cog-outline.jsx"
    ),
    true
  );
  assert.equal(
    isIconifySolidComponentId("/repo/web/src/components/FileTree.tsx"),
    false
  );
  assert.equal(
    isIconifySolidComponentId(
      "/repo/web/node_modules/@iconify-solid/mdi/css/x/x7voqjbqh.css"
    ),
    false
  );
});

test("parseIconifyCssRules parses path() and presentation properties and fails closed", () => {
  const rules = parseIconifyCssRules(
    `/* icon css */
    .a1 {
      fill: currentColor;
      d: path("M0 0h24v24H0z");
    }
    .a2 {
      fill-rule: evenodd;
      opacity: 0.5;
      d: path('M1 1h10v10H1z');
    }`,
    "fixture.css"
  );

  assert.deepEqual(rules.get("a1"), {
    fill: "currentColor",
    d: "M0 0h24v24H0z",
  });
  assert.deepEqual(rules.get("a2"), {
    "fill-rule": "evenodd",
    opacity: "0.5",
    d: "M1 1h10v10H1z",
  });

  assert.throws(
    () => parseIconifyCssRules(`.bad { d: "M0 0"; }`, "bad-d.css"),
    /Unsupported CSS d value/
  );
  assert.throws(
    () => parseIconifyCssRules(`.a:hover { fill: red; }`, "pseudo.css"),
    /Unsupported CSS outside simple class rule/
  );
  assert.throws(
    () => parseIconifyCssRules(`@keyframes spin { from {} to {} }`, "kf.css"),
    /Unsupported CSS outside simple class rule/
  );
});

test("inlineIconifyComponent transforms square archive-outline icon cleanly", () => {
  const source = `import { Icon } from '@iconify/css-solid';
import { splitProps } from 'solid-js';
import '../../css/x/x7voqjbqh.css';

const viewBox = {"width":24,"height":24};
const content = \`<path class="x7voqjbqh"/>\`;

/** @param props {{width?: string; height?: string;}} */
function Component(props) {
	const [local, others] = splitProps(props, ["width","height"]);

	return (<Icon width={local.width} height={local.height} viewBox={viewBox} content={content} fallback={"mdi:archive-outline"} {...others} />);
}

export default Component;`;

  const css = `.x7voqjbqh {
  fill: currentColor;
  d: path("M20 21H4V10h2v9h12v-9h2zM3 3h18v6H3z");
}`;

  const output = inlineIconifyComponent(
    source,
    new Map([["../../css/x/x7voqjbqh.css", css]]),
    "archive-outline.jsx"
  );

  assert.match(output, /<svg xmlns="http:\/\/www\.w3\.org\/2000\/svg" viewBox="0 0 24 24"/);
  assert.match(output, /<path fill="currentColor" d="M20 21H4V10h2v9h12v-9h2zM3 3h18v6H3z"\/>/);
  assert.ok(!output.includes("@iconify/css-solid"));
  assert.ok(!output.includes("api.iconify.design"));
  assert.ok(!output.includes("d: path"));
  assert.ok(!output.includes(".css"));
  assert.ok(!output.includes("scaleDim"));
});

test("inlineIconifyComponent supports multi-path, multi-class, and preserves existing attrs", () => {
  const source = `import { Icon } from '@iconify/css-solid';
import '../../css/a.css';
import '../../css/b.css';
const viewBox = {"width":24,"height":24};
const content = \`<path fill="red" class="base p1"/><path class="base p2"/>\`;`;

  const cssByImport = new Map([
    ["../../css/a.css", `.base { fill: currentColor; opacity: 0.8; }`],
    [
      "../../css/b.css",
      `.p1 { d: path("M1 1"); }\n.p2 { d: path("M2 2"); }`,
    ],
  ]);

  const output = inlineIconifyComponent(source, cssByImport, "multi.jsx");
  assert.match(output, /<path fill="red" opacity="0\.8" d="M1 1"\/>/);
  assert.match(output, /<path fill="currentColor" opacity="0\.8" d="M2 2"\/>/);
});

test("inlineIconifyComponent handles non-square viewBox with left/top and scaleDim", () => {
  assert.equal(scaleSvgDimension(16, 1.5), 24);
  assert.equal(scaleSvgDimension("1em", 2), "2em");
  assert.equal(scaleSvgDimension("auto", 2), "auto");

  const source = `import { Icon } from '@iconify/css-solid';
import '../../css/wide.css';
const viewBox = {"left":2,"top":4,"width":32,"height":16};
const content = \`<path class="wide"/>\`;`;
  const cssByImport = new Map([
    ["../../css/wide.css", `.wide { fill: currentColor; d: path("M2 4h32v16H2z"); }`],
  ]);

  const output = inlineIconifyComponent(source, cssByImport, "wide.jsx");
  assert.match(output, /viewBox="2 4 32 16"/);
  assert.match(output, /function scaleDim\(value, ratio\)/);
  assert.match(output, /scaleDim\(local\.height, 2\)/);
  assert.match(output, /scaleDim\(local\.width, 0\.5\)/);
});

test("inlineIconifyComponent fails closed on missing class, CSS, viewBox, or content", () => {
  const base = `import '../../css/x.css';
const viewBox = {"width":24,"height":24};
const content = \`<path class="missing"/>\`;`;

  assert.throws(
    () => inlineIconifyComponent(base, new Map(), "missing-css.jsx"),
    /Missing CSS source/
  );
  assert.throws(
    () =>
      inlineIconifyComponent(
        base,
        new Map([["../../css/x.css", `.other { d: path("M0 0"); }`]]),
        "missing-class.jsx"
      ),
    /Unknown CSS class \.missing/
  );
  assert.throws(
    () =>
      inlineIconifyComponent(
        `const content = \`<path/>\`;`,
        new Map(),
        "missing-vb.jsx"
      ),
    /Missing viewBox/
  );
  assert.throws(
    () =>
      inlineIconifyComponent(
        `const viewBox = {"width":24,"height":24};`,
        new Map(),
        "missing-content.jsx"
      ),
    /Missing content/
  );
});

test("every @iconify-solid/mdi icon imported by web/src inlines cleanly", () => {
  const srcFiles = collectSourceFiles(join(WEB_ROOT, "src"));
  const iconNames = new Set<string>();
  const importRe = /from\s+["']@iconify-solid\/mdi\/([^"']+)["']/g;

  for (const file of srcFiles) {
    const content = readFileSync(file, "utf8");
    for (const match of content.matchAll(importRe)) {
      iconNames.add(match[1]);
    }
  }

  assert.ok(iconNames.size > 0, "expected at least one @iconify-solid/mdi import");

  const pkgDir = join(WEB_ROOT, "node_modules", "@iconify-solid", "mdi");
  const pkgJson = JSON.parse(readFileSync(join(pkgDir, "package.json"), "utf8")) as {
    exports: Record<string, { default?: string } | string>;
  };

  for (const iconName of [...iconNames].sort()) {
    const exp = pkgJson.exports[`./${iconName}`];
    const rel =
      typeof exp === "string"
        ? exp
        : exp?.default ?? `./components/${iconName[0]}/${iconName}.jsx`;
    const jsxPath = resolve(pkgDir, rel);
    const jsxSource = readFileSync(jsxPath, "utf8");

    const cssByImport = new Map<string, string>();
    for (const specifier of extractIconifyCssImports(jsxSource)) {
      const cssPath = resolve(dirname(jsxPath), specifier);
      cssByImport.set(specifier, readFileSync(cssPath, "utf8"));
    }

    const output = inlineIconifyComponent(jsxSource, cssByImport, jsxPath);
    assert.match(output, /\bd="[^"]+"/, `${iconName} should inline a path d attribute`);
    assert.ok(!output.includes("@iconify/css-solid"), `${iconName} leaked @iconify/css-solid`);
    assert.ok(!output.includes("api.iconify.design"), `${iconName} leaked api.iconify.design`);
    assert.ok(!/\bd\s*:\s*path\s*\(/i.test(output), `${iconName} leaked CSS d: path()`);
  }
});
