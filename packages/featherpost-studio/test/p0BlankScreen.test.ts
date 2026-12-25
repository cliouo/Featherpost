// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { act, createElement as h, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { preloadable } from "../src/app/preloadable";
import {
  LazyComposeHandle,
  lazyComposeModule,
  preloadComposeRuntime,
} from "../src/compose/lazyModule";
import { ComposeController } from "../src/compose/controller";
import { DraftsView } from "../src/compose/runtime";
import { ContextMenuHost } from "../src/ContextMenu";
import { Host } from "../src/host/host";
import { studioMailbox } from "../src/mailbox";
import { DocumentController } from "../src/mailbox/document";
import { LanguageController } from "../src/settings/language";
import {
  LazySettingsHandle,
  lazySettingsModule,
  preloadSettingsRuntime,
} from "../src/settings/lazyModule";
import { StudioActionsContext } from "../src/studioActions";
import { SETTINGS_VIEW, DRAFTS_VIEW } from "../src/views";
import { Workspace } from "../src/Workspace";
import { FakeBridge, deferred, flush, online } from "./fakeBridge";

(
  globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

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

afterEach(() => {
  for (const root of roots.splice(0)) {
    act(() => root.unmount());
  }
  for (const el of containers.splice(0)) {
    el.remove();
  }
  delete document.body.dataset.studioSettings;
  applyEffectiveLocales([]);
  vi.useRealTimers();
  vi.restoreAllMocks();
});

describe("P0 blank-screen elimination regressions", () => {
  it("renders a preloaded preloadable() component synchronously on frame 1 with zero fallback commit", async () => {
    const fallbackSpy = vi.fn(() => h("div", { className: "test-fallback" }, "loading"));
    const RealView = ({ label }: { label: string }) =>
      h("div", { className: "test-real" }, label);
    const Comp = preloadable(async () => RealView, { fallback: fallbackSpy });

    expect(Comp.isLoaded()).toBe(false);
    await Comp.preload();
    expect(Comp.isLoaded()).toBe(true);

    const { container } = mount(h(Comp, { label: "instant" }));
    expect(fallbackSpy).toHaveBeenCalledTimes(0);
    expect(container.querySelector(".test-fallback")).toBeNull();
    expect(container.querySelector(".test-real")?.textContent).toBe("instant");
  });

  it("recovers cleanly from dynamic import failure with retry instead of stranding blank", async () => {
    let attempts = 0;
    const RealView = () => h("div", { className: "recovered-view" }, "ok");
    const Comp = preloadable(
      async () => {
        attempts += 1;
        if (attempts === 1) throw new Error("chunk load failed");
        return RealView;
      },
      { fallback: () => h("div", { className: "cold-skeleton" }) },
    );

    const { container } = mount(h(Comp));
    await act(async () => {
      await flush();
    });
    expect(container.querySelector('[role="alert"]')).not.toBeNull();
    const retryBtn = container.querySelector<HTMLButtonElement>("button");
    expect(retryBtn).not.toBeNull();

    act(() => {
      retryBtn!.click();
    });
    await act(async () => {
      await flush();
    });
    expect(container.querySelector(".recovered-view")?.textContent).toBe("ok");
  });

  it("preloads Settings and Compose modules with zero RPCs, then renders synchronously on first open and sets dataset.studioSettings in layout effect", async () => {
    const bridge = new FakeBridge();
    const profilesSpy = vi.spyOn(bridge.settings, "profiles");
    const packagesSpy = vi.spyOn(bridge.settings, "packages");
    const sendersSpy = vi.spyOn(bridge.compose, "senders");
    const draftsSpy = vi.spyOn(bridge.compose, "drafts");

    const host = new Host(bridge);
    const composer = new LazyComposeHandle(
      bridge.compose,
      (id) => host.openView(id),
      () => {},
    );
    const language = new LanguageController(bridge.locale);
    const settings = new LazySettingsHandle(host, language, () => {});
    const mailbox = studioMailbox(host, composer, () => {});
    const bundles = [
      mailbox.bundle,
      lazyComposeModule(host, composer),
      lazySettingsModule(host, settings, language),
    ];
    bundles.forEach((b) => host.registerBuiltin(b));
    host.finishAssembly();

    try {
      // Pure module preload MUST NOT instantiate controllers or trigger any RPC.
      await Promise.all([preloadSettingsRuntime(), preloadComposeRuntime()]);
      expect(settings.getController()).toBeNull();
      expect(composer.resolveController()).toBeNull();
      expect(profilesSpy).toHaveBeenCalledTimes(0);
      expect(packagesSpy).toHaveBeenCalledTimes(0);
      expect(sendersSpy).toHaveBeenCalledTimes(0);
      expect(draftsSpy).toHaveBeenCalledTimes(0);

      // Opening Settings renders the full Page synchronously (no null/skeleton frame)
      // and applies dataset.studioSettings in useLayoutEffect before paint.
      const SettingsView = host.registry.findView(SETTINGS_VIEW)!.render;
      const { container: settingsEl, root: settingsRoot } = mount(
        h(SettingsView, { active: true }),
      );
      expect(settingsEl.querySelector(".studio-settings")).not.toBeNull();
      expect(settingsEl.querySelector(".fp-view-skeleton")).toBeNull();
      expect(document.body.dataset.studioSettings).toBe("true");
      act(() => settingsRoot.unmount());
      expect(document.body.dataset.studioSettings).toBeUndefined();

      // Opening Drafts renders DraftsView synchronously without returning null.
      const DraftsRoute = host.registry.findView(DRAFTS_VIEW)!.render;
      const { container: draftsEl } = mount(h(DraftsRoute, { active: true }));
      expect(draftsEl.querySelector(".drafts-page")).not.toBeNull();
      expect(draftsEl.querySelector(".fp-view-skeleton")).toBeNull();
    } finally {
      bundles.forEach((b) => b.dispose?.());
      host.stop();
    }
  });

  it("distinguishes bootstrapping, offline, and true empty states in Workspace without flashing false empty", async () => {
    const bridge = new FakeBridge();
    const bootGate = deferred<import("../src/bridge/types").UiBootstrapSnapshot>();
    bridge.bootstrap = () => bootGate.promise;

    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    const mailbox = studioMailbox(host, composer, () => {});
    const docs = new DocumentController(bridge);

    const startTask = host.start();
    await flush();

    // 1. While initial bootstrap is in flight -> renders list skeleton, NOT "没有邮件" or offline.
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
      expect(host.state.getSnapshot().bootstrapping).toBe(true);
      expect(container.querySelector(".fp-list-skeleton")).not.toBeNull();
      expect(container.querySelector(".empty-list")).toBeNull();

      // waitForInitialBootstrap resolves on timeout if daemon is slow.
      vi.useFakeTimers();
      let timedOut = false;
      const waitPromise = host.waitForInitialBootstrap(250).then(() => {
        timedOut = true;
      });
      await vi.advanceTimersByTimeAsync(250);
      await waitPromise;
      expect(timedOut).toBe(true);
      vi.useRealTimers();

      // 2. Bootstrap settles offline -> shows explicit offline state (never infinite skeleton or "没有邮件").
      await act(async () => {
        bootGate.resolve({
          snapshot: {
            ...online,
            phase: "disconnected",
            revision: 0,
            connection_epoch: 0,
            accounts: [],
          },
          locale: { effective: null },
          supported: true,
        });
        await startTask;
        await flush();
      });
      expect(host.state.getSnapshot().bootstrapping).toBe(false);
      expect(container.querySelector(".fp-list-skeleton")).toBeNull();
      expect(container.querySelector(".empty-list h2")?.textContent).toBe("未连接");

      // 3. Online with 0 messages -> shows genuine empty mailbox state.
      act(() => {
        mailbox.controller.store.patch({
          snapshot: online,
          rows: [],
          total: 0,
          loadingRows: false,
          rowsError: null,
        });
      });
      expect(container.querySelector(".empty-list h2")?.textContent).toBe(
        "这里暂时没有邮件",
      );
    } finally {
      act(() => {
        docs.stop();
        mailbox.bundle.dispose?.();
        composer.stop();
        host.stop();
      });
    }
  });

  it("shows skeleton instead of false empty state in DraftsView while drafts are loading", async () => {
    const bridge = new FakeBridge();
    const draftsGate = deferred<{ drafts: []; total: number }>();
    bridge.compose.drafts = () => draftsGate.promise;
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    composer.store.patch({ online: true, draftTotal: 3 });

    const { container } = mount(h(DraftsView, { controller: composer }));
    try {
      // While refresh() is in flight, NEVER flash "还没有草稿" even though drafts=[] and draftTotal=3.
      expect(container.querySelector(".fp-section-skeleton")).not.toBeNull();
      expect(container.querySelector(".empty")).toBeNull();

      await act(async () => {
        draftsGate.resolve({ drafts: [], total: 0 });
        await flush();
      });
      expect(container.querySelector(".fp-section-skeleton")).toBeNull();
      expect(container.querySelector(".empty h2")?.textContent).toBe("还没有草稿");
    } finally {
      composer.stop();
    }
  });
});
