// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { m } from "@featherpost/i18n/messages";
import * as ts from "typescript";
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { Workspace } from "../src/Workspace";
import { ContextMenuHost } from "../src/ContextMenu";
import { StudioActionsContext } from "../src/studioActions";
import { ComposeController } from "../src/compose/controller";
import { Host } from "../src/host/host";
import { BATCH_PILL_NARROW_WIDTH } from "../src/mailbox/Actions";
import { MailboxController, messageKey } from "../src/mailbox/controller";
import { DocumentController } from "../src/mailbox/document";
import {
  DEFAULT_BATCH_PILL_CLEARANCE,
  computeRevealScrollTop,
} from "../src/mailbox/listScroll";
import {
  DEFAULT_GROUP_HEIGHT,
  DEFAULT_ROW_HEIGHT,
} from "../src/mailbox/virtualList";
import { StudioTooltipProvider, Z_INDEX_TOKENS } from "../src/ui";
import type { UiSummary } from "../src/bridge/types";
import type { Receipt } from "../src/mailbox/types";
import {
  FakeBridge,
  deferred,
  flush,
  folder,
  online,
  summary,
} from "./fakeBridge";

(
  globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

const readAsset = (rel: string) =>
  ts.sys.readFile(
    decodeURIComponent(new URL(rel, import.meta.url).pathname).replace(
      /^\/([A-Za-z]:)/,
      "$1",
    ),
  ) ?? "";

const studioCss = readAsset("../src/studio.css");
const tokensCss = readAsset("../src/styles/tokens.css");

type ResizeCallback = (entries: Array<{ contentRect: { width: number } }>) => void;
const activeResizeObservers: Array<{
  callback: ResizeCallback;
  targets: Set<Element>;
}> = [];

function triggerStageResize(stage: Element, width: number) {
  Object.defineProperty(stage, "clientWidth", { value: width, configurable: true });
  for (const obs of activeResizeObservers) {
    if (obs.targets.has(stage)) {
      act(() => {
        obs.callback([{ contentRect: { width } }]);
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

  if (typeof globalThis.PointerEvent === "undefined") {
    class PolyfillPointerEvent extends MouseEvent {
      readonly pointerId: number;
      readonly pointerType: string;
      constructor(type: string, params: PointerEventInit = {}) {
        super(type, params);
        this.pointerId = params.pointerId ?? 1;
        this.pointerType = params.pointerType ?? "mouse";
      }
    }
    globalThis.PointerEvent =
      PolyfillPointerEvent as unknown as typeof PointerEvent;
  }
  if (!Element.prototype.hasPointerCapture) {
    Element.prototype.hasPointerCapture = () => false;
  }
  if (!Element.prototype.setPointerCapture) {
    Element.prototype.setPointerCapture = () => {};
  }
  if (!Element.prototype.releasePointerCapture) {
    Element.prototype.releasePointerCapture = () => {};
  }
  if (!Element.prototype.scrollIntoView) {
    Element.prototype.scrollIntoView = () => {};
  }
});

const mountedRoots: Array<{ root: Root; el: HTMLElement }> = [];
const cleanups: Array<() => void> = [];

async function setupWorkspace(
  rows: UiSummary[],
  opts?: { compat?: typeof online.compat; phase?: typeof online.phase },
) {
  const bridge = new FakeBridge();
  const host = new Host(bridge);
  const controller = new MailboxController(bridge);
  const documents = new DocumentController(bridge);
  const composer = new ComposeController(bridge.compose, () => {}, () => {});
  cleanups.push(() => {
    controller.stop();
    documents.stop();
    host.stop();
  });

  controller.acceptSnapshot({
    ...online,
    phase: opts?.phase ?? "online",
    compat: opts?.compat ?? "compatible",
    accounts: [
      ...online.accounts,
      { account: "other", state: "online", detail: "" },
    ],
  });
  for (const r of bridge.folderRequests) {
    r.d.resolve(
      ["INBOX", "Archive", "Sent", "Trash"].map((name, i) => ({
        ...folder(name, ["inbox", "archive", "sent", "trash"][i]),
        account: r.account,
      })),
    );
  }
  if (bridge.mailbox.queries[0]) {
    bridge.mailbox.queries[0].d.resolve({ messages: rows, total: rows.length });
  }
  await flush();

  const el = document.createElement("div");
  document.body.appendChild(el);
  const root = createRoot(el);
  act(() => {
    root.render(
      h(
        StudioTooltipProvider,
        { delay: 0, closeDelay: 0 },
        h(
          StudioActionsContext.Provider,
          { value: { search: () => {}, copy: () => {} } },
          h(ContextMenuHost, {
            selection: () => [],
            children: h(
              "div",
              { className: "studio" },
              h(Workspace, {
                host,
                controller,
                documents,
                composer,
                setup: () => {},
              }),
            ),
          }),
        ),
      ),
    );
  });
  mountedRoots.push({ root, el });
  return { bridge, host, controller, documents, composer, container: el };
}

function pillButton(container: HTMLElement, action: string): HTMLButtonElement | null {
  return container.querySelector<HTMLButtonElement>(
    `.batch-pill button[data-pill-action="${action}"]`,
  );
}

afterEach(() => {
  while (mountedRoots.length) {
    const item = mountedRoots.pop()!;
    act(() => item.root.unmount());
    item.el.remove();
  }
  while (cleanups.length) cleanups.pop()!();
  activeResizeObservers.length = 0;
  applyEffectiveLocales([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
  document.body.innerHTML = "";
});

describe("BatchActionPill & in-place checkbox multi-select (P1-PR3 / #26)", () => {
  it("scopes the floating pill strictly inside .message-column > .message-list-stage and toggles .is-selecting / .has-batch-pill", async () => {
    const rows = [
      { ...summary("INBOX", "1", "Alpha"), seen: false, flagged: false },
      { ...summary("INBOX", "2", "Beta"), seen: true, flagged: false },
    ];
    const { controller, container } = await setupWorkspace(rows);

    const col = container.querySelector<HTMLElement>(".message-column")!;
    const stage = col.querySelector<HTMLElement>(":scope > .message-list-stage")!;
    const scroll = stage.querySelector<HTMLElement>(":scope > .message-scroll")!;
    expect(stage).not.toBeNull();
    expect(scroll).not.toBeNull();

    // Initially no pill, no .is-selecting, no .has-batch-pill, and no legacy .batch-toolbar
    expect(container.querySelector(".batch-toolbar")).toBeNull();
    expect(container.querySelector(".batch-pill")).toBeNull();
    expect(col.classList.contains("is-selecting")).toBe(false);
    expect(scroll.classList.contains("has-batch-pill")).toBe(false);

    // Check 1 row via @ui-sdk Checkbox
    const checks = Array.from(
      container.querySelectorAll<HTMLButtonElement>('button.row-check[role="checkbox"]'),
    );
    expect(checks).toHaveLength(2);
    act(() => {
      checks[0]!.click();
    });

    const pill = stage.querySelector<HTMLElement>(":scope > .batch-pill")!;
    expect(pill).not.toBeNull();
    expect(pill.getAttribute("role")).toBe("toolbar");
    expect(pill.getAttribute("aria-label")).toBe(m.mailbox_batch_toolbar_label());
    expect(col.classList.contains("is-selecting")).toBe(true);
    expect(scroll.classList.contains("has-batch-pill")).toBe(true);

    const countEl = pill.querySelector<HTMLElement>(".batch-pill-count")!;
    expect(countEl.getAttribute("aria-live")).toBe("polite");
    expect(countEl.textContent).toBe("已选 1 封");

    // Check 2nd row and switch to English to confirm live localization & plural count
    act(() => {
      checks[1]!.click();
    });
    expect(countEl.textContent).toBe("已选 2 封");

    act(() => {
      applyEffectiveLocales(["en"]);
    });
    expect(countEl.textContent).toBe("2 selected");

    // Unchecking all rows removes the pill and classes
    act(() => {
      controller.selectLoaded(false);
    });
    expect(container.querySelector(".batch-pill")).toBeNull();
    expect(col.classList.contains("is-selecting")).toBe(false);
    expect(scroll.classList.contains("has-batch-pill")).toBe(false);
  });

  it("dispatches Mark Read, Mark Unread, Archive, and Delete actions cleanly from the pill", async () => {
    const rows = [
      { ...summary("INBOX", "1", "Unread mail"), seen: false },
      { ...summary("INBOX", "2", "Read mail"), seen: true },
    ];
    const { bridge, controller, container } = await setupWorkspace(rows);

    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    await act(async () => {
      pillButton(container, "mark-read")!.click();
      await flush();
    });
    expect(bridge.mailbox.writes.at(-1)).toMatchObject({
      action: "mark",
      flag: "seen",
      value: true,
      uids: ["1"],
    });

    act(() => {
      controller.toggle(controller.state.rows[1]!);
    });
    await act(async () => {
      pillButton(container, "mark-unread")!.click();
      await flush();
    });
    expect(bridge.mailbox.writes.at(-1)).toMatchObject({
      action: "mark",
      flag: "seen",
      value: false,
      uids: ["2"],
    });

    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    await act(async () => {
      pillButton(container, "archive")!.click();
      await flush();
    });
    expect(bridge.mailbox.writes.at(-1)).toMatchObject({
      action: "move",
      target: "Archive",
      uids: ["1"],
    });

    act(() => {
      controller.toggle(controller.state.rows[1]!);
    });
    const deleteBtn = pillButton(container, "delete")!;
    expect(deleteBtn.classList.contains("batch-pill-danger")).toBe(true);
    act(() => {
      deleteBtn.click();
    });
    expect(document.body.querySelector(".mail-dialog")).not.toBeNull();
  });

  it("keeps BatchOverlays dialogs working at .mail-view level even when checked.length === 0", async () => {
    const rows = [summary("INBOX", "1", "Single message")];
    const { controller, container } = await setupWorkspace(rows);

    act(() => {
      controller.selectMessage(controller.state.rows[0]!);
    });
    expect(controller.state.checked).toHaveLength(0);
    expect(container.querySelector(".batch-pill")).toBeNull();

    act(() => {
      controller.requestAction("delete");
    });
    const dialog = document.body.querySelector<HTMLElement>(".mail-dialog");
    expect(dialog).not.toBeNull();
    expect(dialog!.textContent).toContain("Single message");
  });

  it("implements smart Star/Unstar toggle across unflagged, mixed, all-flagged, and evicted-window rows", async () => {
    const rows = [
      { ...summary("INBOX", "1", "Starred A"), flagged: true },
      { ...summary("INBOX", "2", "Starred B"), flagged: true },
      { ...summary("INBOX", "3", "Plain C"), flagged: false },
    ];
    const { bridge, controller, container } = await setupWorkspace(rows);

    // 1. All checked rows flagged -> Unstar (aria-pressed="true", value: false)
    act(() => {
      controller.toggle(controller.state.rows[0]!);
      controller.toggle(controller.state.rows[1]!);
    });
    const starBtn = pillButton(container, "star")!;
    expect(starBtn.getAttribute("aria-pressed")).toBe("true");
    expect(starBtn.classList.contains("starred")).toBe(true);
    expect(starBtn.getAttribute("aria-label")).toBe(m.mailbox_batch_unstar());

    // 2. Mixed (flagged + unflagged) -> Star (aria-pressed="false", value: true)
    act(() => {
      controller.toggle(controller.state.rows[2]!);
    });
    expect(starBtn.getAttribute("aria-pressed")).toBe("false");
    expect(starBtn.classList.contains("starred")).toBe(false);
    expect(starBtn.getAttribute("aria-label")).toBe(m.mailbox_batch_star());

    // 3. Checked includes an evicted row outside the 1000-row window -> Star (value: true)
    act(() => {
      controller.store.patch({
        checked: [
          { account: "demo", folder: "INBOX", uid: "1" },
          { account: "demo", folder: "INBOX", uid: "evicted-9999" },
        ],
        checkedKeys: new Set([
          messageKey({ account: "demo", folder: "INBOX", uid: "1" }),
          messageKey({ account: "demo", folder: "INBOX", uid: "evicted-9999" }),
        ]),
      });
    });
    expect(starBtn.getAttribute("aria-pressed")).toBe("false");
    expect(starBtn.getAttribute("aria-label")).toBe(m.mailbox_batch_star());

    // 4. Back to only flagged rows -> clicking sends flag: "flagged", value: false
    act(() => {
      controller.selectLoaded(false);
      controller.toggle(controller.state.rows[0]!);
    });
    expect(starBtn.getAttribute("aria-pressed")).toBe("true");
    await act(async () => {
      starBtn.click();
      await flush();
    });
    expect(bridge.mailbox.writes[0]).toMatchObject({
      action: "mark",
      flag: "flagged",
      value: false,
      uids: ["1"],
    });
  });

  it("disables Move upfront for cross-account selections (including evicted rows) and explains why via StudioTooltip", async () => {
    const rows = [
      { ...summary("INBOX", "1", "Demo mail"), account: "demo" },
      { ...summary("INBOX", "2", "Other mail"), account: "other" },
    ];
    const { controller, container } = await setupWorkspace(rows);

    // Same account: Move enabled
    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    let moveBtn = pillButton(container, "move")!;
    expect(moveBtn.disabled).toBe(false);
    expect(moveBtn.getAttribute("aria-disabled")).toBeNull();

    // Cross-account: Move aria-disabled="true" upfront & explains why via StudioTooltip
    act(() => {
      controller.toggle(controller.state.rows[1]!);
    });
    moveBtn = pillButton(container, "move")!;
    expect(moveBtn.disabled).toBe(false);
    expect(moveBtn.getAttribute("aria-disabled")).toBe("true");

    // Hovering Move opens StudioTooltip with cross-account description (roleType="description")
    await act(async () => {
      moveBtn.dispatchEvent(
        new PointerEvent("pointerenter", {
          bubbles: false,
          pointerType: "mouse",
        }),
      );
      await new Promise((resolve) => setTimeout(resolve, 20));
    });
    const openTooltips = Array.from(
      document.body.querySelectorAll<HTMLElement>(
        '[role="tooltip"]:not([hidden])',
      ),
    );
    expect(openTooltips).toHaveLength(1);
    expect(openTooltips[0]!.textContent).toBe(m.mailbox_error_cross_account());
    expect(moveBtn.getAttribute("aria-describedby")).toContain(
      openTooltips[0]!.id,
    );

    // Clicking disabled Move does not call requestAction or open dialog
    const requestSpy = vi.spyOn(controller, "requestAction");
    act(() => {
      moveBtn.click();
    });
    expect(requestSpy).not.toHaveBeenCalled();
    expect(document.body.querySelector(".mail-dialog")).toBeNull();

    // Also works when the second account's identity was evicted outside s.rows
    act(() => {
      controller.store.patch({
        checked: [
          { account: "demo", folder: "INBOX", uid: "1" },
          { account: "evicted-account", folder: "INBOX", uid: "999" },
        ],
        checkedKeys: new Set([
          messageKey({ account: "demo", folder: "INBOX", uid: "1" }),
          messageKey({ account: "evicted-account", folder: "INBOX", uid: "999" }),
        ]),
      });
    });
    expect(pillButton(container, "move")!.getAttribute("aria-disabled")).toBe("true");
  });

  it("enforces unified write-guard on compatBlocksWrites, offline, and busy states", async () => {
    const rows = [summary("INBOX", "1", "Compat test")];
    const { controller, container } = await setupWorkspace(rows, {
      compat: "kernel_outdated",
    });

    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });

    for (const action of ["mark-read", "mark-unread", "star", "archive", "move", "delete"]) {
      expect(pillButton(container, action)!.disabled, `${action} disabled on compat mismatch`).toBe(
        true,
      );
    }
    // Clear selection stays enabled when compat blocks writes
    expect(pillButton(container, "clear")!.disabled).toBe(false);

    // Online + compatible -> write actions enabled
    act(() => {
      controller.acceptSnapshot({
        ...controller.state.snapshot,
        revision: controller.state.snapshot.revision + 1,
        compat: "compatible",
      });
    });
    for (const action of ["mark-read", "mark-unread", "star", "archive", "move", "delete"]) {
      expect(pillButton(container, action)!.disabled, `${action} enabled online+compatible`).toBe(
        false,
      );
    }

    // Offline -> all 6 write actions disabled, Clear stays enabled
    act(() => {
      controller.acceptSnapshot({
        ...controller.state.snapshot,
        revision: controller.state.snapshot.revision + 1,
        phase: "retry_waiting",
      });
    });
    for (const action of ["mark-read", "mark-unread", "star", "archive", "move", "delete"]) {
      expect(pillButton(container, action)!.disabled, `${action} disabled offline`).toBe(true);
    }
    expect(pillButton(container, "clear")!.disabled).toBe(false);

    // Busy -> even Clear Selection is disabled
    act(() => {
      controller.store.patch({ busy: true });
    });
    expect(pillButton(container, "clear")!.disabled).toBe(true);
  });

  it("collapses Move and Delete into the @ui-sdk overflow DropdownMenu in narrow columns", async () => {
    const rows = [
      { ...summary("INBOX", "1", "One"), account: "demo" },
      { ...summary("INBOX", "2", "Two"), account: "other" },
    ];
    const { controller, container } = await setupWorkspace(rows);

    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    const stage = container.querySelector<HTMLElement>(".message-list-stage")!;

    // Wide column (> 340px): Move and Delete inline, no overflow trigger
    triggerStageResize(stage, 420);
    expect(pillButton(container, "move")).not.toBeNull();
    expect(pillButton(container, "delete")).not.toBeNull();
    expect(pillButton(container, "more")).toBeNull();

    // Narrow column (<= 340px): Move and Delete move into overflow menu
    triggerStageResize(stage, BATCH_PILL_NARROW_WIDTH);
    expect(pillButton(container, "move")).toBeNull();
    expect(pillButton(container, "delete")).toBeNull();
    const moreBtn = pillButton(container, "more")!;
    expect(moreBtn).not.toBeNull();

    // Open overflow menu and verify Move & Delete items (and danger tone on Delete)
    act(() => {
      moreBtn.click();
    });
    const menuItems = Array.from(
      document.body.querySelectorAll<HTMLElement>(".batch-pill-overflow-panel [role='menuitem']"),
    );
    expect(menuItems).toHaveLength(2);
    expect(menuItems[0]!.textContent).toContain(m.mailbox_batch_move());
    expect(menuItems[1]!.textContent).toContain(m.mailbox_batch_delete());
    expect(menuItems[1]!.getAttribute("data-tone")).toBe("danger");

    // Cross-account in narrow mode: Move item is disabled and explanation hint is shown
    act(() => {
      controller.toggle(controller.state.rows[1]!);
    });
    const updatedItems = Array.from(
      document.body.querySelectorAll<HTMLElement>(".batch-pill-overflow-panel [role='menuitem']"),
    );
    expect(updatedItems[0]!.getAttribute("aria-disabled")).toBe("true");
    const hint = document.body.querySelector(".batch-pill-overflow-hint");
    expect(hint?.textContent).toBe(m.mailbox_error_cross_account());

    // Resize back to wide -> inline buttons restored
    triggerStageResize(stage, 420);
    expect(pillButton(container, "move")).not.toBeNull();
    expect(pillButton(container, "delete")).not.toBeNull();
    expect(pillButton(container, "more")).toBeNull();
  });

  it("gives Escape priority to clearing checked selection before closing reading pane, and restores focus on unmount", async () => {
    const rows = [
      summary("INBOX", "1", "First"),
      summary("INBOX", "2", "Second"),
    ];
    const { bridge, controller, container } = await setupWorkspace(rows);

    // Open row 0 in reading pane AND check row 1
    act(() => {
      controller.selectMessage(controller.state.rows[0]!);
      controller.toggle(controller.state.rows[1]!);
    });
    expect(controller.state.selected?.uid).toBe("1");
    expect(controller.state.checked).toHaveLength(1);

    // Focus a button inside the floating pill
    const markReadBtn = pillButton(container, "mark-read")!;
    act(() => {
      markReadBtn.focus();
    });
    expect(document.activeElement).toBe(markReadBtn);

    // ArrowRight moves focus inside toolbar (single tab stop)
    act(() => {
      markReadBtn.dispatchEvent(
        new KeyboardEvent("keydown", { key: "ArrowRight", bubbles: true, cancelable: true }),
      );
    });
    expect(document.activeElement).toBe(pillButton(container, "mark-unread"));

    // First Escape: clears selection FIRST, preserves open reading pane, restores focus to list
    act(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
      );
    });
    expect(controller.state.checked).toHaveLength(0);
    expect(controller.state.selected?.uid).toBe("1");
    expect(container.querySelector(".batch-pill")).toBeNull();
    expect(document.activeElement).not.toBe(document.body);
    expect(
      container.querySelector(".message-scroll")!.contains(document.activeElement),
    ).toBe(true);

    // Second Escape: now checked is empty, closes reading pane
    act(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true }),
      );
    });
    expect(controller.state.selected).toBeNull();

    // Clear Selection click while focused inside pill restores focus to list (never document.body)
    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    const clearBtn = pillButton(container, "clear")!;
    act(() => {
      clearBtn.focus();
      clearBtn.click();
    });
    expect(controller.state.checked).toHaveLength(0);
    expect(document.activeElement).not.toBe(document.body);
    expect(
      container.querySelector(".message-scroll")!.contains(document.activeElement),
    ).toBe(true);

    // Async action completion while focused inside pill also restores focus to list (never document.body)
    const receipt = deferred<Receipt>();
    bridge.mailbox.writeHook = () => receipt.promise;
    act(() => {
      controller.toggle(controller.state.rows[0]!);
    });
    const readBtn = pillButton(container, "mark-read")!;
    act(() => {
      readBtn.focus();
      readBtn.click();
    });
    expect(controller.state.busy).toBe(true);
    await act(async () => {
      receipt.resolve({ queued: 1, mode: null });
      await flush();
    });
    expect(controller.state.checked).toHaveLength(0);
    expect(container.querySelector(".batch-pill")).toBeNull();
    expect(document.activeElement).not.toBe(document.body);
    expect(
      container.querySelector(".message-scroll")!.contains(document.activeElement),
    ).toBe(true);
  });

  it("enforces z-index hierarchy, bottom clearance tokens, and exact dot/checkbox alignment in CSS", () => {
    // Z-index hierarchy
    expect(Z_INDEX_TOKENS.floatingBar).toBe(20);
    expect(Z_INDEX_TOKENS.floatingBar).toBeLessThan(Z_INDEX_TOKENS.dialogBackdrop);
    expect(Z_INDEX_TOKENS.floatingBar).toBeLessThan(Z_INDEX_TOKENS.popover);
    expect(Z_INDEX_TOKENS.floatingBar).toBeLessThan(Z_INDEX_TOKENS.tooltip);
    expect(Z_INDEX_TOKENS.floatingBar).toBeLessThan(Z_INDEX_TOKENS.toast);

    // tokens.css definitions
    expect(tokensCss).toContain("--batch-pill-height: 40px;");
    expect(tokensCss).toContain("--batch-pill-offset: 10px;");
    expect(tokensCss).toContain("--batch-pill-clearance: 64px;");
    expect(tokensCss).toContain("--z-floating-bar: 20;");
    expect(tokensCss).toContain("@keyframes fp-pill-in");

    // studio.css alignment: comfortable 60px (59px inner: 8 + 20 + 4 + 20 + 7; .row-top [8, 28] center Y=18)
    // .row-marker (left 9 + 6/2 = 12, top 15 + 6/2 = 18) matches .row-check (left 5 + 14/2 = 12, top 11 + 14/2 = 18);
    // compact 52px (51px inner: 5 + 20 + 2 + 20 + 4; .row-top [5, 25] center Y=15): 12+3=15 vs 8+7=15.
    // With 1px checkbox border, padding box is 12×12px so inset: -6px yields an exact 24×24px hit target.
    expect(studioCss).toMatch(/\.row-marker\s*\{[^}]*left:\s*9px;[^}]*top:\s*15px;[^}]*width:\s*6px;[^}]*height:\s*6px;/s);
    expect(studioCss).toMatch(/\.row-check\s*\{[^}]*left:\s*5px;[^}]*top:\s*11px;[^}]*width:\s*14px;[^}]*height:\s*14px;/s);
    expect(studioCss).toMatch(/\.row-check::after\s*\{[^}]*inset:\s*-6px;/s);
    expect(studioCss).toMatch(/:root\[data-density="compact"\]\s+\.row-marker\s*\{[^}]*top:\s*12px;/s);
    expect(studioCss).toMatch(/:root\[data-density="compact"\]\s+\.row-check\s*\{[^}]*top:\s*8px;/s);
    expect(studioCss).toMatch(/\.message-open\s*\{[^}]*padding:\s*8px[^;]*7px 24px;/s);

    // .message-list-stage has NO overflow: hidden (tooltips never clipped)
    const stageRule = /\.message-list-stage\s*\{([^}]*)\}/.exec(studioCss)?.[1] ?? "";
    expect(stageRule).toContain("position: relative;");
    expect(stageRule).not.toMatch(/overflow\s*:\s*hidden/);

    // Bottom clearance reveals last row cleanly above the 64px floating pill
    // 20 rows (60px each) + 24px date-group = 1224px content; +64px padding-bottom = 1288px scrollHeight
    const contentHeight = 20 * DEFAULT_ROW_HEIGHT + DEFAULT_GROUP_HEIGHT;
    const targetScrollTop = computeRevealScrollTop({
      scrollTop: contentHeight - 500,
      viewportHeight: 500,
      scrollHeight: contentHeight + DEFAULT_BATCH_PILL_CLEARANCE,
      itemTop: contentHeight - DEFAULT_ROW_HEIGHT,
      itemBottom: contentHeight,
      bottomInset: DEFAULT_BATCH_PILL_CLEARANCE,
    });
    expect(targetScrollTop).toBe(contentHeight - 500 + DEFAULT_BATCH_PILL_CLEARANCE);
  });
});
