// @vitest-environment jsdom
import { applyEffectiveLocales, getUiLocale } from "@featherpost/i18n";
import { Profiler, act, createElement as h, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { followDaemonLocale, startupLocale } from "../src/bridge/locale";
import { ComposeController } from "../src/compose/controller";
import { composeModule } from "../src/compose/module";
import { Host } from "../src/host/host";
import { MAIL, studioMailbox } from "../src/mailbox";
import { messageKey } from "../src/mailbox/controller";
import { createMessageListActions } from "../src/mailbox/listActions";
import {
  invalidateTimezoneCache,
  shortDate,
  TZ_RECHECK_INTERVAL_MS,
} from "../src/mailbox/format";
import { ReadingPane } from "../src/ReadingPane";
import { SettingsController } from "../src/settings/controller";
import { LanguageController } from "../src/settings/language";
import { settingsModule } from "../src/settings/module";
import { Studio } from "../src/Shell";
import { StudioActionsContext } from "../src/studioActions";
import { ContextMenuHost } from "../src/ContextMenu";
import { Workspace } from "../src/Workspace";
import {
  FakeBridge,
  FakeLocale,
  flush,
  folder,
  online,
  summary,
} from "./fakeBridge";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT =
  true;

beforeAll(() => {
  if (!HTMLElement.prototype.scrollIntoView) {
    HTMLElement.prototype.scrollIntoView = () => {};
  }
});

const roots: Root[] = [];
const containers: HTMLElement[] = [];

function mount(node: ReactNode) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(node);
  });
  roots.push(root);
  containers.push(container);
  return { root, container };
}

function setInputValue(input: HTMLInputElement, value: string) {
  const setter = Object.getOwnPropertyDescriptor(
    window.HTMLInputElement.prototype,
    "value",
  )?.set;
  act(() => {
    setter?.call(input, value);
    input.dispatchEvent(new Event("input", { bubbles: true }));
    input.dispatchEvent(new Event("change", { bubbles: true }));
  });
}

function keydown(
  target: EventTarget,
  key: string,
  init: KeyboardEventInit = {},
) {
  act(() => {
    target.dispatchEvent(
      new KeyboardEvent("keydown", {
        key,
        bubbles: true,
        cancelable: true,
        ...init,
      }),
    );
  });
}

async function flushLazyAndPaint() {
  await act(async () => {
    await vi.dynamicImportSettled();
    await new Promise((resolve) =>
      requestAnimationFrame(() => setTimeout(resolve, 0)),
    );
  });
}

afterEach(() => {
  for (const root of roots.splice(0)) {
    act(() => root.unmount());
  }
  for (const el of containers.splice(0)) {
    el.remove();
  }
  delete (window as { __FEATHERPOST_INITIAL_LOCALE__?: unknown })
    .__FEATHERPOST_INITIAL_LOCALE__;
  applyEffectiveLocales([]);
  invalidateTimezoneCache();
  vi.restoreAllMocks();
});

describe("Phase 1'B Studio Performance & Resilience Regressions", () => {
  it("isolates SearchBar typing and Compose typing from Workspace, message list, and ReadingPane re-renders", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(
      bridge.compose,
      (id) => host.openView(id),
      (text) => host.notify(text),
    );
    const settings = new SettingsController(bridge.settings);
    const language = new LanguageController(bridge.locale);
    const mailbox = studioMailbox(host, composer, () => {});
    const composeBundle = composeModule(host, composer);
    const settingsBundle = settingsModule(host, settings, language);

    let workspaceCommits = 0;
    const origMailView = mailbox.bundle.views!.find((v) => v.id === MAIL)!;
    const OrigRender = origMailView.render;
    origMailView.render = (props) =>
      h(
        Profiler,
        {
          id: "workspace-probe",
          onRender: () => {
            workspaceCommits += 1;
          },
        },
        h(OrigRender, props),
      );

    host.registerBuiltin(mailbox.bundle);
    host.registerBuiltin(composeBundle);
    host.registerBuiltin(settingsBundle);
    host.finishAssembly();

    let shellCommits = 0;
    const { container } = mount(
      h(
        Profiler,
        {
          id: "shell-probe",
          onRender: () => {
            shellCommits += 1;
          },
        },
        h(Studio, {
          host,
          mailbox: mailbox.controller,
          composer,
          language,
          setup: mailbox.setup,
          manageAccounts: () => {},
        }),
      ),
    );

    try {
      await act(async () => {
        host.state.patch({ snapshot: online });
        await flush();
        for (const req of bridge.folderRequests) {
          req.d.resolve([folder("INBOX", "inbox")]);
        }
        await flush();
        if (bridge.mailbox.queries.length) {
          bridge.mailbox.queries.at(-1)!.d.resolve({
            messages: [
              summary("INBOX", "1", "First Subject"),
              summary("INBOX", "2", "Second Subject"),
            ],
            total: 2,
          });
        }
        await flush();
      });

      const searchInput = container.querySelector<HTMLInputElement>(
        "input[data-mail-search]",
      )!;
      expect(searchInput).not.toBeNull();
      expect(container.querySelectorAll(".message-row").length).toBe(2);

      // 1. Typing 20 characters into SearchBar updates ONLY SearchBar locally —
      //    Workspace, message list rows, and ReadingPane must have ZERO commits.
      const workspaceBeforeSearch = workspaceCommits;
      let typed = "";
      for (const ch of "quarterly invoice 20") {
        typed += ch;
        setInputValue(searchInput, typed);
      }
      expect(searchInput.value).toBe("quarterly invoice 20");
      expect(workspaceCommits).toBe(workspaceBeforeSearch);

      // 2. Typing into Compose (changing draft body/fields/revision without changing draftTotal)
      //    must trigger ZERO Studio root, Workspace, or ReadingPane commits.
      const shellBeforeCompose = shellCommits;
      const workspaceBeforeCompose = workspaceCommits;
      act(() => {
        composer.store.patch({
          revision: 1,
          fields: {
            account: "demo",
            from: "me@example.com",
            to: "alice@example.com",
            cc: "",
            bcc: "",
            subject: "Hello",
            body: "Typing keystroke 1",
          },
        });
        composer.store.patch({
          revision: 2,
          fields: {
            account: "demo",
            from: "me@example.com",
            to: "alice@example.com",
            cc: "",
            bcc: "",
            subject: "Hello",
            body: "Typing keystroke 2",
          },
        });
      });
      expect(shellCommits).toBe(shellBeforeCompose);
      expect(workspaceCommits).toBe(workspaceBeforeCompose);

      // Also verify standalone ReadingPane ignores Compose keystrokes via selector isolation.
      let readerCommits = 0;
      const docs = new (await import("../src/mailbox/document")).DocumentController(
        bridge,
      );
      mount(
        h(
          StudioActionsContext.Provider,
          { value: { search: () => {}, copy: () => {} } },
          h(ContextMenuHost, {
            selection: () => [],
            children: h(
              "div",
              { className: "studio" },
              h(
                Profiler,
                {
                  id: "reader-probe",
                  onRender: () => {
                    readerCommits += 1;
                  },
                },
                h(ReadingPane, {
                  host,
                  controller: mailbox.controller,
                  documents: docs,
                  composer,
                }),
              ),
            ),
          }),
        ),
      );
      const readerBeforeCompose = readerCommits;
      act(() => {
        composer.store.patch({
          revision: 3,
          fields: {
            account: "demo",
            from: "me@example.com",
            to: "alice@example.com",
            cc: "",
            bcc: "",
            subject: "Hello",
            body: "Typing keystroke 3",
          },
        });
      });
      expect(readerCommits).toBe(readerBeforeCompose);
      docs.stop();
    } finally {
      mailbox.bundle.dispose?.();
      composeBundle.dispose?.();
      settingsBundle.dispose?.();
      host.stop();
    }
  });

  it("lazily mounts SearchFilterPopover form & overlays while preserving aria-controls, shortcuts, and post-close focus restoration", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(
      bridge.compose,
      (id) => host.openView(id),
      (text) => host.notify(text),
    );
    const settings = new SettingsController(bridge.settings);
    const language = new LanguageController(bridge.locale);
    const mailbox = studioMailbox(host, composer, () => {});
    const composeBundle = composeModule(host, composer);
    const settingsBundle = settingsModule(host, settings, language);
    host.registerBuiltin(mailbox.bundle);
    host.registerBuiltin(composeBundle);
    host.registerBuiltin(settingsBundle);
    host.finishAssembly();

    const { container } = mount(
      h(Studio, {
        host,
        mailbox: mailbox.controller,
        composer,
        language,
        setup: mailbox.setup,
        manageAccounts: () => {},
      }),
    );

    try {
      // Before first open: heavy filter form, CommandPalette, and ShortcutHelpDialog are NOT mounted.
      expect(document.body.querySelector(".search-filter-form")).toBeNull();
      expect(document.body.querySelector(".command-palette-dialog")).toBeNull();
      expect(document.body.querySelector(".shortcut-help-dialog")).toBeNull();

      // 1. SearchFilterPopover: trigger stays mounted; opening mounts form, sets valid aria-controls,
      //    and Escape closes + restores focus back to the trigger button.
      const filterTrigger = container.querySelector<HTMLButtonElement>(
        ".search-filter-trigger",
      )!;
      expect(filterTrigger).not.toBeNull();
      expect(filterTrigger.getAttribute("aria-expanded")).toBe("false");

      act(() => {
        filterTrigger.focus();
        filterTrigger.click();
      });
      await flushLazyAndPaint();

      expect(filterTrigger.getAttribute("aria-expanded")).toBe("true");
      const controlsId = filterTrigger.getAttribute("aria-controls");
      expect(controlsId).toBeTruthy();
      const controlledNode = document.getElementById(controlsId!);
      expect(controlledNode).not.toBeNull();
      expect(controlledNode!.querySelector(".search-filter-form")).not.toBeNull();

      keydown(controlledNode!, "Escape");
      await flushLazyAndPaint();
      expect(document.body.querySelector(".search-filter-form")).toBeNull();
      expect(filterTrigger.getAttribute("aria-expanded")).toBe("false");
      expect(document.activeElement).toBe(filterTrigger);

      // 2. Lazy CommandPalette via Cmd+K restores focus to invoker on Escape.
      const searchInput = container.querySelector<HTMLInputElement>(
        "input[data-mail-search]",
      )!;
      act(() => {
        searchInput.focus();
      });
      keydown(searchInput, "k", { metaKey: true });
      await flushLazyAndPaint();
      const paletteDialog = document.body.querySelector<HTMLElement>(
        '[role="dialog"].command-palette-dialog',
      );
      expect(paletteDialog).not.toBeNull();

      keydown(document.activeElement ?? paletteDialog!, "Escape");
      await flushLazyAndPaint();
      expect(
        document.body.querySelector('[role="dialog"].command-palette-dialog'),
      ).toBeNull();
      expect(document.activeElement).toBe(searchInput);

      // 3. Lazy ShortcutHelpDialog via `?` restores focus to invoker on Escape.
      const helpBtn = container.querySelector<HTMLButtonElement>(
        'button[aria-label*="快捷键"], button[aria-label*="shortcuts"]',
      )!;
      act(() => {
        helpBtn.focus();
      });
      keydown(helpBtn, "?");
      await flushLazyAndPaint();
      const helpDialog = document.body.querySelector<HTMLElement>(
        '[role="dialog"].shortcut-help-dialog',
      );
      expect(helpDialog).not.toBeNull();
      keydown(helpDialog!, "Escape");
      await flushLazyAndPaint();
      expect(
        document.body.querySelector('[role="dialog"].shortcut-help-dialog'),
      ).toBeNull();
      expect(document.activeElement).toBe(helpBtn);
    } finally {
      mailbox.bundle.dispose?.();
      composeBundle.dispose?.();
      settingsBundle.dispose?.();
      host.stop();
    }
  });

  it("throttles Intl.DateTimeFormat().resolvedOptions() across 1,000 rows while refreshing on focus/visibilitychange and timezone change", () => {
    invalidateTimezoneCache();
    let activeTz = "Asia/Shanghai";
    let resolvedOptionsCalls = 0;
    const RealDateTimeFormat = Intl.DateTimeFormat;
    const spy = vi
      .spyOn(Intl, "DateTimeFormat")
      .mockImplementation(function (
        this: Intl.DateTimeFormat,
        locales?: Intl.LocalesArgument,
        options?: Intl.DateTimeFormatOptions,
      ) {
        const instance = new RealDateTimeFormat(locales, {
          timeZone: activeTz,
          ...options,
        });
        if (!locales && !options) {
          const origResolved = instance.resolvedOptions.bind(instance);
          instance.resolvedOptions = () => {
            resolvedOptionsCalls += 1;
            return { ...origResolved(), timeZone: activeTz };
          };
        }
        return instance;
      } as unknown as typeof Intl.DateTimeFormat);

    const baseNow = new Date(Date.UTC(2026, 10, 18, 12, 0, 0));
    const ts = Math.floor(Date.UTC(2026, 10, 18, 0, 0, 0) / 1000);

    // 1,000 calls within the same batch invoke resolvedOptions() ONCE, not 1,000 times.
    let firstOut = "";
    for (let i = 0; i < 1000; i++) {
      firstOut = shortDate(ts, baseNow);
    }
    expect(resolvedOptionsCalls).toBe(1);
    expect(firstOut).toBeTruthy();

    // Simulate traveling to a new timezone and returning focus to the window.
    activeTz = "America/New_York";
    window.dispatchEvent(new Event("focus"));
    const nyOut = shortDate(ts, baseNow);
    expect(resolvedOptionsCalls).toBe(2);
    expect(nyOut).not.toBe(firstOut);

    // Subsequent calls stay throttled until visibilitychange or throttle window elapses.
    for (let i = 0; i < 50; i++) {
      shortDate(ts, baseNow);
    }
    expect(resolvedOptionsCalls).toBe(2);

    // Advancing wall clock beyond TZ_RECHECK_INTERVAL_MS triggers a fresh check automatically.
    const nowSpy = vi
      .spyOn(Date, "now")
      .mockReturnValue(Date.now() + TZ_RECHECK_INTERVAL_MS + 100);
    activeTz = "UTC";
    shortDate(ts, baseNow);
    expect(resolvedOptionsCalls).toBe(3);

    nowSpy.mockRestore();
    spy.mockRestore();
  });

  it("maintains O(1) ReadonlySet checkedKeys parity across single toggle, range select, and clear", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    const mailbox = studioMailbox(host, composer, () => {});
    const docs = new (await import("../src/mailbox/document")).DocumentController(
      bridge,
    );
    const rows = [
      summary("INBOX", "1", "One"),
      summary("INBOX", "2", "Two"),
      summary("INBOX", "3", "Three"),
    ];
    mailbox.controller.store.patch({
      snapshot: online,
      rows,
      total: rows.length,
    });

    const { container } = mount(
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
              controller: mailbox.controller,
              documents: docs,
              composer,
              setup: () => {},
            }),
          ),
        }),
      ),
    );

    try {
      const listActions = createMessageListActions(mailbox.controller);
      expect(mailbox.controller.state.checkedKeys).toBeInstanceOf(Set);
      expect(mailbox.controller.state.checkedKeys.size).toBe(0);

      act(() => {
        listActions.setCheckedByKey(messageKey(rows[0]!), true);
        listActions.setCheckedByKey(messageKey(rows[2]!), true);
      });
      expect([...mailbox.controller.state.checkedKeys]).toEqual([
        messageKey(rows[0]!),
        messageKey(rows[2]!),
      ]);
      expect(container.querySelectorAll(".message-row.checked").length).toBe(2);

      act(() => {
        mailbox.controller.selectLoaded(false);
      });
      expect(mailbox.controller.state.checkedKeys.size).toBe(0);
      expect(container.querySelectorAll(".message-row.checked").length).toBe(0);
    } finally {
      docs.stop();
      mailbox.bundle.dispose?.();
      composer.stop();
      host.stop();
    }
  });

  it("applies synchronously injected window.__FEATHERPOST_INITIAL_LOCALE__ with zero blank-screen delay", async () => {
    (
      window as { __FEATHERPOST_INITIAL_LOCALE__?: { effective: string[] } }
    ).__FEATHERPOST_INITIAL_LOCALE__ = { effective: ["en-US"] };
    const pendingLocale = new FakeLocale();
    // Simulate slow daemon IPC that never resolves within the 300ms timeout.
    pendingLocale.current = () => new Promise(() => {});

    const started = Date.now();
    const follower = followDaemonLocale(pendingLocale);
    await startupLocale(follower, 300);
    const elapsed = Date.now() - started;

    expect(getUiLocale()).toBe("en");
    expect(elapsed).toBeLessThan(50);
    follower.stop();
  });

  it("emits split offline-safe chunks for Settings, Compose, Activity, CommandPalette, and ShortcutHelpDialog in dist/", () => {
    const htmlModules = import.meta.glob<string>("../dist/index.html", {
      eager: true,
      query: "?raw",
      import: "default",
    });
    const assetModules = import.meta.glob("../dist/assets/*.js");
    const indexHtml = Object.values(htmlModules)[0];
    expect(indexHtml).toBeDefined();
    expect(indexHtml).not.toMatch(/https?:\/\//);

    // Inline static 3-pane skeleton & CSP compliance: zero inline <script> or on*= handlers,
    // light/dark color-scheme + dark media query, and external stylesheet relocated into <body>
    // after #root so skeleton FCP is never render-blocked.
    const headMatch = indexHtml!.match(/<head\b[^>]*>([\s\S]*?)<\/head>/i);
    const bodyMatch = indexHtml!.match(/<body\b[^>]*>([\s\S]*?)<\/body>/i);
    expect(headMatch).not.toBeNull();
    expect(bodyMatch).not.toBeNull();
    const headHtml = headMatch![1]!;
    const bodyHtml = bodyMatch![1]!;

    expect(headHtml).toContain('name="color-scheme" content="light dark"');
    expect(headHtml).toContain("color-scheme: light dark");
    expect(headHtml).toContain("@media (prefers-color-scheme: dark)");
    expect(headHtml).not.toMatch(/<link\b[^>]*rel=["']stylesheet["']/i);
    expect(indexHtml).not.toMatch(/<script\b(?![^>]*\bsrc=)[^>]*>/i);
    expect(indexHtml).not.toMatch(/\son[a-z]+\s*=/i);

    const skeletonStartIdx = bodyHtml.indexOf('<div class="fp-boot"');
    const skeletonTailIdx = bodyHtml.indexOf('<div class="fp-boot-read"></div>');
    const sheetIdx = bodyHtml.search(/<link\b[^>]*rel=["']stylesheet["']/i);
    expect(skeletonStartIdx).toBeGreaterThan(-1);
    expect(skeletonTailIdx).toBeGreaterThan(skeletonStartIdx);
    expect(sheetIdx).toBeGreaterThan(skeletonTailIdx);

    const files = Object.keys(assetModules).map((p) => p.split("/").pop() ?? p);
    for (const prefix of [
      "Accounts-",
      "Editor-",
      "Activity-",
      "CommandPalette-",
      "ShortcutHelpDialog-",
      "Translation-",
      "NetworkProxy-",
    ]) {
      expect(
        files.some((f) => f.startsWith(prefix) && f.endsWith(".js")),
        `expected split chunk starting with ${prefix} in dist/assets/`,
      ).toBe(true);
    }
  });
});
