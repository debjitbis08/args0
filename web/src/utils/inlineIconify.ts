/**
 * Build-time transform helpers that inline `@iconify-solid/*` CSS `d: path(...)`
 * rules onto `<svg>` elements so icons render without CSS `d` support (iOS/Safari)
 * and without runtime fetches to `api.iconify.design` (blocked by `WORKBENCH_CSP`).
 */

const ICONIFY_SOLID_COMPONENT_RE =
  /\/@iconify-solid\/[^/]+\/components\/.+\.jsx$/;
const CSS_IMPORT_RE = /import\s+(['"])(\.\.?\/[^'"]+\.css)\1\s*;?/g;
const CSS_RULE_RE = /\.([A-Za-z0-9_-]+)\s*\{([^}]*)\}/g;
const CSS_PATH_RE = /^path\(\s*(?:"([^"]*)"|'([^']*)')\s*\)$/;
const CSS_PROP_RE = /^[a-z][a-z0-9-]*$/;
const VIEWBOX_RE = /const\s+viewBox\s*=\s*(\{[^}]+\})\s*;/;
const CONTENT_RE = /const\s+content\s*=\s*`([^`]*)`\s*;/;
const SVG_TAG_RE = /<([a-zA-Z][\w:-]*)(\s[^>]*?)?(\/?)>/g;
const ATTR_RE = /([a-zA-Z_:][\w:.-]*)\s*=\s*(?:"([^"]*)"|'([^']*)')/g;
const DIM_RE = /^(-?\d+(?:\.\d+)?|\.\d+)([a-z%]*)$/i;
const LEFTOVER_CSS_PATH_RE = /\bd\s*:\s*path\s*\(/i;

interface IconViewBox {
  left?: number;
  top?: number;
  width: number;
  height: number;
}

function escapeAttrValue(value: string): string {
  return value
    .replaceAll("&", "&amp;")
    .replaceAll('"', "&quot;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

/** Returns true for module IDs pointing at `@iconify-solid/*` component `.jsx` files. */
export function isIconifySolidComponentId(id: string): boolean {
  const clean = id.split("?", 1)[0].replaceAll("\\", "/");
  return ICONIFY_SOLID_COMPONENT_RE.test(clean);
}

/** Extracts side-effect relative `.css` import specifiers in source order. */
export function extractIconifyCssImports(source: string): string[] {
  const out: string[] = [];
  for (const match of source.matchAll(CSS_IMPORT_RE)) {
    out.push(match[2]);
  }
  return out;
}

/** Parses simple `.class { prop: val; }` rules from `@iconify-solid` CSS files. */
export function parseIconifyCssRules(
  css: string,
  sourceLabel = "<css>"
): Map<string, Record<string, string>> {
  const stripped = css.replace(/\/\*[\s\S]*?\*\//g, "");
  const rules = new Map<string, Record<string, string>>();
  let cursor = 0;

  for (const match of stripped.matchAll(CSS_RULE_RE)) {
    const start = match.index ?? 0;
    const gap = stripped.slice(cursor, start).trim();
    if (gap.length > 0) {
      throw new Error(
        `Unsupported CSS outside simple class rule in ${sourceLabel}: ${gap}`
      );
    }
    cursor = start + match[0].length;

    const className = match[1];
    const body = match[2];
    if (body.includes("{")) {
      throw new Error(`Nested CSS block is unsupported in ${sourceLabel}`);
    }

    const attrs = rules.get(className) ?? {};
    for (const rawDecl of body.split(";")) {
      const decl = rawDecl.trim();
      if (!decl) continue;
      const colonIdx = decl.indexOf(":");
      if (colonIdx === -1) {
        throw new Error(
          `Invalid CSS declaration in ${sourceLabel} (.${className}): ${decl}`
        );
      }
      const prop = decl.slice(0, colonIdx).trim().toLowerCase();
      const val = decl.slice(colonIdx + 1).trim();

      if (prop === "d") {
        const pathMatch = CSS_PATH_RE.exec(val);
        if (!pathMatch) {
          throw new Error(
            `Unsupported CSS d value in ${sourceLabel} (.${className}): ${val}`
          );
        }
        attrs.d = pathMatch[1] ?? pathMatch[2] ?? "";
      } else {
        if (!CSS_PROP_RE.test(prop)) {
          throw new Error(
            `Unsupported CSS property in ${sourceLabel} (.${className}): ${prop}`
          );
        }
        attrs[prop] = val;
      }
    }
    rules.set(className, attrs);
  }

  const trailing = stripped.slice(cursor).trim();
  if (trailing.length > 0) {
    throw new Error(
      `Unsupported CSS outside simple class rule in ${sourceLabel}: ${trailing}`
    );
  }

  return rules;
}

/** Scales an SVG dimension while preserving CSS units (matches `@iconify/css-solid`). */
export function scaleSvgDimension(
  value: string | number,
  ratio: number
): string | number {
  if (typeof value === "number") {
    return +(value * ratio).toFixed(2);
  }
  const m = DIM_RE.exec(value.trim());
  if (!m) return value;
  return `${+(parseFloat(m[1]) * ratio).toFixed(2)}${m[2]}`;
}

function parseViewBox(source: string, label: string): IconViewBox {
  const match = VIEWBOX_RE.exec(source);
  if (!match) {
    throw new Error(`Missing viewBox declaration in ${label}`);
  }
  const parsed = JSON.parse(match[1]) as Partial<IconViewBox>;
  const { width, height, left = 0, top = 0 } = parsed;
  if (
    typeof width !== "number" ||
    !Number.isFinite(width) ||
    width <= 0 ||
    typeof height !== "number" ||
    !Number.isFinite(height) ||
    height <= 0 ||
    typeof left !== "number" ||
    !Number.isFinite(left) ||
    typeof top !== "number" ||
    !Number.isFinite(top)
  ) {
    throw new Error(`Invalid viewBox values in ${label}: ${match[1]}`);
  }
  return { left, top, width, height };
}

function inlineSvgContent(
  content: string,
  rules: ReadonlyMap<string, Record<string, string>>,
  label: string
): string {
  const inlined = content.replace(
    SVG_TAG_RE,
    (fullMatch, tagName: string, rawAttrs: string | undefined, slash: string) => {
      if (!rawAttrs) return fullMatch;

      let classMatch: { start: number; end: number; value: string } | null = null;
      const existingNames = new Set<string>();

      for (const attr of rawAttrs.matchAll(ATTR_RE)) {
        const name = attr[1].toLowerCase();
        const value = attr[2] ?? attr[3] ?? "";
        if (name === "class") {
          classMatch = {
            start: attr.index ?? 0,
            end: (attr.index ?? 0) + attr[0].length,
            value,
          };
        } else {
          existingNames.add(name);
        }
      }

      if (!classMatch) return fullMatch;

      const merged: Record<string, string> = {};
      const classNames = classMatch.value.split(/\s+/).filter(Boolean);
      for (const className of classNames) {
        const classAttrs = rules.get(className);
        if (!classAttrs) {
          throw new Error(`Unknown CSS class .${className} in ${label}`);
        }
        Object.assign(merged, classAttrs);
      }

      const emitted: string[] = [];
      for (const [prop, val] of Object.entries(merged)) {
        if (existingNames.has(prop)) continue;
        emitted.push(`${prop}="${escapeAttrValue(val)}"`);
      }

      const nextAttrs =
        rawAttrs.slice(0, classMatch.start) +
        emitted.join(" ") +
        rawAttrs.slice(classMatch.end);
      const normalizedAttrs = nextAttrs.replace(/\s{2,}/g, " ").trimEnd();
      return `<${tagName}${normalizedAttrs}${slash}>`;
    }
  );

  if (inlined.includes("{") || inlined.includes("}")) {
    throw new Error(`Unexpected brace in inlined SVG content in ${label}`);
  }
  if (LEFTOVER_CSS_PATH_RE.test(inlined)) {
    throw new Error(`Unexpected CSS d: path() remaining in ${label}`);
  }
  return inlined;
}

/**
 * Rewrites an `@iconify-solid/*` JSX component into a self-contained Solid `<svg>`
 * component with all CSS path/presentation declarations inlined.
 */
export function inlineIconifyComponent(
  source: string,
  cssByImport: ReadonlyMap<string, string>,
  id = "<iconify component>"
): string {
  const viewBox = parseViewBox(source, id);
  const contentMatch = CONTENT_RE.exec(source);
  if (!contentMatch) {
    throw new Error(`Missing content template in ${id}`);
  }

  const combinedRules = new Map<string, Record<string, string>>();
  for (const specifier of extractIconifyCssImports(source)) {
    const css = cssByImport.get(specifier);
    if (css === undefined) {
      throw new Error(`Missing CSS source for import "${specifier}" in ${id}`);
    }
    const parsed = parseIconifyCssRules(css, `${id} -> ${specifier}`);
    for (const [className, attrs] of parsed) {
      combinedRules.set(className, {
        ...(combinedRules.get(className) ?? {}),
        ...attrs,
      });
    }
  }

  const inlinedContent = inlineSvgContent(contentMatch[1], combinedRules, id);
  const viewBoxStr = `${viewBox.left ?? 0} ${viewBox.top ?? 0} ${viewBox.width} ${viewBox.height}`;
  const ratio = viewBox.width / viewBox.height;

  // Emit plain JS/JSX: vite-plugin-solid parses `.jsx` without the TS Babel plugin.
  if (ratio === 1) {
    return `import { splitProps } from "solid-js";

function Component(props) {
  const [local, others] = splitProps(props, ["width", "height"]);
  return (
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="${viewBoxStr}" width={local.width || local.height || undefined} height={local.height || local.width || undefined} {...others}>
      ${inlinedContent}
    </svg>
  );
}

export default Component;
`;
  }

  return `import { splitProps } from "solid-js";

function scaleDim(value, ratio) {
  if (typeof value === "number") return +(value * ratio).toFixed(2);
  const m = /^(-?\\d+(?:\\.\\d+)?|\\.\\d+)([a-z%]*)$/i.exec(value.trim());
  return m ? \`\${+(parseFloat(m[1]) * ratio).toFixed(2)}\${m[2]}\` : value;
}

function Component(props) {
  const [local, others] = splitProps(props, ["width", "height"]);
  return (
    <svg xmlns="http://www.w3.org/2000/svg" viewBox="${viewBoxStr}" width={local.width || (local.height ? scaleDim(local.height, ${ratio}) : undefined)} height={local.height || (local.width ? scaleDim(local.width, ${1 / ratio}) : undefined)} {...others}>
      ${inlinedContent}
    </svg>
  );
}

export default Component;
`;
}
