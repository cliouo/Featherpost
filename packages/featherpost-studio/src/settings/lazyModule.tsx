import { m } from "@featherpost/i18n/messages";
import { useEffect, useState } from "react";

import {
  LoadErrorFallback,
  PageSkeleton,
  SectionSkeleton,
} from "../app/preloadable";
import type { Host } from "../host/host";
import type { Bundle, ViewProps } from "../host/types";
import { bilingualKeywords } from "../i18n";
import { STUDIO_SHORTCUT_KEYS } from "../shortcuts";
import { SETTINGS_VIEW } from "../views";
import type { SettingsController } from "./controller";
import type { LanguageController } from "./language";
import type { SettingsRuntimeInstance } from "./runtime";

type SettingsRuntimeModule = typeof import("./runtime");

let cachedSettingsRuntimeMod: SettingsRuntimeModule | null = null;
let preloadingSettingsRuntime: Promise<SettingsRuntimeModule | null> | null =
  null;

/**
 * Pure module preload for Settings runtime + default Accounts section.
 * Never instantiates `SettingsController` or invokes any RPC.
 */
export function preloadSettingsRuntime(
  sectionId = "maild.settings.accounts",
): Promise<SettingsRuntimeModule | null> {
  if (cachedSettingsRuntimeMod) {
    void cachedSettingsRuntimeMod.preloadSettingsSection(sectionId);
    return Promise.resolve(cachedSettingsRuntimeMod);
  }
  if (!preloadingSettingsRuntime) {
    preloadingSettingsRuntime = import("./runtime")
      .then((mod) => {
        cachedSettingsRuntimeMod = mod;
        void mod.preloadSettingsSection(sectionId);
        return mod;
      })
      .catch(() => {
        preloadingSettingsRuntime = null;
        return null;
      });
  }
  return preloadingSettingsRuntime;
}

const SETTINGS_SECTION_SPECS: ReadonlyArray<{
  id: string;
  order: number;
  title: () => string;
}> = [
  {
    id: "maild.settings.accounts",
    order: 0,
    title: m.studio_settings_section_accounts,
  },
  {
    id: "maild.settings.appearance",
    order: 10,
    title: m.studio_settings_section_appearance,
  },
  {
    id: "maild.settings.notifications",
    order: 50,
    title: m.studio_settings_section_notifications,
  },
  {
    id: "maild.settings.declutter",
    order: 55,
    title: m.studio_settings_section_declutter,
  },
  {
    id: "maild.settings.addresses",
    order: 60,
    title: m.studio_settings_section_addresses,
  },
  {
    id: "maild.settings.extensions",
    order: 70,
    title: m.studio_settings_section_extensions,
  },
  {
    id: "maild.settings.network",
    order: 80,
    title: m.studio_settings_section_network,
  },
  {
    id: "maild.settings.translation",
    order: 85,
    title: m.studio_settings_section_translation,
  },
  {
    id: "maild.settings.connection",
    order: 90,
    title: m.studio_settings_section_connection,
  },
];

/**
 * Lightweight entry proxy for Settings (`maild.settings`).
 *
 * Keeps `SettingsController`, `settings/module.tsx`, `providers.ts`, `proxy.ts`,
 * `translation.ts`, `Appearance.tsx`, `settings.css`, and `forms.css` completely
 * out of the initial boot bundle while registering all E01 commands, view, and
 * 9 section descriptors synchronously so `⌘,`, `⌘K`, `openIntent`, and window
 * `beforeClose` guards work identically from frame 1.
 */
export class LazySettingsHandle {
  private instance: SettingsRuntimeInstance | null = null;
  private loading: Promise<SettingsRuntimeInstance | null> | null = null;
  private pendingSection = "maild.settings.accounts";
  private pendingAction: ((controller: SettingsController) => void) | null =
    null;
  private disposed = false;

  constructor(
    private readonly host: Host,
    private readonly language: LanguageController,
    private readonly onChanged: () => void,
  ) {}

  getRuntime(): SettingsRuntimeInstance | null {
    return this.instance;
  }

  /**
   * Synchronously instantiates the Settings runtime when its module chunk is already cached,
   * eliminating any blank frame on first Settings navigation after preheating.
   */
  getOrCreateRuntimeSync(): SettingsRuntimeInstance | null {
    if (this.disposed) return null;
    if (this.instance) return this.instance;
    if (!cachedSettingsRuntimeMod) return null;
    const runtime = cachedSettingsRuntimeMod.createSettingsRuntime(
      this.host,
      this.language,
      this.onChanged,
    );
    this.instance = runtime;
    const queued = this.pendingAction;
    this.pendingAction = null;
    if (queued) {
      queued(runtime.controller);
    }
    return runtime;
  }

  getController(): SettingsController | null {
    return this.instance?.controller ?? null;
  }

  getCurrentSection(): string {
    return (
      this.instance?.controller.store.getSnapshot().section ??
      this.pendingSection
    );
  }

  isDirty(): boolean {
    return this.instance?.controller.dirty ?? false;
  }

  canAddAccount(): boolean {
    if (!this.instance) return true;
    const s = this.instance.controller.store.getSnapshot();
    return !s.busy && !s.closeLocked;
  }

  ensureLoaded(): Promise<SettingsRuntimeInstance | null> {
    if (this.disposed) return Promise.resolve(null);
    if (this.instance) return Promise.resolve(this.instance);
    if (this.loading) return this.loading;
    this.loading = (
      cachedSettingsRuntimeMod
        ? Promise.resolve(cachedSettingsRuntimeMod)
        : import("./runtime")
    )
      .then((mod) => {
        cachedSettingsRuntimeMod = mod;
        if (this.disposed) return null;
        if (this.instance) return this.instance;
        const runtime = mod.createSettingsRuntime(
          this.host,
          this.language,
          this.onChanged,
        );
        this.instance = runtime;
        const queued = this.pendingAction;
        this.pendingAction = null;
        if (queued) {
          queued(runtime.controller);
        }
        return runtime;
      })
      .catch(() => {
        this.loading = null;
        return null;
      });
    return this.loading;
  }

  selectSection(sectionId: string): void {
    this.pendingSection = sectionId;
    if (this.instance) {
      this.instance.controller.selectSection(sectionId);
      return;
    }
    this.pendingAction = (ctrl) => ctrl.activate(sectionId);
    void this.ensureLoaded();
  }

  activate(sectionId: string): void {
    this.pendingSection = sectionId;
    if (this.instance) {
      this.instance.controller.activate(sectionId);
      return;
    }
    this.pendingAction = (ctrl) => ctrl.activate(sectionId);
    void this.ensureLoaded();
  }

  openSetup(providerId?: string): void {
    this.pendingSection = "maild.settings.accounts";
    if (this.instance) {
      this.instance.controller.openSetup(providerId);
      return;
    }
    this.pendingAction = (ctrl) => ctrl.openSetup(providerId);
    void this.ensureLoaded();
  }

  openAccounts(): void {
    this.pendingSection = "maild.settings.accounts";
    if (this.instance) {
      this.instance.controller.openAccounts();
      return;
    }
    this.pendingAction = (ctrl) => ctrl.openAccounts();
    void this.ensureLoaded();
  }

  async beforeClose(): Promise<boolean> {
    if (!this.instance && this.loading) {
      await this.loading;
    }
    if (!this.instance) return true;
    return this.instance.controller.beforeClose();
  }

  releaseClose(): void {
    this.instance?.controller.releaseClose();
  }

  dispose(): void {
    this.disposed = true;
    this.pendingAction = null;
    if (this.instance) {
      this.instance.dispose();
      this.instance = null;
    } else {
      this.language.dispose();
    }
  }
}

export function lazySettingsModule(
  host: Host,
  handle: LazySettingsHandle,
  language: LanguageController,
): Bundle {
  // ADR-0048: Keep push locale subscription live for ⌘K language switcher;
  // await subscription BEFORE ui_bootstrap and hydrate preference directly from snapshot.
  host.registerStartupBarrier(language.start());
  const stopBootstrap = host.registerBootstrapConsumer((boot) => {
    if (boot.locale_preference) {
      language.hydrate(boot.locale_preference);
    }
  });

  const stopContext = host.registerContextProvider("settings", () => ({
    section: handle.getCurrentSection(),
    dirty: handle.isDirty(),
  }));

  const stopGuard = host.beforeNavigate((_id, next, cancel) => {
    if (host.state.getSnapshot().activeViewId !== SETTINGS_VIEW) return true;
    const ctrl = handle.getController();
    return ctrl ? ctrl.requestLeave(next, cancel) : true;
  });

  const stopIntent = host.onIntent((intent) => {
    if (intent.route === "settings") host.openView(SETTINGS_VIEW);
  });

  function LazySettingsPage(props: ViewProps) {
    const [runtime, setRuntime] = useState<SettingsRuntimeInstance | null>(() =>
      handle.getOrCreateRuntimeSync(),
    );
    const [failed, setFailed] = useState(false);
    const [attempt, setAttempt] = useState(0);
    useEffect(() => {
      if (runtime) return;
      let alive = true;
      setFailed(false);
      void handle.ensureLoaded().then((loaded) => {
        if (!alive) return;
        if (loaded) setRuntime(loaded);
        else setFailed(true);
      });
      return () => {
        alive = false;
      };
    }, [runtime, attempt]);
    if (runtime) {
      const Page = runtime.Page;
      return <Page {...props} />;
    }
    if (failed) {
      return (
        <LoadErrorFallback
          onRetry={() => setAttempt((n) => n + 1)}
          onBack={() => host.openRole("mailbox")}
        />
      );
    }
    return <PageSkeleton fullscreen />;
  }

  const makeLazySection = (sectionId: string) =>
    function LazySettingsSection(props: ViewProps) {
      const [runtime, setRuntime] = useState<SettingsRuntimeInstance | null>(
        () => handle.getOrCreateRuntimeSync(),
      );
      const [failed, setFailed] = useState(false);
      const [attempt, setAttempt] = useState(0);
      useEffect(() => {
        if (runtime) return;
        let alive = true;
        setFailed(false);
        void handle.ensureLoaded().then((loaded) => {
          if (!alive) return;
          if (loaded) setRuntime(loaded);
          else setFailed(true);
        });
        return () => {
          alive = false;
        };
      }, [runtime, attempt]);
      if (runtime) {
        const Section = runtime.sections.get(sectionId);
        return Section ? <Section {...props} /> : null;
      }
      if (failed) {
        return <LoadErrorFallback onRetry={() => setAttempt((n) => n + 1)} />;
      }
      return <SectionSkeleton />;
    };

  return {
    moduleId: "maild.settings",
    apiVersion: 1,
    get title() {
      return m.studio_settings_title();
    },
    commands: [
      {
        id: "maild.settings.open",
        get title() {
          return m.settings_command_open();
        },
        get description() {
          return m.settings_command_open_description();
        },
        get keywords() {
          return bilingualKeywords(
            m.settings_command_open,
            m.settings_command_open_keywords,
          );
        },
        shortcut: STUDIO_SHORTCUT_KEYS.openSettings,
        risk: "read",
        icon: "settings",
        locations: ["navigation", "palette"],
        order: 900,
        execute: () => {
          host.openView(SETTINGS_VIEW);
        },
      },
      {
        id: "maild.settings.add-account",
        get title() {
          return m.settings_command_add_account();
        },
        get description() {
          return m.settings_command_add_account_description();
        },
        get keywords() {
          return bilingualKeywords(
            m.settings_command_add_account,
            m.settings_command_add_account_keywords,
          );
        },
        risk: "stage",
        icon: "settings",
        locations: ["palette"],
        order: 910,
        canExecute: () => handle.canAddAccount(),
        execute: () => {
          if (!handle.canAddAccount()) return;
          if (host.state.getSnapshot().activeViewId === SETTINGS_VIEW) {
            handle.openSetup();
            return;
          }
          host.runAfterLeave(SETTINGS_VIEW, () => {
            if (host.openView(SETTINGS_VIEW)) handle.openSetup();
          });
        },
      },
    ],
    views: [
      {
        id: SETTINGS_VIEW,
        get title() {
          return m.studio_settings_title();
        },
        icon: "settings",
        role: "settings",
        order: 1000,
        render: LazySettingsPage,
      },
    ],
    settings: SETTINGS_SECTION_SPECS.map((spec) => ({
      id: spec.id,
      get title() {
        return spec.title();
      },
      order: spec.order,
      render: makeLazySection(spec.id),
    })),
    dispose: () => {
      stopBootstrap();
      stopContext();
      stopIntent();
      stopGuard();
      handle.dispose();
    },
  };
}
