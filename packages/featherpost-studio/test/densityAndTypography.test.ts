// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { m } from "@featherpost/i18n/messages";
import * as ts from "typescript";
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { Studio } from "../src/Shell";
import { Workspace } from "../src/Workspace";
import { ComposeController } from "../src/compose/controller";
import { Host } from "../src/host/host";
import { MailboxController } from "../src/mailbox/controller";
import { DocumentController } from "../src/mailbox/document";
import { computeAnchoredScrollTop } from "../src/mailbox/listScroll";
import {
  COMPACT_ROW_HEIGHT,
  DEFAULT_GROUP_HEIGHT,
  DEFAULT_ROW_HEIGHT,
  computeVirtualLayout,
} from "../src/mailbox/virtualList";
import { MAIL } from "../src/views";
import type { UiSummary } from "../src/bridge/types";
import { FakeBridge, flush, folder, online, summary } from "./fakeBridge";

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

type ResizeCallback = (entries: Array<{ contentRect: { width: number; height: number } }>) => void;
const activeResizeObservers: Array<{
  callback: ResizeCallback;
  targets: Set<Element>;
}> = [];

function notifyResize(target: Element, width = 360, height = 600) {
  for (const obs of activeResizeObservers) {
    if (obs.targets.has(target)) {
      act(() => {
        obs.callback([{ contentRect: { width, height } }]);
      });
    }
  }
}

beforeAll(() => {
  globalThis.ResizeObserver = class MockResizeObserver {
    private readonly entry: { callback: ResizeCallback; targets: Set<Element> };
    constructor(callback: ResizeCallback) {
      this.entry = { callback, targets: new Set() };
      activeResizeObservers.push(this.entry);
    }
    observe(target: Element) {
      this.entry.targets.add(target);
    }
    unobserve(target: Element) {
      this.entry.targets.delete(target);
    }
    disconnect() {
      this.entry.targets.clear();
      const idx = activeResizeObservers.indexOf(this.entry);
      if (idx >= 0) activeResizeObservers.splice(idx, 1);
    }
  } as unknown as typeof ResizeObserver;
});

const mountedRoots: Array<{ root: Root; el: HTMLElement }> = [];
const cleanups: Array<() => void> = [];
let offsetHeightDescriptor: PropertyDescriptor | undefined;

async function setupStudioWithRows(
  rows: UiSummary[],
  opts?: { initialDensity?: "comfortable" | "compact" },
) {
  const bridge = new FakeBridge();
  bridge.folders = async (account) => [
    { ...folder("INBOX", "inbox", 3), account },
    { ...folder("Archive", "archive"), account },
  ];
  bridge.mailbox.query = async () => ({
    messages: rows,
    total: rows.length,
    has_more: false,
  });

  const host = new Host(bridge);
  if (opts?.initialDensity) {
    host.setPreferences({
      ...host.state.getSnapshot().preferences,
      density: opts.initialDensity,
    });
  }
  const mailbox = new MailboxController(bridge);
  const documents = new DocumentController(bridge);
  const composer = new ComposeController(bridge.compose, () => {}, () => {});

  host.registerBuiltin({
    moduleId: "maild.mailbox",
    apiVersion: 1,
    title: "Mail",
    views: [
      {
        id: MAIL,
        title: "Mail",
        role: "mailbox",
        render: () =>
          h(Workspace, {
            host,
            controller: mailbox,
            documents,
            composer,
            setup: () => {},
          }),
      },
    ],
  });
  host.registerBuiltin({
    moduleId: "maild.settings",
    apiVersion: 1,
    title: "Settings",
    views: [
      {
        id: "maild.settings.page",
        title: "Settings",
        role: "settings",
        render: () => h("div", null, "Settings"),
      },
    ],
  });
  host.finishAssembly();
  host.state.patch({ snapshot: online });

  mailbox.acceptSnapshot(online);
  await flush();

  cleanups.push(() => {
    mailbox.stop();
    documents.stop();
    host.stop();
  });

  const el = document.createElement("div");
  document.body.appendChild(el);
  const root = createRoot(el);
  act(() => {
    root.render(
      h(Studio, {
        host,
        mailbox,
        composer,
        setup: () => {},
        manageAccounts: () => {},
      }),
    );
  });
  mountedRoots.push({ root, el });
  return { host, mailbox, documents, composer, container: el };
}

function makeRows(count: number): UiSummary[] {
  const nowSecs = Math.floor(Date.now() / 1000);
  return Array.from({ length: count }, (_, i) => ({
    ...summary("INBOX", String(count - i), `Message #${i}`),
    sender: `Sender ${i} <sender${i}@example.test>`,
    snippet: `Snippet preview for message ${i}`,
    sort_at: nowSecs - i * 10,
    received_at: nowSecs - i * 10,
    date_at: nowSecs - i * 10,
    seen: i % 2 === 0,
  }));
}

function installDynamicRowHeightMock(opts: {
  isHidden: () => boolean;
  compactHeight?: () => number;
  comfortableHeight?: () => number;
  groupHeight?: () => number;
}) {
  offsetHeightDescriptor = Object.getOwnPropertyDescriptor(
    HTMLElement.prototype,
    "offsetHeight",
  );
  Object.defineProperty(HTMLElement.prototype, "offsetHeight", {
    configurable: true,
    get(this: HTMLElement) {
      if (opts.isHidden()) return 0;
      if (this.classList.contains("message-row")) {
        return document.documentElement.dataset.density === "compact"
          ? (opts.compactHeight?.() ?? COMPACT_ROW_HEIGHT)
          : (opts.comfortableHeight?.() ?? DEFAULT_ROW_HEIGHT);
      }
      if (this.classList.contains("date-group")) {
        return opts.groupHeight?.() ?? DEFAULT_GROUP_HEIGHT;
      }
      return 0;
    },
  });
}

afterEach(() => {
  while (mountedRoots.length) {
    const item = mountedRoots.pop()!;
    act(() => item.root.unmount());
    item.el.remove();
  }
  while (cleanups.length) cleanups.pop()!();
  activeResizeObservers.length = 0;
  if (offsetHeightDescriptor) {
    Object.defineProperty(
      HTMLElement.prototype,
      "offsetHeight",
      offsetHeightDescriptor,
    );
    offsetHeightDescriptor = undefined;
  } else {
    delete (HTMLElement.prototype as { offsetHeight?: number }).offsetHeight;
  }
  delete document.documentElement.dataset.density;
  delete document.documentElement.dataset.theme;
  delete document.documentElement.dataset.studioTheme;
  applyEffectiveLocales([]);
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

describe("PR 2: Live density switch sync (Shell useLayoutEffect + Workspace anchoring)", () => {
  it("syncs data-density before Workspace measures offsetHeight and preserves first visible row + proportional offset across comfortable <-> compact", async () => {
    let hidden = false;
    installDynamicRowHeightMock({ isHidden: () => hidden });

    const rows = makeRows(250);
    const { host, container } = await setupStudioWithRows(rows, {
      initialDensity: "comfortable",
    });

    expect(document.documentElement.dataset.density).toBe("comfortable");
    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    Object.defineProperty(scrollEl, "clientHeight", {
      configurable: true,
      get: () => (hidden ? 0 : 600),
    });
    Object.defineProperty(scrollEl, "scrollHeight", {
      configurable: true,
      get: () => {
        const rh =
          document.documentElement.dataset.density === "compact"
            ? COMPACT_ROW_HEIGHT
            : DEFAULT_ROW_HEIGHT;
        return rows.length * rh + DEFAULT_GROUP_HEIGHT;
      },
    });
    notifyResize(scrollEl, 380, 600);

    // Scroll deep into the list: row 100 top is 24 + 100 * 60 = 6024; +15px = 25% into row 100.
    const deepComfortableTop = DEFAULT_GROUP_HEIGHT + 100 * DEFAULT_ROW_HEIGHT + 15;
    await act(async () => {
      scrollEl.scrollTop = deepComfortableTop;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    expect(container.querySelector('[data-index="100"]')).not.toBeNull();

    // Live density switch: comfortable (60px) -> compact (52px).
    // Parent Shell's useLayoutEffect MUST write data-density="compact" before child
    // Workspace's useVirtualListMetrics measures offsetHeight, so measured rowHeight = 52!
    await act(async () => {
      host.setPreferences({
        ...host.state.getSnapshot().preferences,
        density: "compact",
      });
      await flush();
    });

    expect(document.documentElement.dataset.density).toBe("compact");
    // 15 / 60 = 0.25 -> 0.25 * 52 = 13px into row 100 (24 + 100 * 52 + 13 = 5237).
    const expectedCompactTop =
      DEFAULT_GROUP_HEIGHT + 100 * COMPACT_ROW_HEIGHT + 13;
    expect(scrollEl.scrollTop).toBe(expectedCompactTop);
    expect(container.querySelector('[data-index="100"]')).not.toBeNull();

    // Verify virtual list spacers actually updated to 52px geometry (not stuck at stale 60px).
    const virtualList = container.querySelector<HTMLElement>(".message-virtual-list")!;
    const topPad = Number.parseFloat(virtualList.style.paddingTop);
    const bottomPad = Number.parseFloat(virtualList.style.paddingBottom);
    const mountedCount = container.querySelectorAll(".message-row").length;
    const expectedTotalCompact = rows.length * COMPACT_ROW_HEIGHT + DEFAULT_GROUP_HEIGHT;
    expect(topPad + mountedCount * COMPACT_ROW_HEIGHT + bottomPad).toBe(
      expectedTotalCompact,
    );

    // Round-trip back: compact (52px) -> comfortable (60px) preserves exact row 100 + 15px offset.
    await act(async () => {
      host.setPreferences({
        ...host.state.getSnapshot().preferences,
        density: "comfortable",
      });
      await flush();
    });
    expect(document.documentElement.dataset.density).toBe("comfortable");
    expect(scrollEl.scrollTop).toBe(deepComfortableTop);
    expect(container.querySelector('[data-index="100"]')).not.toBeNull();
  });

  it("re-aligns the same selectedKey when live density growth pushes the selected row out of view, without hijacking off-screen manual scroll", async () => {
    installDynamicRowHeightMock({ isHidden: () => false });

    const rows = makeRows(250);
    const { host, mailbox, container } = await setupStudioWithRows(rows, {
      initialDensity: "compact",
    });

    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    Object.defineProperty(scrollEl, "clientHeight", {
      configurable: true,
      value: 600,
    });
    Object.defineProperty(scrollEl, "scrollHeight", {
      configurable: true,
      get: () => {
        const rh =
          document.documentElement.dataset.density === "compact"
            ? COMPACT_ROW_HEIGHT
            : DEFAULT_ROW_HEIGHT;
        return rows.length * rh + DEFAULT_GROUP_HEIGHT;
      },
    });
    notifyResize(scrollEl, 380, 600);

    // Scroll to row 100 in compact (24 + 100 * 52 = 5224, viewport [5224..5824]).
    // Row 110 is at 5744..5796 — visible near the bottom of the compact viewport!
    const compactRow100Top = DEFAULT_GROUP_HEIGHT + 100 * COMPACT_ROW_HEIGHT;
    await act(async () => {
      scrollEl.scrollTop = compactRow100Top;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    act(() => {
      mailbox.selectMessage(mailbox.state.rows[110]!);
    });
    expect(scrollEl.scrollTop).toBe(compactRow100Top);

    // Switch live compact (52px) -> comfortable (60px) with selectedKey UNCHANGED on row 110.
    // Anchoring row 100 would put scrollTop at 6024 ([6024..6624]), pushing row 110 (6624..6684)
    // completely below the viewport. useVirtualSelectedRowScroll MUST re-align to 6084!
    await act(async () => {
      host.setPreferences({
        ...host.state.getSnapshot().preferences,
        density: "comfortable",
      });
      await flush();
    });
    const row110BottomComfortable =
      DEFAULT_GROUP_HEIGHT + 111 * DEFAULT_ROW_HEIGHT;
    expect(scrollEl.scrollTop).toBe(row110BottomComfortable - 600);

    // Conversely, if the user manually scrolled far away from selected row 110 (down to row 200),
    // switching density preserves row 200 instead of yanking back to off-screen row 110.
    const row200ComfortableTop = DEFAULT_GROUP_HEIGHT + 200 * DEFAULT_ROW_HEIGHT;
    await act(async () => {
      scrollEl.scrollTop = row200ComfortableTop;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    await act(async () => {
      host.setPreferences({
        ...host.state.getSnapshot().preferences,
        density: "compact",
      });
      await flush();
    });
    expect(scrollEl.scrollTop).toBe(
      DEFAULT_GROUP_HEIGHT + 200 * COMPACT_ROW_HEIGHT,
    );
  });

  it("recovers cleanly from hidden-tab / single-column hide -> density switch -> restore without sticking to zero or stale height", async () => {
    let hidden = false;
    let customCompactHeight = COMPACT_ROW_HEIGHT;
    installDynamicRowHeightMock({
      isHidden: () => hidden,
      compactHeight: () => customCompactHeight,
    });

    const rows = makeRows(120);
    const { host, container } = await setupStudioWithRows(rows, {
      initialDensity: "comfortable",
    });

    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    let viewport = 600;
    Object.defineProperty(scrollEl, "clientHeight", {
      configurable: true,
      get: () => (hidden ? 0 : viewport),
    });
    notifyResize(scrollEl, 380, 600);

    // Simulate single-column or background-tab hide: clientHeight & offsetHeight drop to 0.
    hidden = true;
    notifyResize(scrollEl, 0, 0);

    // Switch density while hidden (offsetHeight === 0): falls back to COMPACT_ROW_HEIGHT (52), not stale 60 or 0!
    await act(async () => {
      host.setPreferences({
        ...host.state.getSnapshot().preferences,
        density: "compact",
      });
      await flush();
    });
    const listEl = container.querySelector<HTMLElement>(".message-virtual-list")!;
    const hiddenTotal =
      Number.parseFloat(listEl.style.paddingTop) +
      container.querySelectorAll(".message-row").length * COMPACT_ROW_HEIGHT +
      container.querySelectorAll(".date-group").length * DEFAULT_GROUP_HEIGHT +
      Number.parseFloat(listEl.style.paddingBottom);
    expect(hiddenTotal).toBe(rows.length * COMPACT_ROW_HEIGHT + DEFAULT_GROUP_HEIGHT);

    // Restore visibility with a newly measured height (54px) and larger viewport (720px).
    hidden = false;
    viewport = 720;
    customCompactHeight = 54;
    notifyResize(scrollEl, 380, 720);

    const restoredTotal =
      Number.parseFloat(listEl.style.paddingTop) +
      container.querySelectorAll(".message-row").length * 54 +
      container.querySelectorAll(".date-group").length * DEFAULT_GROUP_HEIGHT +
      Number.parseFloat(listEl.style.paddingBottom);
    expect(restoredTotal).toBe(rows.length * 54 + DEFAULT_GROUP_HEIGHT);
  });

  it("computes anchored scrollTop accurately across date headers, mid-row offsets, and clamping", () => {
    const now = Math.floor(Date.now() / 1000);
    const rows: UiSummary[] = [
      ...Array.from({ length: 10 }, (_, i) => ({
        ...summary("INBOX", `t-${i}`, `Today ${i}`),
        sort_at: now - i,
      })),
      ...Array.from({ length: 40 }, (_, i) => ({
        ...summary("INBOX", `e-${i}`, `Earlier ${i}`),
        sort_at: now - 86400 * 3 - i,
      })),
    ];
    const dayOf = (at: number) => (at > now - 3600 ? "Today" : "Earlier");

    // Scroll to row 20 (past BOTH "Today" and "Earlier" headers: 24 + 24 + 20 * 60 = 1248, +30px = 50% into row 20)
    const oldTop = 2 * DEFAULT_GROUP_HEIGHT + 20 * DEFAULT_ROW_HEIGHT + 30;
    const oldLayout = computeVirtualLayout({
      rows,
      windowStart: 0,
      total: rows.length,
      scrollTop: oldTop,
      viewportHeight: 500,
      rowHeight: DEFAULT_ROW_HEIGHT,
      groupHeight: DEFAULT_GROUP_HEIGHT,
      dayOf,
    });
    const newLayout = computeVirtualLayout({
      rows,
      windowStart: 0,
      total: rows.length,
      scrollTop: oldTop,
      viewportHeight: 500,
      rowHeight: COMPACT_ROW_HEIGHT,
      groupHeight: DEFAULT_GROUP_HEIGHT,
      dayOf,
    });
    expect(oldLayout.visibleGlobalStart).toBe(20);
    const anchored = computeAnchoredScrollTop({
      scrollTop: oldTop,
      oldLayout,
      newLayout,
      windowStart: 0,
      rowCount: rows.length,
      oldRowHeight: DEFAULT_ROW_HEIGHT,
      newRowHeight: COMPACT_ROW_HEIGHT,
      oldGroupHeight: DEFAULT_GROUP_HEIGHT,
      newGroupHeight: DEFAULT_GROUP_HEIGHT,
      viewportHeight: 500,
    });
    // Row 20 top in compact = 2 * 24 + 20 * 52 = 1088; 50% of 52 = 26 -> 1114.
    expect(anchored).toBe(2 * DEFAULT_GROUP_HEIGHT + 20 * COMPACT_ROW_HEIGHT + 26);
  });
});

describe("PR 2: Narrow-window accessible labels & Studio CSS hard-floor/layout invariants", () => {
  it("preserves full accessible aria-labels on collapsible topbar and reader-toolbar controls in both zh-CN and English", async () => {
    const rows = makeRows(3);
    const { mailbox, container } = await setupStudioWithRows(rows);
    act(() => {
      mailbox.selectMessage(mailbox.state.rows[0]!);
    });

    for (const locale of ["zh-CN", "en"] as const) {
      act(() => {
        applyEffectiveLocales([locale]);
      });

      const paletteBtn = container.querySelector<HTMLButtonElement>("button.palette-trigger")!;
      expect(paletteBtn.getAttribute("aria-label")).toBe(m.studio_palette_open());

      const syncBtn = container.querySelector<HTMLButtonElement>("button.sync-status")!;
      expect(syncBtn.getAttribute("aria-label")).toContain(m.studio_sync_status_online());
      expect(syncBtn.getAttribute("aria-label")).toContain(m.studio_sync_now());

      const readerLabelBtns = Array.from(
        container.querySelectorAll<HTMLButtonElement>(".reader-actions button.reader-action-label"),
      );
      expect(readerLabelBtns).toHaveLength(2);
      expect(readerLabelBtns[0]!.getAttribute("aria-label")).toBe(m.studio_reader_archive());
      expect(readerLabelBtns[1]!.getAttribute("aria-label")).toBe(m.studio_reader_move_title());

      const addAccountLabel = container.querySelector<HTMLElement>(".add-account .add-account-label");
      expect(addAccountLabel?.textContent).toBe(m.studio_account_add());
    }
  });

  it("enforces zero <11px visible font sizes, zero fractional font sizes, 60/52/24px list geometry, and anti-overlap grid rules across all Studio CSS", () => {
    const stylesheets = collectCssFiles();
    expect(Object.keys(stylesheets).length).toBeGreaterThanOrEqual(14);

    const violations: string[] = [];
    for (const [file, css] of Object.entries(stylesheets)) {
      const stripped = css.replace(/\/\*[\s\S]*?\*\//g, "");
      for (const match of stripped.matchAll(/font-size\s*:\s*([0-9]+(?:\.[0-9]+)?)px\b/g)) {
        const raw = match[1]!;
        const value = Number(raw);
        if (raw.includes(".")) {
          violations.push(`${file}: fractional font-size ${raw}px`);
        } else if (value < 11) {
          violations.push(`${file}: sub-floor font-size ${raw}px`);
        }
      }
    }
    expect(violations).toEqual([]);

    const studioCss = stylesheets["studio.css"]!;
    const settingsCss = stylesheets["settings/settings.css"]!;
    const navCss = stylesheets["navigation.css"]!;

    // Preserves the intentional font-size: 0 icon-button text hide in Settings accounts list.
    expect(settingsCss).toMatch(/\.account-row\s+\.account-more\s*>\s*button\s*\{[^}]*font-size:\s*0;/);

    // Topbar grid uses minmax(230px, 1fr) + max-content with capped search box,
    // and inline <kbd> shortcut hints hide cleanly at narrow breakpoints.
    expect(studioCss).toMatch(
      /\.studio-topbar\s*\{[^}]*grid-template-columns:\s*var\(--nav-width\)\s+minmax\(230px,\s*1fr\)\s+max-content;/s,
    );
    expect(studioCss).toMatch(/\.studio-search\s*\{[^}]*max-width:\s*460px;/s);
    expect(studioCss).toMatch(/\.studio-search\s+kbd/);
    const paletteCss = stylesheets["command-palette.css"]!;
    expect(paletteCss).toMatch(/\.palette-trigger\s+kbd/);

    // ReadingPane container query + responsive label collapse rules exist.
    expect(studioCss).toMatch(/\.reader-column\s*\{[^}]*container-type:\s*inline-size;/s);
    expect(studioCss).toMatch(/@container\s+reader-pane\s*\(max-width:/);

    // Exact 60/52/24px list geometry + 20px row-top/row-bottom.
    expect(studioCss).toContain("--row-height: 60px;");
    expect(studioCss).toMatch(/:root\[data-density="compact"\]\s*\{[^}]*--row-height:\s*52px;/s);
    expect(studioCss).toMatch(/\.message-row\s*\{[^}]*height:\s*60px;/s);
    expect(studioCss).toMatch(/:root\[data-density="compact"\]\s+\.message-row\s*\{[^}]*height:\s*52px;/s);
    expect(studioCss).toMatch(/\.date-group\s*\{[^}]*height:\s*24px;/s);
    expect(studioCss).toMatch(/\.row-top\s*\{[^}]*height:\s*20px;[^}]*line-height:\s*20px;/s);
    expect(studioCss).toMatch(/\.row-bottom\s*\{[^}]*height:\s*20px;[^}]*line-height:\s*20px;/s);
    expect(studioCss).toMatch(/\.list-footer\s*\{[^}]*height:\s*32px;/s);

    // Expanded grouped account heading has sufficient height for 12px strong + 11px/16px small.
    expect(navCss).toMatch(/\.account-expanded\s+\.account-heading[^{]*\{[^}]*height:\s*54px;/s);
  });
});
