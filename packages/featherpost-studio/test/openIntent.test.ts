import { afterEach, describe, expect, it, vi } from "vitest";

import type { OpenIntent, UiSnapshot } from "../src/bridge/types";
import { Host } from "../src/host/host";
import type { View } from "../src/host/types";
import { MailboxController } from "../src/mailbox/controller";
import { followMailIntent } from "../src/mailbox/navigation";
import {
  FakeBridge,
  deferred,
  flush,
  folder,
  message,
  offlineError,
  online,
  summary,
} from "./fakeBridge";

const view = () => (() => null) as unknown as View;

const connectingSnapshot: UiSnapshot = {
  ...online,
  phase: "connecting",
  revision: 0,
  accounts: [],
};

const controllers: Array<{ stop(): void }> = [];

afterEach(() => {
  while (controllers.length) controllers.pop()!.stop();
  vi.restoreAllMocks();
  vi.resetModules();
});

function setupCoreHost(bridge: FakeBridge): Host {
  const host = new Host(bridge);
  host.registerBuiltin({
    moduleId: "maild.mailbox",
    apiVersion: 1,
    title: "邮箱",
    views: [
      {
        id: "maild.mailbox.workspace",
        title: "邮件",
        role: "mailbox",
        render: view(),
      },
    ],
  });
  host.registerBuiltin({
    moduleId: "maild.settings",
    apiVersion: 1,
    title: "设置",
    views: [
      {
        id: "maild.settings.page",
        title: "设置",
        role: "settings",
        render: view(),
      },
    ],
  });
  host.finishAssembly();
  return host;
}

describe("P0-PR2: OpenIntent cold-start drain, wakeup serialization, and pendingLocate", () => {
  it("host.start() drains queued cold-start intents via claimIntent() strictly after acceptSnapshot(initial)", async () => {
    const bridge = new FakeBridge();
    const order: string[] = [];
    const queue: Array<OpenIntent | null> = [
      { route: "message", account: "demo", folder: "INBOX", uid: "42" },
      { route: "settings" },
      null,
    ];
    const received: OpenIntent[] = [];
    const host = setupCoreHost(bridge);
    host.state.subscribe(() => {
      if (host.state.getSnapshot().snapshot.phase === "online") {
        order.push("snapshot:online");
      }
    });
    host.onIntent((intent) => {
      order.push(`intent:${intent.route}`);
      received.push(intent);
    });
    bridge.claimIntent = vi.fn(async () => {
      order.push("claimIntent");
      return queue.shift() ?? null;
    });

    await host.start();
    host.stop();

    expect(bridge.claimIntent).toHaveBeenCalledTimes(3);
    expect(received).toEqual([
      { route: "message", account: "demo", folder: "INBOX", uid: "42" },
      { route: "settings" },
    ]);
    expect(order[0]).toBe("snapshot:online");
    expect(order[1]).toBe("claimIntent");
  });

  it("host.start() bounds initial drain to 16 intents and swallows offline claimIntent errors cleanly", async () => {
    const bridge = new FakeBridge();
    const received: OpenIntent[] = [];
    const host = setupCoreHost(bridge);
    host.onIntent((intent) => received.push(intent));

    let counter = 0;
    bridge.claimIntent = vi.fn(async () => ({
      route: "message",
      account: "demo",
      folder: "INBOX",
      uid: String(++counter),
    }));

    await host.start();
    expect(bridge.claimIntent).toHaveBeenCalledTimes(16);
    expect(received).toHaveLength(16);
    host.stop();

    // Offline error during cold-start claimIntent must not record a subscription failure diagnostic.
    const offlineBridge = new FakeBridge();
    offlineBridge.snapshot = async () => connectingSnapshot;
    offlineBridge.claimIntent = vi.fn(async () => {
      throw offlineError();
    });
    const offlineHost = setupCoreHost(offlineBridge);
    await offlineHost.start();
    expect(offlineHost.state.getSnapshot().diagnostics).toEqual([]);
    offlineHost.stop();
  });

  it("host.stop() cancels an in-flight cold-start claimIntent without delivering stale intents", async () => {
    const bridge = new FakeBridge();
    const pendingClaim = deferred<OpenIntent | null>();
    const received: OpenIntent[] = [];
    const host = setupCoreHost(bridge);
    host.onIntent((intent) => received.push(intent));
    bridge.claimIntent = vi.fn(() => pendingClaim.promise);

    const starting = host.start();
    await flush();
    host.stop();
    pendingClaim.resolve({
      route: "message",
      account: "demo",
      folder: "INBOX",
      uid: "99",
    });
    await starting;

    expect(received).toEqual([]);
  });

  it("tauriBridge.onIntent listens to maild://intent-available, serializes concurrent wakeups, and enforces the 16-intent cap", async () => {
    const listeners = new Map<string, Array<(event: { payload: unknown }) => void>>();
    let activeClaims = 0;
    let maxConcurrentClaims = 0;
    const pendingClaims: Array<ReturnType<typeof deferred<OpenIntent | null>>> = [];

    vi.doMock("@tauri-apps/api/core", () => ({
      isTauri: () => true,
      invoke: vi.fn((command: string) => {
        if (command === "ui_locale") {
          return Promise.resolve({ effective: null });
        }
        if (command === "ui_claim_intent") {
          activeClaims++;
          maxConcurrentClaims = Math.max(maxConcurrentClaims, activeClaims);
          const d = deferred<OpenIntent | null>();
          pendingClaims.push(d);
          return d.promise.finally(() => {
            activeClaims--;
          });
        }
        return Promise.resolve(null);
      }),
    }));
    vi.doMock("@tauri-apps/api/event", () => ({
      listen: vi.fn(async (event: string, handler: (event: { payload: unknown }) => void) => {
        const list = listeners.get(event) ?? [];
        list.push(handler);
        listeners.set(event, list);
        return () => {
          const current = listeners.get(event) ?? [];
          listeners.set(
            event,
            current.filter((h) => h !== handler),
          );
        };
      }),
    }));

    const { tauriBridge, INTENT_AVAILABLE_EVENT, MAX_INTENTS_PER_DRAIN } = await import(
      "../src/bridge/tauri"
    );
    const received: OpenIntent[] = [];
    const unlisten = await tauriBridge.onIntent((intent) => received.push(intent));

    expect(listeners.has(INTENT_AVAILABLE_EVENT)).toBe(true);
    expect(listeners.has("maild://intent")).toBe(false);

    const emitWakeup = () => {
      for (const handler of listeners.get(INTENT_AVAILABLE_EVENT) ?? []) {
        handler({ payload: undefined });
      }
    };

    // Trigger two overlapping wakeups: only one ui_claim_intent call should be in-flight at a time.
    emitWakeup();
    emitWakeup();
    await flush();
    expect(pendingClaims).toHaveLength(1);
    expect(maxConcurrentClaims).toBe(1);

    // Resolve first intent -> next claim starts sequentially.
    pendingClaims[0]!.resolve({
      route: "message",
      account: "demo",
      folder: "INBOX",
      uid: "1",
    });
    await flush();
    expect(pendingClaims).toHaveLength(2);
    expect(received).toEqual([
      { route: "message", account: "demo", folder: "INBOX", uid: "1" },
    ]);

    // First pass hits null, then coalesced second wakeup automatically re-runs and claims intent #2.
    pendingClaims[1]!.resolve(null);
    await flush();
    expect(pendingClaims).toHaveLength(3);
    pendingClaims[2]!.resolve({
      route: "message",
      account: "demo",
      folder: "Sent",
      uid: "2",
    });
    await flush();
    expect(pendingClaims).toHaveLength(4);
    pendingClaims[3]!.resolve(null);
    await flush();

    expect(maxConcurrentClaims).toBe(1);
    expect(received).toEqual([
      { route: "message", account: "demo", folder: "INBOX", uid: "1" },
      { route: "message", account: "demo", folder: "Sent", uid: "2" },
    ]);

    // Bounded cap: a wakeup with an endlessly non-null stream stops strictly at 16 intents.
    received.length = 0;
    const baseLen = pendingClaims.length;
    emitWakeup();
    for (let i = 0; i < MAX_INTENTS_PER_DRAIN; i++) {
      await flush();
      pendingClaims[baseLen + i]!.resolve({
        route: "message",
        account: "demo",
        folder: "INBOX",
        uid: `cap-${i}`,
      });
    }
    await flush();
    expect(pendingClaims).toHaveLength(baseLen + MAX_INTENTS_PER_DRAIN);
    expect(received).toHaveLength(MAX_INTENTS_PER_DRAIN);

    unlisten();
  });

  it("early locate() while connecting stashes only the latest request and replays once on first online snapshot", async () => {
    const bridge = new FakeBridge();
    const controller = new MailboxController(bridge);
    controllers.push(controller);
    const locateSpy = vi
      .spyOn(bridge.mailbox, "locate")
      .mockImplementation(async ({ account, folder: f, uid }) =>
        message(f, uid, { account }),
      );

    controller.acceptSnapshot(connectingSnapshot);

    // Two intents arrive before online: neither hits daemon, only the latest is kept.
    await controller.locate("demo", "10", "INBOX");
    await controller.locate("demo", "42", "Sent");
    expect(locateSpy).not.toHaveBeenCalled();
    expect(controller.state.detailError).toBeNull();

    // First online snapshot replays only the latest stashed locate.
    controller.acceptSnapshot(online);
    await flush();

    expect(locateSpy).toHaveBeenCalledTimes(1);
    expect(locateSpy).toHaveBeenCalledWith({
      account: "demo",
      folder: "Sent",
      uid: "42",
    });
    expect(controller.state.scope).toMatchObject({
      kind: "folder",
      account: "demo",
      folder: "Sent",
    });
    expect(controller.state.selected).toEqual({
      account: "demo",
      folder: "Sent",
      uid: "42",
    });

    // Resolve follow-up detail request cleanly.
    bridge.detailRequests.at(-1)?.d.resolve(message("Sent", "42"));
    await flush();
    expect(controller.state.detail?.uid).toBe("42");

    // Subsequent online snapshot does not replay pendingLocate again.
    controller.acceptSnapshot({ ...online, revision: 2 });
    await flush();
    expect(locateSpy).toHaveBeenCalledTimes(1);
  });

  it("clears pendingLocate on explicit user navigation or stop() before online", async () => {
    const bridge = new FakeBridge();
    const controller = new MailboxController(bridge);
    controllers.push(controller);
    const locateSpy = vi.spyOn(bridge.mailbox, "locate");

    controller.acceptSnapshot(connectingSnapshot);
    await controller.locate("demo", "42", "INBOX");
    // Explicit scope navigation supersedes the stashed locate.
    controller.selectSmart("starred");

    controller.acceptSnapshot(online);
    await flush();

    expect(locateSpy).not.toHaveBeenCalled();
    expect(controller.state.scope).toEqual({ kind: "smart", name: "starred" });

    // Also verify stop() clears pendingLocate cleanly.
    const controller2 = new MailboxController(bridge);
    controller2.acceptSnapshot(connectingSnapshot);
    await controller2.locate("demo", "99", "INBOX");
    controller2.stop();
    controller2.acceptSnapshot(online);
    await flush();
    expect(locateSpy).not.toHaveBeenCalled();
  });

  it("end-to-end cold start: Host claims OpenIntent::Message while connecting, stashes locate, and opens message on online", async () => {
    const bridge = new FakeBridge();
    bridge.snapshot = async () => connectingSnapshot;
    const queued: Array<OpenIntent | null> = [
      { route: "message", account: "demo", folder: "INBOX", uid: "77" },
      null,
    ];
    bridge.claimIntent = vi.fn(async () => queued.shift() ?? null);
    const locateSpy = vi
      .spyOn(bridge.mailbox, "locate")
      .mockResolvedValue(message("INBOX", "77", { subject: "Cold-start target" }));

    const host = setupCoreHost(bridge);
    const controller = new MailboxController(bridge);
    controllers.push(controller);
    host.state.subscribe(() => {
      controller.acceptSnapshot(host.state.getSnapshot().snapshot);
    });
    host.onIntent((intent) => {
      if (intent.route === "message" || intent.route === "inbox") {
        void followMailIntent(
          controller,
          intent,
          async () => {},
          () => host.openView("maild.mailbox.workspace"),
          () => {},
        );
      }
    });

    await host.start();
    await flush();
    expect(bridge.claimIntent).toHaveBeenCalledTimes(2);
    expect(locateSpy).not.toHaveBeenCalled();

    // Daemon finishes auth handshake and transitions to online.
    bridge.snapshotHandler?.(online);
    await flush();

    expect(locateSpy).toHaveBeenCalledOnce();
    expect(locateSpy).toHaveBeenCalledWith({
      account: "demo",
      folder: "INBOX",
      uid: "77",
    });
    expect(controller.state.selected).toEqual({
      account: "demo",
      folder: "INBOX",
      uid: "77",
    });
    for (const req of bridge.folderRequests) {
      req.d.resolve([folder("INBOX", "inbox")]);
    }
    for (const req of bridge.pageRequests) {
      req.d.resolve({ messages: [summary("INBOX", "77")], total: 1 });
    }
    bridge.detailRequests.at(-1)?.d.resolve(
      message("INBOX", "77", { subject: "Cold-start target" }),
    );
    await flush();
    expect(controller.state.detail?.subject).toBe("Cold-start target");
    host.stop();
  });
});
