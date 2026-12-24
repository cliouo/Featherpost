import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { getUiLocale } from "@featherpost/i18n";

import { Host } from "../src/host/host";
import { studioMailbox } from "../src/mailbox";
import { LazyComposeHandle, lazyComposeModule } from "../src/compose/lazyModule";
import { LanguageController } from "../src/settings/language";
import { LazySettingsHandle, lazySettingsModule } from "../src/settings/lazyModule";
import type {
  UiBootstrapSnapshot,
  UiMailboxInvalidation,
  UiSnapshot,
} from "../src/bridge/types";
import { FakeBridge, FakeLocale, deferred, flush, folder, online, summary } from "./fakeBridge";

const twoAccountOnline: UiSnapshot = {
  ...online,
  accounts: [
    { account: "demo", state: "online", detail: "" },
    { account: "work", state: "online", detail: "" },
  ],
};

function makeBootstrapSnapshot(
  overrides: Partial<UiBootstrapSnapshot> = {},
): UiBootstrapSnapshot {
  return {
    snapshot: twoAccountOnline,
    agent_info: { version: "0.4.0", protocol_version: 1, build_rev: "abc123" },
    locale: { effective: ["zh-Hans-CN"] },
    locale_preference: {
      mode: "system",
      languages: [],
      effective: ["zh-Hans-CN"],
      persisted: true,
    },
    reading_policy: {
      remote_content: "block",
      trusted_senders: [],
      persisted: true,
    },
    profiles: [
      { id: "demo", display_name: "Personal", address: "me@demo.test", enabled: true },
      { id: "work", display_name: "Work", address: "me@work.test", enabled: true },
    ],
    folders: [
      { ...folder("INBOX", "inbox", 2), account: "demo", total: 5 },
      { ...folder("Archive", "archive", 0), account: "demo", total: 1 },
      { ...folder("INBOX", "inbox", 1), account: "work", total: 3 },
    ],
    inbox: {
      messages: [
        { ...summary("INBOX", "10", "First Boot Mail"), account: "demo", sort_at: 200 },
        { ...summary("INBOX", "20", "Second Work Mail"), account: "work", sort_at: 150 },
      ],
      total: 8,
      has_more: true,
      next_cursor: { sort_at: 150, id: 20 },
    },
    draft_count: 3,
    supported: true,
    ...overrides,
  };
}

function assembleStudio(bridge: FakeBridge) {
  const host = new Host(bridge);
  const composer = new LazyComposeHandle(
    bridge.compose,
    (id) => host.openView(id),
    (text) => host.notify(text),
  );
  const language = new LanguageController(bridge.locale);
  const settings = new LazySettingsHandle(host, language, () => {
    void bridge.refresh().catch(() => {});
  });
  const mailbox = studioMailbox(host, composer, () => {});
  host.registerBuiltin(mailbox.bundle);
  host.registerBuiltin(lazyComposeModule(host, composer));
  host.registerBuiltin(lazySettingsModule(host, settings, language));
  host.finishAssembly();
  return { host, mailbox: mailbox.controller, composer, language, settings };
}

describe("Phase 2b ui_bootstrap zero-waterfall hydration", () => {
  const cleanups: Array<() => void> = [];
  beforeEach(() => {
    vi.stubGlobal("window", {
      addEventListener: vi.fn(),
      removeEventListener: vi.fn(),
    });
  });
  afterEach(() => {
    while (cleanups.length > 0) cleanups.pop()!();
    vi.unstubAllGlobals();
    vi.useRealTimers();
  });

  it("hydrates host, mailbox, folders, draft badge, locale and readingPolicy in 1 bootstrap call with zero waterfall", async () => {
    const bridge = new FakeBridge();
    const locale = new FakeLocale();
    bridge.locale = locale;

    const bootstrapSpy = vi.fn(async () => makeBootstrapSnapshot());
    bridge.bootstrap = bootstrapSpy;
    const snapshotSpy = vi.spyOn(bridge, "snapshot");
    const frontendInfoSpy = vi.spyOn(bridge, "frontendInfo");
    const foldersSpy = vi.spyOn(bridge, "folders");
    const profilesSpy = vi.spyOn(bridge.mailbox, "profiles");
    const querySpy = vi.spyOn(bridge.mailbox, "query");
    const sendersSpy = vi.spyOn(bridge.compose, "senders");
    const draftsSpy = vi.spyOn(bridge.compose, "drafts");
    const localePrefSpy = vi.spyOn(locale, "preference");
    const trProvidersSpy = vi.spyOn(bridge.settings.translation, "listTranslationProviders");
    const claimIntentSpy = vi.fn(async () => null);
    bridge.claimIntent = claimIntentSpy;

    const { host, mailbox, composer, language } = assembleStudio(bridge);
    cleanups.push(() => {
      host.stop();
      mailbox.stop();
      composer.stop();
      language.dispose();
    });

    await host.start();
    await flush();

    // Exact zero-waterfall invariants:
    expect(bootstrapSpy).toHaveBeenCalledTimes(1);
    expect(claimIntentSpy).toHaveBeenCalledTimes(1);
    expect(snapshotSpy).toHaveBeenCalledTimes(0);
    expect(frontendInfoSpy).toHaveBeenCalledTimes(0);
    expect(profilesSpy).toHaveBeenCalledTimes(0);
    expect(foldersSpy).toHaveBeenCalledTimes(0);
    expect(querySpy).toHaveBeenCalledTimes(0);
    expect(sendersSpy).toHaveBeenCalledTimes(0);
    expect(draftsSpy).toHaveBeenCalledTimes(0);
    expect(localePrefSpy).toHaveBeenCalledTimes(0);
    expect(trProvidersSpy).toHaveBeenCalledTimes(0);

    // Hydrated state assertions:
    expect(host.state.getSnapshot().snapshot.phase).toBe("online");
    expect(host.state.getSnapshot().agentInfo).toEqual({
      version: "0.4.0",
      protocol_version: 1,
      build_rev: "abc123",
    });
    expect(host.state.getSnapshot().readingPolicy?.remote_content).toBe("block");
    expect(mailbox.state.profiles).toHaveLength(2);
    expect(mailbox.foldersOf("demo")).toHaveLength(2);
    expect(mailbox.foldersOf("work")).toHaveLength(1);
    expect(mailbox.state.rows.map((r) => r.subject)).toEqual([
      "First Boot Mail",
      "Second Work Mail",
    ]);
    expect(mailbox.state.total).toBe(8);
    expect(composer.store.getSnapshot().draftTotal).toBe(3);
    expect(composer.resolveController()).toBeNull();
    expect(language.store.getSnapshot().preference?.mode).toBe("system");

    // Duplicate locale push matching hydrated effective list fires 0 extra preference RPCs;
    // a genuinely changed locale push refreshes preference once.
    locale.push(["zh-Hans-CN"]);
    await flush();
    expect(localePrefSpy).toHaveBeenCalledTimes(0);

    locale.preferenceValue = {
      mode: "explicit",
      languages: ["en"],
      effective: ["en"],
      persisted: true,
    };
    locale.push(["en"]);
    await flush();
    expect(localePrefSpy).toHaveBeenCalledTimes(1);

    // Deferred listFrontends loads on demand when Settings -> Connection asks for it, deduplicated per epoch.
    await host.ensureFrontendInfo();
    await host.ensureFrontendInfo();
    expect(frontendInfoSpy).toHaveBeenCalledTimes(1);
    expect(host.state.getSnapshot().frontendInfo?.permissions).toEqual(["mailbox_write"]);

    // Deferred Compose open loads senders() once (no duplicate senders RPC), while boot had 0 senders/drafts RPCs.
    await composer.create();
    await flush();
    expect(sendersSpy).toHaveBeenCalledTimes(1);
  });

  it("registers all maild:// push subscriptions BEFORE invoking ui_bootstrap and replays mid-bootstrap invalidations", async () => {
    const order: string[] = [];
    const bridge = new FakeBridge();
    const locale = new FakeLocale();
    bridge.locale = locale;

    const emitInvalidation: { fn: ((event: UiMailboxInvalidation) => void) | null } = { fn: null };
    bridge.mailbox.onInvalidated = async (handler) => {
      order.push("sub:mailbox-changed");
      emitInvalidation.fn = handler;
      return () => {
        emitInvalidation.fn = null;
      };
    };

    const origSubscribe = bridge.subscribe.bind(bridge);
    bridge.subscribe = async (handler) => {
      order.push("sub:state");
      return origSubscribe(handler);
    };
    const origOnIntent = bridge.onIntent.bind(bridge);
    bridge.onIntent = async (handler) => {
      order.push("sub:intent");
      return origOnIntent(handler);
    };
    const origOnLink = bridge.onLink.bind(bridge);
    bridge.onLink = async (handler) => {
      order.push("sub:link");
      return origOnLink(handler);
    };
    const origLocaleSub = locale.subscribe.bind(locale);
    locale.subscribe = async (handler) => {
      order.push("sub:locale");
      return origLocaleSub(handler);
    };

    const bootGate = deferred<UiBootstrapSnapshot>();
    bridge.bootstrap = () => {
      order.push("invoke:bootstrap");
      return bootGate.promise;
    };
    const querySpy = vi.spyOn(bridge.mailbox, "query");

    const { host, mailbox, composer, language } = assembleStudio(bridge);
    cleanups.push(() => {
      host.stop();
      mailbox.stop();
      composer.stop();
      language.dispose();
    });

    const startPromise = host.start();
    await flush();

    // Every push subscription MUST be registered strictly BEFORE ui_bootstrap is invoked!
    const bootstrapIdx = order.indexOf("invoke:bootstrap");
    expect(bootstrapIdx).toBeGreaterThan(0);
    for (const sub of [
      "sub:state",
      "sub:intent",
      "sub:mailbox-changed",
      "sub:link",
      "sub:locale",
    ]) {
      const idx = order.indexOf(sub);
      expect(idx, `${sub} must register before ui_bootstrap`).toBeGreaterThanOrEqual(0);
      expect(idx, `${sub} must precede ui_bootstrap`).toBeLessThan(bootstrapIdx);
    }

    // While ui_bootstrap is in flight, both a state push and a mailbox invalidation arrive:
    // - State push MUST NOT trigger a competing mailbox.query waterfall;
    // - Mailbox invalidation MUST be buffered and replayed right after hydration!
    bridge.snapshotHandler?.(twoAccountOnline);
    emitInvalidation.fn?.({ scope: "folder", account: "demo", folder: "INBOX", rev: 42, lagged: false });
    await flush();
    expect(querySpy).toHaveBeenCalledTimes(0);

    vi.useFakeTimers();
    bootGate.resolve(makeBootstrapSnapshot());
    await startPromise;
    expect(mailbox.state.rows).toHaveLength(2);
    expect(querySpy).toHaveBeenCalledTimes(0);

    // Advance past the 120ms invalidation debounce: the buffered invalidation fires a targeted refresh!
    await vi.advanceTimersByTimeAsync(150);
    expect(querySpy).toHaveBeenCalledTimes(1);
  });

  it("handles offline-first boot then hydrates cleanly once daemon comes online, and falls back on legacy supported=false", async () => {
    const bridge = new FakeBridge();
    const offlineSnap: UiSnapshot = {
      ...twoAccountOnline,
      phase: "connecting",
      revision: 0,
      connection_epoch: 0,
      accounts: [],
    };
    let call = 0;
    bridge.bootstrap = vi.fn(async () => {
      call++;
      if (call === 1) {
        return {
          snapshot: offlineSnap,
          locale: { effective: null },
          supported: true,
        };
      }
      return makeBootstrapSnapshot({
        locale: { effective: ["en"] },
        locale_preference: {
          mode: "explicit",
          languages: ["en"],
          effective: ["en"],
          persisted: true,
        },
      });
    });

    const querySpy = vi.spyOn(bridge.mailbox, "query");
    const { host, mailbox, composer, language } = assembleStudio(bridge);
    cleanups.push(() => {
      host.stop();
      mailbox.stop();
      composer.stop();
      language.dispose();
    });

    await host.start();
    expect(host.state.getSnapshot().snapshot.phase).toBe("connecting");
    expect(bridge.bootstrap).toHaveBeenCalledTimes(1);

    // Daemon comes online at epoch 1 -> Host invokes bootstrap() once and hydrates with 0 mailbox.query waterfall!
    bridge.snapshotHandler?.(twoAccountOnline);
    await flush();
    expect(bridge.bootstrap).toHaveBeenCalledTimes(2);
    expect(mailbox.state.rows).toHaveLength(2);
    expect(querySpy).toHaveBeenCalledTimes(0);
    expect(getUiLocale()).toBe("en");

    // Legacy daemon fallback (`supported: false`): triggers standard MailboxController refresh.
    const legacyBridge = new FakeBridge();
    legacyBridge.bootstrap = vi.fn(async () => ({
      snapshot: online,
      locale: { effective: null },
      supported: false,
    }));
    const legacyQuerySpy = vi.spyOn(legacyBridge.mailbox, "query");
    const legacyProfilesSpy = vi.spyOn(legacyBridge.mailbox, "profiles");
    const legacy = assembleStudio(legacyBridge);
    cleanups.push(() => {
      legacy.host.stop();
      legacy.mailbox.stop();
      legacy.composer.stop();
      legacy.language.dispose();
    });

    await legacy.host.start();
    await flush();
    expect(legacyBridge.bootstrap).toHaveBeenCalledTimes(1);
    expect(legacyProfilesSpy).toHaveBeenCalledTimes(1);
    expect(legacyQuerySpy).toHaveBeenCalledTimes(1);
  });

  it("fetches a fresh snapshot on WebContent reload (second Host boot) without replaying stale data", async () => {
    const bridge = new FakeBridge();
    let generation = 0;
    bridge.bootstrap = vi.fn(async () => {
      generation++;
      return makeBootstrapSnapshot({
        draft_count: generation,
        inbox: {
          messages: [
            {
              ...summary("INBOX", `${generation}`, `Fresh Mail Gen ${generation}`),
              account: "demo",
              sort_at: 300 + generation,
            },
          ],
          total: 1,
          has_more: false,
        },
      });
    });

    const first = assembleStudio(bridge);
    await first.host.start();
    expect(first.mailbox.state.rows[0]?.subject).toBe("Fresh Mail Gen 1");
    expect(first.composer.store.getSnapshot().draftTotal).toBe(1);
    first.host.stop();
    first.mailbox.stop();
    first.composer.stop();
    first.language.dispose();

    // Simulate WebContent reload: fresh Host boots and MUST receive generation 2, not stale gen 1.
    const second = assembleStudio(bridge);
    cleanups.push(() => {
      second.host.stop();
      second.mailbox.stop();
      second.composer.stop();
      second.language.dispose();
    });
    await second.host.start();
    expect(bridge.bootstrap).toHaveBeenCalledTimes(2);
    expect(second.mailbox.state.rows[0]?.subject).toBe("Fresh Mail Gen 2");
    expect(second.composer.store.getSnapshot().draftTotal).toBe(2);
  });
});
