// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { act, createElement as h, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it, vi } from "vitest";

import { StudioActivity } from "../src/Activity";
import { ComposeController } from "../src/compose/controller";
import { Host } from "../src/host/host";
import { studioMailbox } from "../src/mailbox";
import { MailboxController } from "../src/mailbox/controller";
import type { Operation } from "../src/mailbox/types";
import { SettingsController } from "../src/settings/controller";
import { Studio } from "../src/Shell";
import { MAIL, SETTINGS_VIEW } from "../src/views";
import { FakeBridge, deferred, flush, folder, online, summary } from "./fakeBridge";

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

function sampleOp(id: number, subject: string): Operation {
  return {
    id,
    account: "demo",
    folder: "INBOX",
    kind: "flag",
    state: "done",
    uid: String(id),
    subject,
    target: null,
    flag: "seen",
    value: true,
    attempts: 1,
    detail: "",
    needs_decision: false,
    created_at: 1_700_000_000 + id,
    updated_at: 1_700_000_000 + id,
  };
}

describe("P1 polish regressions", () => {
  it("caches ActivityController per Host across unmounts, pauses polling while hidden, and clears ops on epoch change", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    const mailbox = studioMailbox(host, composer, () => {});
    host.state.patch({ snapshot: online, bootstrapping: false });

    const first = deferred<{ ops: Operation[]; has_more: boolean }>();
    const second = deferred<{ ops: Operation[]; has_more: boolean }>();
    let callCount = 0;
    bridge.mailbox.activity = vi.fn(() => {
      callCount += 1;
      return callCount === 1 ? first.promise : second.promise;
    });

    try {
      const m1 = mount(
        h(StudioActivity, {
          host,
          mailbox: mailbox.controller,
          openMailbox: () => {},
        }),
      );
      await act(async () => {
        first.resolve({ ops: [sampleOp(10, "Cached Op Alpha")], has_more: false });
        await flush();
      });
      expect(m1.container.textContent).toContain("Cached Op Alpha");

      // Unmount Activity -> polling stops, cached snapshot survives on Host.
      act(() => m1.root.unmount());

      // Remount Activity while second refresh is still pending -> cached op renders on frame 0 with no empty flash.
      const m2 = mount(
        h(StudioActivity, {
          host,
          mailbox: mailbox.controller,
          openMailbox: () => {},
        }),
      );
      expect(m2.container.textContent).toContain("Cached Op Alpha");
      expect(m2.container.querySelector(".activity-empty")).toBeNull();

      await act(async () => {
        second.resolve({ ops: [sampleOp(11, "Fresh Op Beta")], has_more: false });
        await flush();
      });
      expect(m2.container.textContent).toContain("Fresh Op Beta");

      // Daemon reconnect (connection_epoch bump) clears stale cached ops.
      const third = deferred<{ ops: Operation[]; has_more: boolean }>();
      bridge.mailbox.activity = vi.fn(() => third.promise);
      act(() => {
        host.state.patch({
          snapshot: { ...online, revision: 2, connection_epoch: 2 },
        });
      });
      expect(m2.container.textContent).not.toContain("Fresh Op Beta");
    } finally {
      mailbox.bundle.dispose?.();
      composer.stop();
      host.stop();
    }
  });

  it("precision-invalidates cached folder scopes without evicting unrelated folders or accounts", async () => {
    const bridge = new FakeBridge();
    const twoAccounts = {
      ...online,
      accounts: [
        { account: "acc-a", state: "online" as const, detail: "" },
        { account: "acc-b", state: "online" as const, detail: "" },
      ],
    };
    const rowAInbox = { ...summary("INBOX", "1", "A Inbox Mail"), account: "acc-a" };
    const rowASent = { ...summary("Sent", "2", "A Sent Mail"), account: "acc-a" };
    const rowBInbox = { ...summary("INBOX", "3", "B Inbox Mail"), account: "acc-b" };

    bridge.messages = vi.fn(async (id) => {
      if (id.account === "acc-a" && id.folder === "Sent") {
        return { total: 1, messages: [rowASent], has_more: false };
      }
      if (id.account === "acc-b" && id.folder === "INBOX") {
        return { total: 1, messages: [rowBInbox], has_more: false };
      }
      return { total: 1, messages: [rowAInbox], has_more: false };
    });
    bridge.mailbox.query = vi.fn(async () => ({
      total: 2,
      messages: [rowAInbox, rowBInbox],
      has_more: false,
    }));

    const controller = new MailboxController(bridge);
    try {
      controller.acceptSnapshot(twoAccounts);
      // Populate caches for unified inbox, acc-a/Sent, acc-b/INBOX, and acc-a/INBOX.
      const fASent = { ...folder("Sent", "sent"), account: "acc-a" };
      const fBInbox = { ...folder("INBOX", "inbox"), account: "acc-b" };
      const fAInbox = { ...folder("INBOX", "inbox"), account: "acc-a" };

      controller.selectSmart("inbox");
      await flush();
      expect(controller.state.rows.map((r) => r.subject)).toEqual([
        "A Inbox Mail",
        "B Inbox Mail",
      ]);

      controller.selectFolder(fASent);
      await flush();
      expect(controller.state.rows.map((r) => r.subject)).toEqual(["A Sent Mail"]);

      controller.selectFolder(fBInbox);
      await flush();
      expect(controller.state.rows.map((r) => r.subject)).toEqual(["B Inbox Mail"]);

      controller.selectFolder(fAInbox);
      await flush();
      expect(controller.state.rows.map((r) => r.subject)).toEqual(["A Inbox Mail"]);

      // Invalidation arrives for acc-a/INBOX only -> acc-a/Sent and acc-b/INBOX caches MUST stay warm,
      // while unified smart inbox (which includes acc-a) is evicted so it never stays stale.
      const pending = deferred<{ total: number; messages: typeof rowASent[]; has_more: boolean }>();
      bridge.messages = vi.fn(() => pending.promise);
      bridge.mailbox.query = vi.fn(() => pending.promise);

      controller.acceptInvalidation({
        scope: "folder",
        account: "acc-a",
        folder: "INBOX",
        rev: 10,
        lagged: false,
      });

      // Switch to acc-a/Sent while refresh RPC is pending -> cached row renders immediately (SWR)!
      controller.selectFolder(fASent);
      expect(controller.state.rows.map((r) => r.subject)).toEqual(["A Sent Mail"]);

      // Switch to acc-b/INBOX while refresh RPC is pending -> cached row renders immediately (SWR)!
      controller.selectFolder(fBInbox);
      expect(controller.state.rows.map((r) => r.subject)).toEqual(["B Inbox Mail"]);

      // Switch to unified inbox -> evicted because it includes acc-a.
      controller.selectSmart("inbox");
      expect(controller.state.rows).toEqual([]);

      // Lagged invalidation MUST hard-clear unrelated cached scopes.
      controller.acceptInvalidation({
        scope: "all",
        rev: 11,
        lagged: true,
      });
      controller.selectFolder(fASent);
      expect(controller.state.rows).toEqual([]);
    } finally {
      controller.stop();
    }
  });

  it("keeps Mail Workspace alive via React <Activity> across Settings navigation while pausing list keyboard shortcuts when hidden", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    const mailbox = studioMailbox(host, composer, () => {});

    const settingsBundle = {
      moduleId: "maild.settings",
      apiVersion: 1 as const,
      title: "Settings",
      views: [
        {
          id: SETTINGS_VIEW,
          title: "Settings",
          role: "settings" as const,
          render: () => h("section", { className: "test-settings-view" }, "Settings Body"),
        },
      ],
    };

    host.registerBuiltin(mailbox.bundle);
    host.registerBuiltin(settingsBundle);
    host.finishAssembly();

    const rows = Array.from({ length: 30 }, (_, i) =>
      summary("INBOX", String(i + 1), `Message ${i + 1}`),
    );
    host.state.patch({ snapshot: online, bootstrapping: false, activeViewId: MAIL });
    mailbox.controller.store.patch({
      snapshot: online,
      rows,
      total: rows.length,
      loadingRows: false,
      selected: { account: "demo", folder: "INBOX", uid: "1" },
      selectedRow: rows[0]!,
    });

    const { container } = mount(
      h(Studio, {
        host,
        mailbox: mailbox.controller,
        composer,
        setup: () => {},
        manageAccounts: () => {},
      }),
    );

    try {
      const mailViewBefore = container.querySelector<HTMLElement>(".mail-view");
      const scrollElBefore = container.querySelector<HTMLElement>(".message-scroll");
      expect(mailViewBefore).not.toBeNull();
      expect(scrollElBefore).not.toBeNull();

      // Simulate scrolling down the message list.
      act(() => {
        scrollElBefore!.scrollTop = 420;
        scrollElBefore!.dispatchEvent(new Event("scroll"));
      });
      expect(scrollElBefore!.scrollTop).toBe(420);

      // Navigate to Settings -> Mail is hidden via <Activity mode="hidden">, NOT unmounted.
      act(() => {
        host.openView(SETTINGS_VIEW);
      });
      expect(container.querySelector(".test-settings-view")).not.toBeNull();
      expect(container.querySelector(".mail-view")).toBe(mailViewBefore);
      expect(mailViewBefore!.style.display).toBe("none");

      // While Mail is hidden, pressing `j` MUST NOT advance mail selection!
      const selectedBefore = mailbox.controller.state.selected?.uid;
      act(() => {
        window.dispatchEvent(new KeyboardEvent("keydown", { key: "j", bubbles: true }));
      });
      expect(mailbox.controller.state.selected?.uid).toBe(selectedBefore);

      // Simulate browser resetting scrollTop to 0 while display:none, then return to Mail.
      scrollElBefore!.scrollTop = 0;
      act(() => {
        host.openView(MAIL);
      });

      // Same DOM node, visible again, scroll position restored!
      expect(container.querySelector(".mail-view")).toBe(mailViewBefore);
      expect(mailViewBefore!.style.display).not.toBe("none");
      expect(scrollElBefore!.scrollTop).toBe(420);
    } finally {
      act(() => {
        mailbox.bundle.dispose?.();
        composer.stop();
        host.stop();
      });
    }
  });

  it("populates Translation settings draft immediately without blocking on slow cache stats or provider IPC", async () => {
    const bridge = new FakeBridge();
    const cacheGate = deferred<import("../src/bridge/translation").TranslationCacheStats>();
    const providersGate = deferred<import("../src/bridge/translation").UiTranslationProvidersResponse>();
    bridge.settings.translation.getTranslationCacheStats = () => cacheGate.promise;
    bridge.settings.translation.listTranslationProviders = () => providersGate.promise;

    const controller = new SettingsController(bridge.settings);
    try {
      controller.connection(online);
      controller.activate("maild.settings.translation");
      await flush();

      // Local preference resolved immediately -> draft is already populated while cache & providers are still pending!
      expect(controller.store.getSnapshot().translationDraft).not.toBeNull();
      expect(controller.store.getSnapshot().translationCacheStats).toBeNull();
      expect(controller.store.getSnapshot().loading).toBe(true);

      cacheGate.resolve({
        entry_count: 7,
        max_entries: 2000,
        logical_bytes: 1024,
        max_logical_bytes: 32 * 1024 * 1024,
        physical_db_bytes: 4096,
        physical_wal_bytes: 0,
        physical_shm_bytes: 0,
        ttl_days: 30,
        clear_epoch: 0,
      });
      providersGate.resolve({
        providers: [],
        external_supported: true,
        catalog_generation: 1,
      });
      await flush();

      expect(controller.store.getSnapshot().translationCacheStats?.entry_count).toBe(7);
      expect(controller.store.getSnapshot().loading).toBe(false);
    } finally {
      controller.dispose();
    }
  });
});
