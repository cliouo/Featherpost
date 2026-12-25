import { m } from "@featherpost/i18n/messages";
import {
  bilingualKeywords,
  identityFailureText,
  lifecycleLabel,
  packageText,
  permissionLabel,
  useUiLocale,
} from "../i18n";
import { useEffect, useLayoutEffect, useState } from "react";
import { SettingsController } from "./controller";
import { Dialog } from "../mailbox/Dialog";
import { pluralRules } from "../mailbox/format";
import { SectionSkeleton, preloadable } from "../app/preloadable";
import { preloadReadingPrivacySection } from "../mailbox";

import type { Host } from "../host/host";
import { useExternal, useStore } from "../host/hooks";
import type { Bundle, ViewProps } from "../host/types";
import { Appearance } from "./Appearance";
import { LanguageController } from "./language";
import { Icon } from "../app/Icon";
import { BRAND } from "../brand";
import { STUDIO_SHORTCUT_KEYS } from "../shortcuts";
import { Switch } from "../ui/Switch";
import { StudioTooltip } from "../ui/Tooltip";
import { SETTINGS_VIEW } from "../views";
import "./forms.css";
import "./settings.css";

export { SETTINGS_VIEW };

const useIsoLayoutEffect =
  typeof window !== "undefined" ? useLayoutEffect : useEffect;

const PreloadableAccounts = preloadable(
  () => import("./Accounts").then((mod) => mod.Accounts),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableAddresses = preloadable(
  () => import("./Addresses").then((mod) => mod.Addresses),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableNetworkProxy = preloadable(
  () => import("./NetworkProxy").then((mod) => mod.NetworkProxy),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableNotifications = preloadable(
  () => import("./Notifications").then((mod) => mod.Notifications),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableDeclutter = preloadable(
  () => import("./Declutter").then((mod) => mod.Declutter),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableTranslation = preloadable(
  () => import("./Translation.tsx").then((mod) => mod.Translation),
  { fallback: () => <SectionSkeleton /> },
);
const PreloadableManagedExtensions = preloadable(
  () => import("./Extensions").then((mod) => mod.Extensions),
  { fallback: () => <SectionSkeleton /> },
);

const SECTION_PRELOADERS: Readonly<Record<string, () => Promise<unknown>>> = {
  "maild.settings.accounts": () => PreloadableAccounts.preload(),
  "maild.mailbox.reading-privacy": () => preloadReadingPrivacySection(),
  "maild.settings.notifications": () => PreloadableNotifications.preload(),
  "maild.settings.declutter": () => PreloadableDeclutter.preload(),
  "maild.settings.addresses": () => PreloadableAddresses.preload(),
  "maild.settings.extensions": () => PreloadableManagedExtensions.preload(),
  "maild.settings.network": () => PreloadableNetworkProxy.preload(),
  "maild.settings.translation": () => PreloadableTranslation.preload(),
};

export function preloadSettingsSection(sectionId: string): Promise<unknown> {
  const loader = SECTION_PRELOADERS[sectionId];
  return loader ? loader() : Promise.resolve();
}

// i18n-lint-allow-cjk: 全角加号是按钮的装饰图标（aria-hidden），不是文案
const PLUS = "＋";

function plural(count: number, one: () => string, other: () => string) {
  return pluralRules().select(count) === "one" ? one() : other();
}

/** 各设置分区的说明；存消息函数，渲染时按当前语言取值。 */
function sectionHasCachedData(
  sectionId: string | undefined,
  state: ReturnType<SettingsController["store"]["getSnapshot"]>,
): boolean {
  switch (sectionId) {
    case "maild.settings.accounts":
      return state.profiles !== null;
    case "maild.settings.notifications":
      return state.rules !== null;
    case "maild.settings.addresses":
      return state.addresses !== null;
    case "maild.settings.extensions":
      return state.packages !== null;
    case "maild.settings.network":
      return state.proxyDraft !== null || state.proxyUnsupported;
    case "maild.settings.translation":
      return state.translationDraft !== null;
    default:
      return true;
  }
}

const descriptions: Record<string, () => string> = {
  "maild.settings.accounts": m.studio_settings_description_accounts,
  "maild.settings.appearance": m.studio_settings_description_appearance,
  "maild.settings.notifications": m.studio_settings_description_notifications,
  "maild.settings.declutter": m.studio_settings_description_declutter,
  "maild.settings.addresses": m.studio_settings_description_addresses,
  "maild.settings.extensions": m.studio_settings_description_extensions,
  "maild.settings.network": m.studio_settings_description_network,
  "maild.settings.translation": m.studio_settings_description_translation,
  "maild.settings.connection": m.studio_settings_description_connection,
};

function Row({
  title,
  description,
  children,
}: {
  title: string;
  description?: string;
  children?: React.ReactNode;
}) {
  return (
    <div className="setting-row">
      <div className="setting-copy">
        <strong>{title}</strong>
        {description && <p>{description}</p>}
      </div>
      {children}
    </div>
  );
}

export function settingsModule(
  host: Host,
  controller = new SettingsController(host.bridge.settings),
  language = new LanguageController(host.bridge.locale),
  options?: { attachHostListeners?: boolean },
): Bundle {
  const attachHostListeners = options?.attachHostListeners ?? true;
  // ADR-0048：语言选择与默认前端共用一个控制器；偏好归 daemon。
  language.start();

  function Connection(_props: ViewProps) {
    useUiLocale();
    const { snapshot, frontendInfo, frontendInfoError } = useStore(host.state);
    const [opening, setOpening] = useState(false);
    const [recoveryError, setRecoveryError] = useState<string | null>(null);
    useEffect(() => {
      if (snapshot.phase === "online") {
        void host.ensureFrontendInfo();
      }
    }, [snapshot.phase, snapshot.connection_epoch]);
    const canOpenRecovery =
      snapshot.phase === "online" || Boolean(host.bridge.settings.openRecovery);
    async function openRecovery() {
      if (opening || !canOpenRecovery) return;
      setOpening(true);
      setRecoveryError(null);
      try {
        if (snapshot.phase === "online") {
          try {
            await host.bridge.settings.packageAction({ action: "recovery" });
          } catch (error) {
            if (!host.bridge.settings.openRecovery) throw error;
            await host.bridge.settings.openRecovery();
          }
        } else if (host.bridge.settings.openRecovery) {
          await host.bridge.settings.openRecovery();
        }
      } catch {
        setRecoveryError(
          m.studio_connection_recovery_error({ app: BRAND.appBundleName }),
        );
      } finally {
        setOpening(false);
      }
    }
    return (
      <>
        <h2>{m.studio_settings_section_connection()}</h2>
        <p className="page-intro">{m.studio_connection_intro()}</p>
        <p className="group-note">{m.studio_connection_backup_note()}</p>
        <p className="page-intro">{m.studio_connection_frontend_intro()}</p>
        <Row
          title={m.studio_connection_daemon()}
          description={
            snapshot.version
              ? `maild ${snapshot.version}`
              : m.studio_connection_version_unknown()
          }
        >
          <span className={`tag${snapshot.phase === "online" ? "" : " warn"}`}>
            {phaseLabel(snapshot.phase)}
          </span>
        </Row>
        <Row
          title={m.studio_connection_principal()}
          description={
            snapshot.principal ??
            identityFailureText(snapshot) ??
            m.studio_connection_unbound()
          }
        >
          <span className={`tag${snapshot.principal ? "" : " warn"}`}>
            {snapshot.principal
              ? m.studio_connection_principal_frontend()
              : m.studio_connection_unbound()}
          </span>
        </Row>
        <Row title={m.studio_connection_recovery()} description={snapshot.phase === "online"
          ? m.studio_connection_recovery_online()
          : m.studio_connection_recovery_offline({ app: BRAND.appBundleName })}>
          <button type="button" className="secondary" disabled={opening || !canOpenRecovery} onClick={() => void openRecovery()}>
            {opening ? m.studio_connection_opening() : m.studio_connection_open_recovery()}
          </button>
        </Row>
        {recoveryError && <p className="group-note" role="alert">{recoveryError}</p>}
        {frontendInfo && (
          <>
            <Row
              title={packageText(frontendInfo).name}
              description={[packageText(frontendInfo).description, `${frontendInfo.id} · ${frontendInfo.version} · ${lifecycleLabel(frontendInfo.lifecycle)}`].filter(Boolean).join(" — ")}
            >
              <span className="tag">
                {frontendInfo.is_default
                  ? m.studio_connection_default_frontend()
                  : m.studio_connection_default_other({
                      frontend: frontendInfo.default_frontend,
                    })}
              </span>
            </Row>
            <div className="section-label">
              {m.studio_connection_permissions()}
            </div>
            {[
              ...frontendInfo.permissions,
              ...frontendInfo.capabilities.flatMap(routeToWords),
            ]
              .filter((word, index, all) => all.indexOf(word) === index)
              .sort()
              .map((word) => (
                <Row
                  key={word}
                  title={permissionLabel(word)}
                  description={word}
                />
              ))}
          </>
        )}
        {frontendInfoError && <p className="group-note">{frontendInfoError}</p>}
      </>
    );
  }

  function Extensions(_props: ViewProps) {
    useUiLocale();
    const registry = useExternal(
      host.registry.subscribe,
      host.registry.getSnapshot,
    );
    const { diagnostics } = useStore(host.state);
    // 已注册的模块从注册表来（含贡献数）；停用的可选模块从宿主来（只有名字）。
    const rows = [
      ...registry.modules,
      ...host
        .optionalModules()
        .filter((module) => !module.enabled)
        .map((module) => ({
          moduleId: module.moduleId,
          title: module.title,
          builtin: false,
          contributions: 0,
        })),
    ].sort(
      (a, b) =>
        Number(b.builtin) - Number(a.builtin) ||
        a.moduleId.localeCompare(b.moduleId),
    );
    return (
      <>
        <p className="group-note">{m.studio_extensions_note()}</p>
        {rows.map((module) => {
          const enabled =
            host.isModuleEnabled(module.moduleId) || module.builtin;
          return (
            <Row
              key={module.moduleId}
              title={module.title}
              description={`${module.moduleId}${
                enabled
                  ? ` · ${plural(
                      module.contributions,
                      () =>
                        m.studio_extensions_contributions_one({
                          count: module.contributions,
                        }),
                      () =>
                        m.studio_extensions_contributions_other({
                          count: module.contributions,
                        }),
                    )}`
                  : ""
              }`}
            >
              {module.builtin ? (
                <span className="tag">{m.studio_extensions_builtin()}</span>
              ) : (
                <Switch
                  checked={enabled}
                  aria-label={m.studio_extensions_enable({
                    module: module.title,
                  })}
                  onCheckedChange={(next) =>
                    host.setModuleEnabled(module.moduleId, next)
                  }
                />
              )}
            </Row>
          );
        })}
        {diagnostics.length > 0 && (
          <>
            <div className="section-label">
              {m.studio_extensions_diagnostics()}
            </div>
            {diagnostics.map((line, index) => (
              <p key={index} className="group-note">
                {line}
              </p>
            ))}
          </>
        )}
      </>
    );
  }

  function Page(_props: ViewProps) {
    useUiLocale();
    const registry = useExternal(
      host.registry.subscribe,
      host.registry.getSnapshot,
    );
    const sections = registry.settings.map(({ value }) => value);
    const state = useStore(controller.store);
    const active =
      sections.find((section) => section.id === state.section) ?? sections[0];
    useIsoLayoutEffect(() => {
      document.body.dataset.studioSettings = "true";
      return () => {
        delete document.body.dataset.studioSettings;
      };
    }, []);
    useEffect(() => {
      void controller.load();
    }, []);
    // 进入设置页后按空闲顺序预热所有子分区 JS chunk（零 RPC），避免快速点击「翻译」等重分区时闪骨架。
    useEffect(() => {
      if (typeof window === "undefined") return;
      let cancelled = false;
      let idleId: number | null = null;
      const loaders = Object.values(SECTION_PRELOADERS);
      const schedule = (fn: () => void) => {
        const ric = (
          window as unknown as {
            requestIdleCallback?: (
              cb: () => void,
              opts?: { timeout: number },
            ) => number;
          }
        ).requestIdleCallback;
        if (typeof ric === "function") {
          idleId = ric(fn, { timeout: 600 });
        } else {
          idleId = window.setTimeout(fn, 40);
        }
      };
      const runNext = (index: number) => {
        if (cancelled || index >= loaders.length) return;
        void loaders[index]!()
          .catch(() => {})
          .finally(() => {
            if (!cancelled && index + 1 < loaders.length) {
              schedule(() => runNext(index + 1));
            }
          });
      };
      schedule(() => runNext(0));
      return () => {
        cancelled = true;
        if (idleId !== null) {
          const cic = (
            window as unknown as { cancelIdleCallback?: (id: number) => void }
          ).cancelIdleCallback;
          if (typeof cic === "function") cic(idleId);
          else window.clearTimeout(idleId);
        }
      };
    }, []);
    const navigate = (id: string) => {
      if (id === active?.id) return;
      controller.selectSection(id);
    };
    const Section = active?.render;
    const accounts = active?.id === "maild.settings.accounts";
    const refreshDisabled = state.busy || state.loading || state.closeLocked || (!state.online && active?.id !== "maild.settings.translation") || controller.dirty;
    const refresh = () => void (state.section === "maild.settings.extensions" ? controller.reconcilePackages() : controller.load());
    const showProgress =
      state.busy || (state.loading && !sectionHasCachedData(active?.id, state));
    const progressBadge = showProgress ? (
      <span className="settings-progress" role="status">
        {state.busy ? m.studio_settings_busy() : m.studio_settings_loading()}
      </span>
    ) : null;
    return (
      <div className="page settings-page studio-settings">
        <header className="studio-settings-topbar" data-tauri-drag-region>
          <div className="studio-brand" data-tauri-drag-region>
            <svg className="brand-feather" viewBox="0 0 24 24" fill="none" aria-hidden="true">
              <path d="M20 3C11 1 4 8 5 17l-2 4 5-2C17 20 22 12 20 3ZM5 19 16 7M9 15v-5M9 15h5" />
            </svg>
            <strong data-tauri-drag-region>Featherpost</strong>
          </div>
          <span className="studio-settings-location" data-tauri-drag-region>{m.studio_settings_title()}</span>
          <button type="button" className="secondary studio-return" onClick={() => host.openRole("mailbox")}>
            <Icon name="back" />{m.studio_settings_back()}
          </button>
        </header>
        <div className="settings-layout">
          <nav className="settings-nav" aria-label={m.studio_settings_nav_label()}>
            <h1>{m.studio_settings_title()}</h1>
            {[
              { label: m.studio_settings_group_mail(), rows: sections.filter(section => (section.order ?? 0) < 70) },
              { label: m.studio_settings_group_app(), rows: sections.filter(section => (section.order ?? 0) >= 70) },
            ].map(group => group.rows.length > 0 && (
              <div className="studio-settings-nav-group" key={group.label}>
                <p>{group.label}</p>
                {group.rows.map(section => (
                  <button key={section.id} type="button" className={section.id === active?.id ? "active" : ""}
                    disabled={state.closeLocked} aria-current={section.id === active?.id ? "page" : undefined}
                    onPointerEnter={() => void preloadSettingsSection(section.id)}
                    onFocus={() => void preloadSettingsSection(section.id)}
                    onClick={() => navigate(section.id)}>
                    <span>{section.title}</span>
                    {section.id === "maild.settings.accounts" && state.profiles !== null && <small>{state.profiles.length}</small>}
                  </button>
                ))}
              </div>
            ))}
            <div className="studio-settings-nav-footer">
              <strong>Featherpost Studio</strong>
              <span><i className={state.online ? "status-dot" : "status-dot warn"} />{state.online ? m.studio_settings_daemon_online() : m.studio_settings_daemon_offline()}</span>
            </div>
          </nav>
          <div className="settings-content">
            <div className="page-column">
              <div className="studio-settings-heading">
                <div>
                  <div className="studio-settings-title"><h2>{active ? active.title : m.studio_settings_title()}</h2>
                    {accounts && state.profiles !== null && <span>{plural(state.profiles.length, () => m.studio_mailbox_count_one({ count: state.profiles!.length }), () => m.studio_mailbox_count_other({ count: state.profiles!.length }))}</span>}
                  </div>
                  {active && Object.prototype.hasOwnProperty.call(descriptions, active.id) && <p>{descriptions[active.id]()}</p>}
                </div>
                {accounts ? (
                  <div className="studio-heading-actions">
                    {progressBadge}
                    <button type="button" className="primary" disabled={!state.online || state.busy || state.loading || state.closeLocked || state.profiles === null}
                      onClick={() => { controller.runAfterLeave(() => controller.beginAccount()); }}>
                      <span aria-hidden="true">{PLUS}</span> {m.studio_account_add_mailbox()}
                    </button>
                  </div>
                ) : active?.id === "maild.settings.appearance" ? (
                  <div className="studio-heading-actions">{progressBadge}<span className="studio-instant">✓ {m.studio_settings_instant()}</span>
                    <StudioTooltip label={m.studio_settings_refresh_label()} roleType="label" side="bottom">
                      <button type="button" className="text-button" aria-label={m.studio_settings_refresh_label()} disabled={refreshDisabled} onClick={refresh}><Icon name="refresh" /></button>
                    </StudioTooltip>
                  </div>
                ) : (
                  <div className="studio-heading-actions">
                    {progressBadge}
                    <button type="button" className="text-button" disabled={refreshDisabled} onClick={refresh}><Icon name="refresh" />{m.studio_settings_refresh()}</button>
                  </div>
                )}
              </div>
              {!state.online && <p className="settings-alert" role="status">{m.studio_settings_offline()}</p>}
              {state.error && <p className="settings-alert" role="alert">{state.error}</p>}
              {state.notice && <p className="settings-alert settings-notice" role="status">{state.notice}</p>}
              <fieldset key={active?.id} disabled={state.closeLocked} className={accounts || active?.id === "maild.settings.appearance" ? "studio-section-bare" : "studio-settings-section"}>
                {Section && <Section active />}
              </fieldset>
            </div>
          </div>
        </div>
        {state.confirm && (
          <Dialog
            title={state.confirm.title}
            onClose={() => controller.cancelConfirmation()}
          >
            <p className="settings-confirm-copy">{state.confirm.body}</p>
            <div className="settings-actions">
              <button
                className="secondary"
                onClick={() => controller.cancelConfirmation()}
              >
                {m.studio_settings_cancel()}
              </button>
              <button
                className={
                  state.confirm.danger ? "secondary danger" : "primary"
                }
                onClick={() => controller.confirm()}
              >
                {state.confirm.label}
              </button>
            </div>
          </Dialog>
        )}
      </div>
    );
  }

  const stopState = host.state.subscribe(() =>
    controller.connection(host.state.getSnapshot().snapshot),
  );
  controller.connection(host.state.getSnapshot().snapshot);
  const stopContext = attachHostListeners
    ? host.registerContextProvider("settings", () => {
        const s = controller.store.getSnapshot();
        return {
          section: s.section,
          dirty: controller.dirty,
        };
      })
    : () => {};
  const stopGuard = attachHostListeners
    ? host.beforeNavigate((_id, next, cancel) =>
        host.state.getSnapshot().activeViewId === SETTINGS_VIEW
          ? controller.requestLeave(next, cancel)
          : true,
      )
    : () => {};
  const stopIntent = attachHostListeners
    ? host.onIntent((intent) => {
        if (intent.route === "settings") host.openView(SETTINGS_VIEW);
      })
    : () => {};

  // 标题写成 getter：注册表保留访问器（copyContribution），切换界面语言后按当前语言重新成文。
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
        canExecute: () => {
          const s = controller.store.getSnapshot();
          return !s.busy && !s.closeLocked;
        },
        execute: () => {
          const s = controller.store.getSnapshot();
          if (s.busy || s.closeLocked) return;
          if (host.state.getSnapshot().activeViewId === SETTINGS_VIEW) {
            controller.openSetup();
            return;
          }
          host.runAfterLeave(SETTINGS_VIEW, () => {
            if (host.openView(SETTINGS_VIEW)) controller.openSetup();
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
        render: Page,
      },
    ],
    settings: [
      {
        id: "maild.settings.accounts",
        get title() {
          return m.studio_settings_section_accounts();
        },
        order: 0,
        render: () => <PreloadableAccounts controller={controller} />,
      },
      {
        id: "maild.settings.notifications",
        get title() {
          return m.studio_settings_section_notifications();
        },
        order: 50,
        render: () => <PreloadableNotifications controller={controller} />,
      },
      {
        id: "maild.settings.declutter",
        get title() {
          return m.studio_settings_section_declutter();
        },
        order: 55,
        render: () => (
          <PreloadableDeclutter host={host} controller={controller} />
        ),
      },
      {
        id: "maild.settings.addresses",
        get title() {
          return m.studio_settings_section_addresses();
        },
        order: 60,
        render: () => <PreloadableAddresses controller={controller} />,
      },
      {
        id: "maild.settings.appearance",
        get title() {
          return m.studio_settings_section_appearance();
        },
        order: 10,
        render: () => <Appearance host={host} language={language} />,
      },
      {
        id: "maild.settings.network",
        get title() {
          return m.studio_settings_section_network();
        },
        order: 80,
        render: () => <PreloadableNetworkProxy controller={controller} />,
      },
      {
        id: "maild.settings.translation",
        get title() {
          return m.studio_settings_section_translation();
        },
        order: 85,
        render: () => <PreloadableTranslation controller={controller} />,
      },
      {
        id: "maild.settings.connection",
        get title() {
          return m.studio_settings_section_connection();
        },
        order: 90,
        render: Connection,
      },
      {
        id: "maild.settings.extensions",
        get title() {
          return m.studio_settings_section_extensions();
        },
        order: 70,
        render: () => (
          <PreloadableManagedExtensions controller={controller}>
            <Extensions active />
          </PreloadableManagedExtensions>
        ),
      },
    ],
    dispose: () => {
      stopContext();
      stopIntent();
      stopGuard();
      stopState();
      language.dispose();
      controller.dispose();
    },
  };
}

function routeToWords(route: string): string[] {
  switch (route) {
    case "inbox":
    case "message":
      return ["messages_read"];
    case "compose":
      return ["messages_send"];
    case "settings":
      return ["settings_read", "settings_write"];
    default:
      return [];
  }
}

export function phaseLabel(phase: string): string {
  switch (phase) {
    case "online":
      return m.studio_phase_online();
    case "connecting":
      return m.studio_phase_connecting();
    case "synchronizing":
      return m.studio_phase_synchronizing();
    case "retry_waiting":
      return m.studio_phase_retry_waiting();
    case "stopped":
      return m.studio_phase_stopped();
    default:
      return m.studio_phase_offline();
  }
}
