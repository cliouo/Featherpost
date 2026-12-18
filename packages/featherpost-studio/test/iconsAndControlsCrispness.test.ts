// @vitest-environment jsdom
import * as ts from "typescript";
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it } from "vitest";

import { Icon } from "../src/app/Icon";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const cwd = ts.sys.getCurrentDirectory().replaceAll("\\", "/").replace(/\/$/, "");
const srcDir = ts.sys.directoryExists(`${cwd}/src`)
  ? `${cwd}/src`
  : `${cwd}/packages/featherpost-studio/src`;

function collectCssFiles(): Record<string, string> {
  const out: Record<string, string> = {};
  const files = ts.sys.readDirectory(srcDir, [".css"], ["node_modules", "dist"]);
  for (const full of files) {
    const content = ts.sys.readFile(full, "utf8");
    if (content === undefined) continue;
    const normalized = full.replaceAll("\\", "/");
    const rel = normalized.startsWith(`${srcDir}/`)
      ? normalized.slice(srcDir.length + 1)
      : normalized;
    out[rel] = content;
  }
  return out;
}

function extractCssStyleRules(css: string): Array<{ selector: string; body: string }> {
  const stripped = css.replace(/\/\*[\s\S]*?\*\//g, "");
  const rules: Array<{ selector: string; body: string }> = [];

  const parseBlock = (input: string) => {
    let i = 0;
    while (i < input.length) {
      while (i < input.length && /\s/.test(input[i]!)) i++;
      if (i >= input.length) break;

      const headerStart = i;
      let braceIdx = -1;
      let semiIdx = -1;
      let quote: string | null = null;
      while (i < input.length) {
        const ch = input[i]!;
        if (quote) {
          if (ch === "\\" && i + 1 < input.length) {
            i += 2;
            continue;
          }
          if (ch === quote) quote = null;
        } else if (ch === '"' || ch === "'") {
          quote = ch;
        } else if (ch === "{") {
          braceIdx = i;
          break;
        } else if (ch === ";") {
          semiIdx = i;
          break;
        }
        i++;
      }

      if (semiIdx !== -1) {
        i = semiIdx + 1;
        continue;
      }
      if (braceIdx === -1) break;

      const header = input.slice(headerStart, braceIdx).trim();
      let depth = 1;
      const bodyStart = braceIdx + 1;
      i = bodyStart;
      quote = null;
      while (i < input.length && depth > 0) {
        const ch = input[i]!;
        if (quote) {
          if (ch === "\\" && i + 1 < input.length) {
            i += 2;
            continue;
          }
          if (ch === quote) quote = null;
        } else if (ch === '"' || ch === "'") {
          quote = ch;
        } else if (ch === "{") {
          depth++;
        } else if (ch === "}") {
          depth--;
        }
        i++;
      }
      const body = input.slice(bodyStart, i - 1);

      if (header.startsWith("@")) {
        if (/^@(?:media|supports|layer|container|document)\b/i.test(header)) {
          parseBlock(body);
        }
      } else if (header) {
        rules.push({ selector: header, body });
      }
    }
  };

  parseBlock(stripped);
  return rules;
}

const mountedRoots: Array<{ root: Root; el: HTMLElement }> = [];

afterEach(() => {
  while (mountedRoots.length) {
    const item = mountedRoots.pop()!;
    act(() => item.root.unmount());
    item.el.remove();
  }
  document.body.innerHTML = "";
});

describe("PR 3: SVG icon crispness, non-scaling-stroke, icon contrast, checkbox & toast geometry", () => {
  const stylesheets = collectCssFiles();
  const studioCss = stylesheets["studio.css"]!;
  const syncCountCss = stylesheets["sync-count.css"]!;
  const paletteCss = stylesheets["command-palette.css"]!;
  const searchFiltersCss = stylesheets["search-filters.css"]!;
  const settingsCss = stylesheets["settings/settings.css"]!;
  const shortcutHelpCss = stylesheets["shortcut-help.css"]!;
  const activityCss = stylesheets["activity.css"]!;

  it("renders data-icon={name} on Icon.tsx <svg> elements so dot-icons like more can be targeted cleanly", () => {
    const el = document.createElement("div");
    document.body.appendChild(el);
    const root = createRoot(el);
    mountedRoots.push({ root, el });

    act(() => {
      root.render(
        h(
          "div",
          null,
          h(Icon, { name: "more" }),
          h(Icon, { name: "star" }),
          h(Icon, { name: "keyboard" }),
        ),
      );
    });

    const svgs = Array.from(el.querySelectorAll<SVGSVGElement>("svg.icon"));
    expect(svgs).toHaveLength(3);
    expect(svgs.map((s) => s.getAttribute("data-icon"))).toEqual([
      "more",
      "star",
      "keyboard",
    ]);
    for (const svg of svgs) {
      expect(svg.getAttribute("viewBox")).toBe("0 0 24 24");
      expect(svg.getAttribute("aria-hidden")).toBe("true");
      const path = svg.querySelector("path");
      expect(path?.getAttribute("d")).toBeTruthy();
    }
  });

  it("enforces even-pixel dimensions across all SVG icons, brand-feather, status dots, row markers, and icon-buttons", () => {
    const iconOrDotTarget =
      /(?:^|[\s>+~])[^\s>+~]*(?:\.icon(?![\w-])|\.brand-feather(?![\w-])|\.sync-count-spinner(?![\w-])|\.status-dot(?![\w-])|\.row-marker(?![\w-])|\.activity-state::before|\.icon-button(?![\w-]))$/;

    const violations: string[] = [];
    for (const [file, css] of Object.entries(stylesheets)) {
      for (const { selector, body } of extractCssStyleRules(css)) {
        const targetsIconOrDot = selector
          .split(",")
          .map((part) => part.trim())
          .some((part) => iconOrDotTarget.test(part));
        if (!targetsIconOrDot) continue;

        for (const match of body.matchAll(/\b(?:width|height)\s*:\s*([0-9]+(?:\.[0-9]+)?)px\b/g)) {
          const raw = match[1]!;
          const num = Number(raw);
          if (raw.includes(".") || num % 2 !== 0) {
            violations.push(`${file} (${selector}): odd/fractional dimension ${match[0]}`);
          }
        }
      }
    }
    expect(violations).toEqual([]);

    // Specific even-pixel targets from PR 3 spec
    expect(studioCss).toMatch(/\.row-extras\s+\.icon\s*\{[^}]*width:\s*12px;[^}]*height:\s*12px;/s);
    expect(studioCss).toMatch(/\.sync-status\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(syncCountCss).toMatch(/\.sync-count\s+\.sync-count-spinner\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(paletteCss).toMatch(/\.palette-trigger\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(searchFiltersCss).toMatch(/\.studio-search\s*>\s*\.search-filter-trigger\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(settingsCss).toMatch(/\.studio-settings\s+\.text-button\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(settingsCss).toMatch(/\.studio-settings\s+\.account-more\s*>\s*button\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(studioCss).toMatch(/\.muted-thread-banner\s+\.icon\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(studioCss).toMatch(/\.side-link\s+\.icon\s*\{[^}]*width:\s*16px;[^}]*height:\s*16px;/s);
    expect(studioCss).toMatch(/\.reader-actions\s+\.icon\s*\{[^}]*width:\s*16px;[^}]*height:\s*16px;/s);
    expect(studioCss).toMatch(/\.batch-pill-btn\s+\.icon\s*\{[^}]*width:\s*16px;[^}]*height:\s*16px;/s);
    expect(paletteCss).toMatch(/\.command-palette-input-icon\s+\.icon\s*\{[^}]*width:\s*16px;[^}]*height:\s*16px;/s);
    expect(studioCss).toMatch(/\.brand-feather\s*\{[^}]*width:\s*24px;[^}]*height:\s*24px;/s);
    expect(studioCss).toMatch(/@media\s*\(max-width:\s*1120px\)\s*\{[\s\S]*?\.brand-feather\s*\{[^}]*width:\s*20px;[^}]*height:\s*20px;/);
    expect(studioCss).toMatch(/\.empty-list\s*>\s*\.icon\s*\{[^}]*width:\s*24px;[^}]*height:\s*24px;/s);
    expect(studioCss).toMatch(/\.reader-empty\s*>\s*\.icon,\s*\.welcome-studio\s*>\s*\.icon\s*\{[^}]*width:\s*36px;[^}]*height:\s*36px;[^}]*stroke-width:\s*1\.5;/s);
    expect(studioCss).toMatch(/\.icon-button\s*\{[^}]*width:\s*28px;[^}]*height:\s*28px;/s);

    // Uniform 6×6px status/unread/activity dots
    expect(settingsCss).toMatch(/\.studio-settings\s+\.status-dot\s*\{[^}]*width:\s*6px;\s*height:\s*6px;/);
    expect(activityCss).toMatch(/\.studio-activity\s+\.activity-state::before\s*\{[^}]*width:\s*6px;\s*height:\s*6px;/);
    expect(studioCss).toMatch(/\.row-marker\s*\{[^}]*left:\s*9px;[^}]*top:\s*15px;[^}]*width:\s*6px;[^}]*height:\s*6px;/s);
  });

  it("applies vector-effect: non-scaling-stroke directly to <path>, enforces >=1.25px graded strokes, thickens more dots, and preserves star fills", () => {
    expect(studioCss).toMatch(
      /\.icon\s+path,\s*\.brand-feather\s+path\s*\{[^}]*vector-effect:\s*non-scaling-stroke;/s,
    );
    expect(studioCss).toMatch(
      /\.icon\[data-icon="more"\],\s*\.icon\[data-icon="more"\]\s+path\s*\{[^}]*stroke-width:\s*2;/s,
    );

    // Ensure .icon path does NOT override fill: none, and star fill rules remain intact
    const pathRule = /\.icon\s+path,\s*\.brand-feather\s+path\s*\{([^}]*)\}/s.exec(studioCss)?.[1] ?? "";
    expect(pathRule).not.toMatch(/\bfill\s*:/);
    expect(studioCss).toMatch(/\.icon-button\.starred\s+\.icon\s*\{[^}]*fill:\s*var\(--studio-tint\);/s);
    expect(studioCss).toMatch(/\.batch-pill-btn\[aria-pressed="true"\]\s+\.icon\s*\{[^}]*fill:\s*currentColor;/s);

    // Every explicit stroke-width across all Studio CSS files must be >= 1.25
    const subpixelStrokes: string[] = [];
    for (const [file, css] of Object.entries(stylesheets)) {
      const stripped = css.replace(/\/\*[\s\S]*?\*\//g, "");
      for (const match of stripped.matchAll(/stroke-width\s*:\s*([0-9]+(?:\.[0-9]+)?)\b/g)) {
        const value = Number(match[1]!);
        if (value < 1.25) {
          subpixelStrokes.push(`${file}: stroke-width ${match[1]}`);
        }
      }
    }
    expect(subpixelStrokes).toEqual([]);

    // Graded stroke widths on 12px (1.25) and 14px (1.4) icons
    expect(studioCss).toMatch(/\.row-extras\s+\.icon\s*\{[^}]*stroke-width:\s*1\.25;/s);
    expect(studioCss).toMatch(/\.account-filter\s+\.icon\s*\{[^}]*stroke-width:\s*1\.25;/s);
    expect(settingsCss).toMatch(/\.studio-account-manage\s+\.icon\s*\{[^}]*stroke-width:\s*1\.25;/);
    expect(studioCss).toMatch(/\.studio-search\s+\.icon\s*\{[^}]*stroke-width:\s*1\.4;/s);
    expect(studioCss).toMatch(/\.folder-link\s*>\s*\.icon\s*\{[^}]*stroke-width:\s*1\.4;/s);
    expect(syncCountCss).toMatch(/\.sync-count\s+\.sync-count-spinner\s*\{[^}]*stroke-width:\s*1\.4;/s);
    expect(activityCss).toMatch(/\.studio-activity\s+\.activity-refresh\s+\.icon\s*\{[^}]*stroke-width:\s*1\.4;/);
    expect(shortcutHelpCss).toMatch(/\.studio-appearance-shortcuts\s+\.secondary\s+\.icon\s*\{[^}]*stroke-width:\s*1\.4;/s);
  });

  it("lifts interactive and navigation icon defaults to --studio-secondary while keeping .row-extras calm at --studio-muted", () => {
    expect(studioCss).toMatch(/\.studio-search\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(studioCss).toMatch(/\.side-link\s+\.icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(studioCss).toMatch(/\.folder-link\s*>\s*\.icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(studioCss).toMatch(/\.icon-button\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(studioCss).toMatch(/\.attachment-preview-button\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(paletteCss).toMatch(/\.palette-trigger\s+\.icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(paletteCss).toMatch(/\.command-palette-input-icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(paletteCss).toMatch(/\.command-palette-item-icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(paletteCss).toMatch(/\.command-palette-fallback-icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(searchFiltersCss).toMatch(/\.studio-search\s*>\s*\.search-filter-trigger\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);
    expect(settingsCss).toMatch(/\.studio-settings\s+\.account-more\s*>\s*button\s*\{[^}]*color:\s*var\(--studio-secondary\);/);
    expect(shortcutHelpCss).toMatch(/\.studio-appearance-shortcuts\s+\.secondary\s+\.icon\s*\{[^}]*color:\s*var\(--studio-secondary\);/s);

    // Trailing row metadata stays calm at --studio-muted
    expect(studioCss).toMatch(/\.row-extras\s*\{[^}]*color:\s*var\(--studio-muted\);/s);
  });

  it("uses integer 1px border, 4px radius, 12×12 indicator SVG, and 24×24px hit target on .studio-checkbox", () => {
    expect(studioCss).toMatch(
      /\.studio-checkbox\s*\{[^}]*width:\s*14px;[^}]*height:\s*14px;[^}]*border:\s*1px solid var\(--studio-muted\);[^}]*border-radius:\s*4px;/s,
    );
    expect(studioCss).toMatch(
      /\.studio-checkbox-indicator\s+svg\s*\{[^}]*width:\s*12px;[^}]*height:\s*12px;/s,
    );
    expect(studioCss).toMatch(/\.row-check::after\s*\{[^}]*inset:\s*-6px;/s);
  });

  it("centers .toast on integer pixels without translate(-50%), wraps long unbroken tokens, and releases GPU layer on .toast.show", () => {
    const toastRule = /(?:^|\n)\.toast\s*\{([^}]*)\}/s.exec(studioCss)?.[1] ?? "";
    expect(toastRule).toContain("position: fixed;");
    expect(toastRule).toContain("inset: auto 16px 24px 16px;");
    expect(toastRule).toContain("width: fit-content;");
    expect(toastRule).toContain("max-width: min(560px, calc(100vw - 32px));");
    expect(toastRule).toContain("margin: 0 auto;");
    expect(toastRule).toContain("overflow-wrap: anywhere;");
    expect(toastRule).toContain("border: 1px solid rgba(255, 255, 255, 0.08);");
    expect(toastRule).toContain("transform: translateY(8px);");
    expect(toastRule).toContain("background: #1f2128;");
    expect(toastRule).toContain("color: #ffffff;");
    expect(toastRule).toContain("-webkit-font-smoothing: antialiased;");
    expect(toastRule).not.toContain("translate(-50%");

    const darkToastRule =
      /:root\[data-studio-theme="dark"\]\s+\.toast\s*\{([^}]*)\}/s.exec(studioCss)?.[1] ?? "";
    expect(darkToastRule).toContain("background: #30333e;");
    expect(darkToastRule).toContain("color: #f4f5f8;");
    expect(darkToastRule).toContain("border-color: rgba(255, 255, 255, 0.12);");
    expect(darkToastRule).not.toContain("-webkit-font-smoothing: auto");

    const showToastRule = /\.toast\.show\s*\{([^}]*)\}/s.exec(studioCss)?.[1] ?? "";
    expect(showToastRule).toContain("opacity: 1;");
    expect(showToastRule).toContain("transform: none;");
    expect(showToastRule).not.toContain("translate(-50%");
  });
});
