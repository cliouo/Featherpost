import { m } from "@featherpost/i18n/messages";
import { useEffect, useState } from "react";

import { LoadErrorFallback, PageSkeleton } from "../app/preloadable";
import { compatBlocksWrites, type MessageIdentity } from "../bridge/types";
import type { Host } from "../host/host";
import { Store } from "../host/store";
import type { Bundle } from "../host/types";
import { bilingualKeywords } from "../i18n";
import {
  STUDIO_SHORTCUT_KEYS,
  isGlobalShortcutBlocked,
  isImeEvent,
} from "../shortcuts";
import { COMPOSE_VIEW, DRAFTS_VIEW, MAIL } from "../views";
import type { ComposeController, ComposeState } from "./controller";
import type {
  ComposeBridge,
  ContactSearchSource,
  PickResult,
  ReplyMode,
} from "./types";

export interface ComposeHandle {
  readonly store: Store<ComposeState>;
  create(to?: string): Promise<void>;
  createPrefilled(prefill: {
    account?: string;
    to?: string;
    subject?: string;
    body?: string;
  }): Promise<boolean>;
  reply(identity: MessageIdentity, mode: ReplyMode): Promise<void>;
  flush(): Promise<void>;
  refresh(): Promise<void>;
  setContactSource(source: Partial<ContactSearchSource>): void;
  setBeforeClose(guard: () => Promise<boolean>): void;
  /** Returns the loaded `ComposeController` instance (or itself for a real `ComposeController`). */
  resolveController?(): ComposeController | null;
}

export function unwrapComposeController(
  handle: ComposeHandle,
): ComposeController | null {
  if (typeof handle.resolveController === "function") {
    return handle.resolveController();
  }
  return handle as unknown as ComposeController;
}

const REPLY_TITLE = {
  reply: m.compose_command_reply,
  reply_all: m.compose_command_reply_all,
  forward: m.compose_command_forward,
} as const;

const REPLY_DESCRIPTION = {
  reply: m.compose_command_reply_description,
  reply_all: m.compose_command_reply_all_description,
  forward: m.compose_command_forward_description,
} as const;

const REPLY_KEYWORDS = {
  reply: m.compose_command_reply_keywords,
  reply_all: m.compose_command_reply_all_keywords,
  forward: m.compose_command_forward_keywords,
} as const;

function initialComposeState(): ComposeState {
  return {
    draft: null,
    fields: null,
    recipients: null,
    recipientNames: {},
    revision: 0,
    savedRevision: 0,
    saving: false,
    initializing: false,
    busy: false,
    closing: false,
    uncertain: false,
    online: false,
    error: null,
    conflict: false,
    errors: {},
    confirm: null,
    senders: [],
    drafts: [],
    draftTotal: 0,
    loadingDrafts: false,
    draftsLoaded: false,
    uploads: [],
    source: null,
    inline: false,
    collapsed: false,
  };
}

type ComposeRuntimeModule = typeof import("./runtime");

let cachedComposeRuntimeMod: ComposeRuntimeModule | null = null;
let preloadingComposeRuntime: Promise<ComposeRuntimeModule | null> | null = null;

/**
 * Pure module preload for Compose & Drafts runtime.
 * Never instantiates `ComposeController` or triggers `senders()` / `drafts()` RPCs.
 */
export function preloadComposeRuntime(): Promise<ComposeRuntimeModule | null> {
  if (cachedComposeRuntimeMod) {
    return Promise.resolve(cachedComposeRuntimeMod);
  }
  if (!preloadingComposeRuntime) {
    preloadingComposeRuntime = import("./runtime")
      .then((mod) => {
        cachedComposeRuntimeMod = mod;
        return mod;
      })
      .catch(() => {
        preloadingComposeRuntime = null;
        return null;
      });
  }
  return preloadingComposeRuntime;
}

/**
 * Lightweight entry proxy for Compose & Drafts.
 *
 * Keeps `ComposeController`, `recipients.ts`, `Editor.tsx`, and `compose.css`
 * completely out of the initial boot bundle while preserving 100% of global
 * shortcuts (`⌘N`), `openIntent("compose")`, E01 `ContributionRegistry` views &
 * commands, file-drop cleanup, and window `beforeClose` guards.
 */
export class LazyComposeHandle implements ComposeHandle {
  readonly store = new Store<ComposeState>(initialComposeState());

  private loaded: ComposeController | null = null;
  private runtimeMod: ComposeRuntimeModule | null = null;
  private startTask: Promise<void> | null = null;
  private loading: Promise<{
    mod: ComposeRuntimeModule;
    controller: ComposeController;
  } | null> | null = null;
  private stopMirror: (() => void) | null = null;
  private disposed = false;

  private contactSource: Partial<ContactSearchSource> = {};
  private beforeCloseGuard: () => Promise<boolean> = async () => true;
  private leaveGuard: (
    id: string,
    next: () => void,
    cancel?: () => void,
  ) => boolean = (_id, next) => {
    next();
    return true;
  };
  private dropScopeCheck: () => boolean = () => false;
  private online = false;
  private hydratedDraftCount: number | null = null;
  private draftsLoaded = false;

  constructor(
    readonly bridge: ComposeBridge,
    private readonly navigate: (id: string) => void,
    private readonly notify: (text: string) => void,
  ) {}

  resolveController(): ComposeController | null {
    return this.loaded;
  }

  getRuntimeModule(): ComposeRuntimeModule | null {
    return this.runtimeMod;
  }

  /** 用启动快照的 `draft_count` 直接更新导航角标（零 `listDrafts` RPC，不加载 compose 分块）。 */
  hydrateDraftCount(total: number): void {
    if (!Number.isFinite(total) || total < 0) return;
    const count = Math.trunc(total);
    this.hydratedDraftCount = count;
    if (this.loaded) {
      this.loaded.hydrateDraftCount(count);
    } else {
      this.store.patch({ draftTotal: count });
    }
  }

  setOnline(online: boolean): void {
    this.online = online;
    if (this.loaded) {
      this.loaded.setOnline(online);
    } else {
      this.store.patch({ online });
    }
  }

  setContactSource(source: Partial<ContactSearchSource>): void {
    this.contactSource = { ...this.contactSource, ...source };
    this.loaded?.setContactSource(source);
  }

  setBeforeClose(guard: () => Promise<boolean>): void {
    this.beforeCloseGuard = guard;
    this.loaded?.setBeforeClose(guard);
  }

  setBeforeNavigate(
    guard: (id: string, next: () => void, cancel?: () => void) => boolean,
  ): void {
    this.leaveGuard = guard;
    this.loaded?.setBeforeNavigate(guard);
  }

  setDropScope(check: () => boolean): void {
    this.dropScopeCheck = check;
    this.loaded?.setDropScope(check);
  }

  private instantiateSync(
    mod: ComposeRuntimeModule,
    wantDrafts: boolean,
  ): { mod: ComposeRuntimeModule; controller: ComposeController } {
    if (this.loaded && this.runtimeMod) {
      if (wantDrafts && !this.draftsLoaded) {
        this.draftsLoaded = true;
        void this.loaded.refresh();
      }
      return { mod: this.runtimeMod, controller: this.loaded };
    }
    const controller = new mod.ComposeController(
      this.bridge,
      this.navigate,
      this.notify,
    );
    if (this.hydratedDraftCount !== null) {
      controller.hydrateDraftCount(this.hydratedDraftCount);
    }
    controller.setContactSource(this.contactSource);
    controller.setBeforeClose(this.beforeCloseGuard);
    controller.setBeforeNavigate(this.leaveGuard);
    controller.setDropScope(this.dropScopeCheck);
    this.draftsLoaded = wantDrafts;
    this.runtimeMod = mod;
    this.loaded = controller;
    this.stopMirror = controller.store.subscribe(() => {
      this.store.set(controller.store.getSnapshot());
    });
    controller.setOnline(this.online, { deferDrafts: !wantDrafts });
    this.store.set(controller.store.getSnapshot());
    this.startTask = controller
      .start({ attachWindowListeners: false })
      .then(() => {
        if (this.disposed) {
          controller.stop();
        }
      })
      .catch(() => {});
    return { mod, controller };
  }

  /**
   * Synchronously instantiates Compose/Drafts when the runtime chunk is already preloaded,
   * avoiding any null/blank render frame on first navigation.
   */
  getOrCreateSync(options?: { loadDrafts?: boolean }): {
    mod: ComposeRuntimeModule;
    controller: ComposeController;
  } | null {
    if (this.disposed) return null;
    if (this.loaded && this.runtimeMod) {
      if (options?.loadDrafts && !this.draftsLoaded) {
        this.draftsLoaded = true;
        void this.loaded.refresh();
      }
      return { mod: this.runtimeMod, controller: this.loaded };
    }
    if (!cachedComposeRuntimeMod) return null;
    return this.instantiateSync(
      cachedComposeRuntimeMod,
      Boolean(options?.loadDrafts),
    );
  }

  async ensureLoaded(options?: { loadDrafts?: boolean }): Promise<{
    mod: ComposeRuntimeModule;
    controller: ComposeController;
  } | null> {
    if (this.disposed) return null;
    if (this.loaded && this.runtimeMod) {
      if (this.startTask) await this.startTask;
      if (this.disposed) return null;
      if (options?.loadDrafts && !this.draftsLoaded) {
        this.draftsLoaded = true;
        void this.loaded.refresh();
      }
      return { mod: this.runtimeMod, controller: this.loaded };
    }
    if (this.loading) {
      const result = await this.loading;
      if (result && options?.loadDrafts && !this.draftsLoaded) {
        this.draftsLoaded = true;
        void result.controller.refresh();
      }
      return result;
    }
    const wantDrafts = Boolean(options?.loadDrafts);
    this.loading = (
      cachedComposeRuntimeMod
        ? Promise.resolve(cachedComposeRuntimeMod)
        : import("./runtime")
    )
      .then(async (mod) => {
        cachedComposeRuntimeMod = mod;
        if (this.disposed) return null;
        const result = this.instantiateSync(mod, wantDrafts);
        if (this.startTask) await this.startTask;
        if (this.disposed) return null;
        result.controller.setContactSource(this.contactSource);
        result.controller.setBeforeClose(this.beforeCloseGuard);
        result.controller.setBeforeNavigate(this.leaveGuard);
        result.controller.setDropScope(this.dropScopeCheck);
        this.store.set(result.controller.store.getSnapshot());
        return result;
      })
      .catch(() => {
        this.loading = null;
        return null;
      });
    return this.loading;
  }

  async create(to = ""): Promise<void> {
    const ready = await this.ensureLoaded();
    if (ready) await ready.controller.create(to);
  }

  async createPrefilled(prefill: {
    account?: string;
    to?: string;
    subject?: string;
    body?: string;
  }): Promise<boolean> {
    const ready = await this.ensureLoaded();
    return ready ? ready.controller.createPrefilled(prefill) : false;
  }

  async reply(identity: MessageIdentity, mode: ReplyMode): Promise<void> {
    const ready = await this.ensureLoaded();
    if (ready) await ready.controller.reply(identity, mode);
  }

  async flush(): Promise<void> {
    if (!this.loaded && this.loading) {
      await this.loading;
    }
    if (!this.loaded) return;
    await this.loaded.flush();
  }

  async refresh(): Promise<void> {
    const ready = await this.ensureLoaded({ loadDrafts: true });
    if (ready) await ready.controller.refresh();
  }

  handlePicked(files: PickResult[]): void {
    if (this.loaded) {
      this.loaded.handlePicked(files);
      return;
    }
    for (const f of files) {
      if ("Ok" in f) void this.bridge.release(f.Ok.token);
    }
    this.notify(m.compose_attach_no_draft());
  }

  async handleCloseRequested(): Promise<void> {
    if (!this.loaded && this.loading) {
      await this.loading;
    }
    if (this.loaded) {
      await this.loaded.closeWindow();
      return;
    }
    if (this.store.getSnapshot().closing) return;
    this.store.patch({ closing: true });
    try {
      if (!(await this.beforeCloseGuard())) {
        this.store.patch({ closing: false });
        void this.bridge.cancelClose?.().catch(() => {});
        return;
      }
      await this.bridge.close();
    } catch {
      this.store.patch({ closing: false });
      void this.bridge.cancelClose?.().catch(() => {});
    }
  }

  stop(): void {
    this.disposed = true;
    this.stopMirror?.();
    this.stopMirror = null;
    this.loaded?.stop();
    this.loaded = null;
  }
}

export function lazyComposeModule(
  host: Host,
  handle: LazyComposeHandle,
): Bundle {
  const stopOnline = host.state.subscribe(() =>
    handle.setOnline(host.state.getSnapshot().snapshot.phase === "online"),
  );
  handle.setOnline(host.state.getSnapshot().snapshot.phase === "online");

  if (host.bridge.searchContacts) {
    handle.setContactSource({
      searchContacts: (account, query, limit) =>
        host.bridge.searchContacts!(account, query, limit),
    });
  }

  const stopContext = host.registerContextProvider("compose", () => {
    const s = handle.store.getSnapshot();
    return {
      draftId: s.draft?.id ?? null,
      sendState: s.draft?.send_state ?? null,
      inline: s.inline,
      collapsed: s.collapsed,
      dirty: s.revision !== s.savedRevision,
    };
  });

  const stopIntent = host.onIntent((i) => {
    if (i.route === "compose") void handle.create();
  });

  handle.setBeforeNavigate((id, next, cancel) =>
    host.runAfterLeave(id, next, cancel),
  );

  handle.setDropScope(() => {
    const ui = host.state.getSnapshot();
    const compose = handle.store.getSnapshot();
    return (
      ui.activeViewId === COMPOSE_VIEW ||
      (ui.activeViewId === MAIL &&
        compose.inline &&
        !compose.collapsed &&
        compose.source ===
          JSON.stringify(
            ui.selection
              ? [
                  ui.selection.identity.account,
                  ui.selection.identity.folder,
                  ui.selection.identity.uid,
                ]
              : null,
          ))
    );
  });

  const stopBootstrap = host.registerBootstrapConsumer((boot) => {
    if (typeof boot.draft_count === "number") {
      handle.hydrateDraftCount(boot.draft_count);
    }
  });

  let listenersDisposed = false;
  const windowStops: Array<() => void> = [];
  const listenersReady = Promise.all([
    host.bridge.compose.onPicked((files) => {
      if (!listenersDisposed) handle.handlePicked(files);
    }),
    host.bridge.compose.onClose(() => {
      if (!listenersDisposed) void handle.handleCloseRequested();
    }),
  ])
    .then((stops) => {
      if (listenersDisposed) {
        stops.forEach((s) => s());
      } else {
        windowStops.push(...stops);
      }
    })
    .catch(() => {});
  host.registerStartupBarrier(listenersReady);

  const resolveReadingTarget = () => {
    const ui = host.state.getSnapshot();
    if (ui.activeViewId !== MAIL) return null;
    if (ui.snapshot.phase !== "online" || compatBlocksWrites(ui.snapshot))
      return null;
    const snap = host.getContextSnapshot();
    if (snap.mailbox?.busy) return null;
    return snap.mailbox
      ? snap.mailbox.selectedMessage
      : (ui.selection?.identity ?? null);
  };

  function LazyComposeWorkspace() {
    const [ready, setReady] = useState<{
      mod: ComposeRuntimeModule;
      controller: ComposeController;
    } | null>(() => handle.getOrCreateSync());
    const [failed, setFailed] = useState(false);
    const [attempt, setAttempt] = useState(0);
    useEffect(() => {
      if (ready) return;
      let alive = true;
      setFailed(false);
      void handle.ensureLoaded().then((res) => {
        if (!alive) return;
        if (res) setReady(res);
        else setFailed(true);
      });
      return () => {
        alive = false;
      };
    }, [ready, attempt]);
    if (ready) {
      const { Editor } = ready.mod;
      return <Editor controller={ready.controller} />;
    }
    if (failed) {
      return (
        <LoadErrorFallback
          onRetry={() => setAttempt((n) => n + 1)}
          onBack={() => host.openView(MAIL)}
        />
      );
    }
    return <PageSkeleton />;
  }

  function LazyDraftsWorkspace() {
    const [ready, setReady] = useState<{
      mod: ComposeRuntimeModule;
      controller: ComposeController;
    } | null>(() => handle.getOrCreateSync({ loadDrafts: true }));
    const [failed, setFailed] = useState(false);
    const [attempt, setAttempt] = useState(0);
    useEffect(() => {
      if (ready) return;
      let alive = true;
      setFailed(false);
      void handle.ensureLoaded({ loadDrafts: true }).then((res) => {
        if (!alive) return;
        if (res) setReady(res);
        else setFailed(true);
      });
      return () => {
        alive = false;
      };
    }, [ready, attempt]);
    if (ready) {
      const { DraftsView } = ready.mod;
      return <DraftsView controller={ready.controller} />;
    }
    if (failed) {
      return (
        <LoadErrorFallback
          onRetry={() => setAttempt((n) => n + 1)}
          onBack={() => host.openView(MAIL)}
        />
      );
    }
    return <PageSkeleton />;
  }

  const onKey = (e: KeyboardEvent) => {
    if (isImeEvent(e) || isGlobalShortcutBlocked(e)) return;
    if (
      (e.metaKey || e.ctrlKey) &&
      !e.altKey &&
      !e.shiftKey &&
      !e.repeat &&
      e.key.toLowerCase() === "n"
    ) {
      e.preventDefault();
      void handle.create();
    }
  };
  window.addEventListener("keydown", onKey);

  return {
    moduleId: "maild.compose",
    apiVersion: 1,
    get title() {
      return m.compose_module_title();
    },
    views: [
      {
        id: COMPOSE_VIEW,
        get title() {
          return m.compose_view_compose();
        },
        role: "compose",
        render: LazyComposeWorkspace,
      },
      {
        id: DRAFTS_VIEW,
        get title() {
          return m.compose_view_drafts();
        },
        role: "drafts",
        render: LazyDraftsWorkspace,
      },
    ],
    commands: [
      {
        id: "maild.compose.new",
        get title() {
          return m.compose_command_new();
        },
        get description() {
          return m.compose_command_new_description();
        },
        get keywords() {
          return bilingualKeywords(
            m.compose_command_new,
            m.compose_command_new_keywords,
          );
        },
        shortcut: STUDIO_SHORTCUT_KEYS.composeNew,
        risk: "stage",
        icon: "drafts",
        locations: ["navigation", "palette"],
        order: 0,
        enabledWhen: "online",
        execute: () => {
          void handle.create();
        },
      },
      {
        id: "maild.compose.open-drafts",
        get title() {
          return m.compose_drafts_title();
        },
        get description() {
          return m.compose_command_open_drafts_description();
        },
        get keywords() {
          return bilingualKeywords(
            m.compose_drafts_title,
            m.compose_command_open_drafts_keywords,
          );
        },
        risk: "read",
        icon: "drafts",
        locations: ["navigation", "palette"],
        order: 10,
        execute: () => host.openView(DRAFTS_VIEW),
      },
      ...(["reply", "reply_all", "forward"] as const).map((mode, index) => ({
        id: `maild.compose.${mode.replaceAll("_", "-")}`,
        get title() {
          return REPLY_TITLE[mode]();
        },
        get description() {
          return REPLY_DESCRIPTION[mode]();
        },
        get keywords() {
          return bilingualKeywords(REPLY_TITLE[mode], REPLY_KEYWORDS[mode]);
        },
        risk: "stage" as const,
        icon: mode === "forward" ? ("forward" as const) : ("reply" as const),
        locations: ["toolbar", "menu", "palette"] as const,
        order: 10 + index,
        enabledWhen: "online-message-selected" as const,
        canExecute: () => resolveReadingTarget() !== null,
        execute: (context: import("../host/types").CommandContext) => {
          const ui = host.state.getSnapshot();
          if (ui.activeViewId !== MAIL) return;
          if (ui.snapshot.phase !== "online" || compatBlocksWrites(ui.snapshot)) {
            host.notify(m.compose_error_offline());
            return;
          }
          const target = resolveReadingTarget();
          if (!target) return;
          if (
            context.selection &&
            (context.selection.account !== target.account ||
              context.selection.folder !== target.folder ||
              context.selection.uid !== target.uid)
          ) {
            return;
          }
          void handle.reply(target, mode);
        },
      })),
    ],
    dispose: () => {
      listenersDisposed = true;
      windowStops.splice(0).forEach((s) => s());
      stopBootstrap();
      handle.setBeforeNavigate((_id, next) => {
        next();
        return true;
      });
      stopContext();
      stopOnline();
      stopIntent();
      handle.stop();
      window.removeEventListener("keydown", onKey);
    },
  };
}
