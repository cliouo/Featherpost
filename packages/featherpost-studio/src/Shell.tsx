import { m } from "@featherpost/i18n/messages";
import { useUiLocale } from "./i18n";
import {
  Activity as ReactActivity,
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type CSSProperties,
  type Ref,
} from "react";
import { preloadable } from "./app/preloadable";
import type { Host } from "./host/host";
import { shallowEqual, useExternal, useStore } from "./host/hooks";
import { Icon } from "./app/Icon";
import { applyTheme, useDarkShell } from "./app/theme";
import type { MailboxController } from "./mailbox/controller";
import {
  preloadComposeRuntime,
  type ComposeHandle,
} from "./compose/lazyModule";
import { preloadSettingsRuntime } from "./settings/lazyModule";
import { preloadActivityView } from "./mailbox";
import { preloadSearchFilterForm } from "./SearchFilterPopover";
import { MAIL, ACTIVITY, DRAFTS_VIEW } from "./views";
import { MailboxNavigation, type NavigationHandle } from "./MailboxNavigation";
import { readStudioView, saveStudioView, type StudioView } from "./layout";
import { ContextMenuHost, useContextMenu } from "./ContextMenu";
import { SearchBar, type SearchBarHandle } from "./SearchBar";
import { ShortcutKeys } from "./ShortcutKeys";
import { folderMenu, selectionMenu } from "./menus";
import type { LanguageController } from "./settings/language";
import { SyncCount } from "./SyncCount";
import { StudioTooltip, StudioTooltipProvider } from "./ui/Tooltip";
import { usePersistentOverlay } from "./ui/zIndex";
import {
  STUDIO_SHELL_MODULE_ID,
  STUDIO_SHORTCUT_KEYS,
  formatAriaKeyShortcuts,
  isGlobalShortcutBlocked,
  isImeEvent,
  isQuestionMarkShortcut,
  isShortcutBlockedTarget,
  studioShellModule,
} from "./shortcuts";
import {
  StudioActionsContext,
  clipboardCopier,
  useStudioActions,
  type StudioActions,
} from "./studioActions";
import {
  applySearchQuery,
  folderTree,
  folderIcon,
  folderNavigationLabels,
  matchingFolderNames,
  searchMail,
  selectedFolder,
  type FolderNode,
} from "./navigation";

const PreloadableCommandPalette = preloadable(() =>
  import("./CommandPalette").then((mod) => mod.CommandPalette),
);
const PreloadableShortcutHelpDialog = preloadable(() =>
  import("./ShortcutHelpDialog").then((mod) => mod.ShortcutHelpDialog),
);

const IDLE_PREHEAT_DELAY_MS = 300;

// i18n-lint-allow-cjk: 全角加号是按钮的装饰图标（aria-hidden），不是文案
const PLUS = "＋";
const useIsoLayoutEffect =
  typeof window !== "undefined" ? useLayoutEffect : useEffect;

export { isGlobalShortcutBlocked } from "./shortcuts";

function SyncStatusButton({
  mailbox,
  online,
}: {
  mailbox: MailboxController;
  online: boolean;
}) {
  useUiLocale();
  const { syncing, syncPending } = useStore(
    mailbox.store,
    () => ({
      syncing: mailbox.isSyncing(),
      syncPending: mailbox.isSyncPending(),
    }),
    shallowEqual,
  );
  const statusLabel = syncing
    ? m.studio_sync_status_syncing()
    : online
      ? m.studio_sync_status_online()
      : m.studio_sync_status_connecting();
  return (
    <StudioTooltip
      label={m.studio_sync_now()}
      roleType="description"
      side="bottom"
    >
      <button
        type="button"
        className={`sync-status ${syncing ? "spinning" : ""}`}
        aria-label={`${statusLabel} · ${m.studio_sync_now()}`}
        disabled={!online || syncPending}
        onClick={() => void mailbox.syncNow()}
      >
        <Icon name="refresh" />
        <span>{statusLabel}</span>
      </button>
    </StudioTooltip>
  );
}

function DraftsShortcutButton({
  host,
  composer,
  active,
}: {
  host: Host;
  composer: ComposeHandle;
  active: boolean;
}) {
  useUiLocale();
  const draftTotal = useStore(composer.store, (s) => s.draftTotal);
  return (
    <StudioTooltip
      label={m.studio_drafts_label()}
      roleType="description"
      side="bottom"
    >
      <button
        className={`icon-button drafts-shortcut ${active ? "active" : ""}`}
        aria-label={
          draftTotal
            ? m.studio_drafts_label_count({ count: draftTotal })
            : m.studio_drafts_label()
        }
        onPointerEnter={() => void preloadComposeRuntime()}
        onFocus={() => void preloadComposeRuntime()}
        onClick={() => host.openView(DRAFTS_VIEW)}
      >
        <Icon name="drafts" />
        {draftTotal > 0 && <span>{draftTotal}</span>}
      </button>
    </StudioTooltip>
  );
}

function StudioToast({ host }: { host: Host }) {
  const toast = useStore(host.state, (s) => s.toast);
  const [toastText, setToastText] = useState<string | null>(null);
  const toastRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (toast) setToastText(toast);
  }, [toast]);
  usePersistentOverlay(toastRef);
  return (
    <div
      ref={toastRef}
      className={`toast${toast ? " show" : ""}`}
      role="status"
      aria-live="polite"
      aria-hidden={!toast || undefined}
    >
      {toast ?? toastText}
    </div>
  );
}

const SidebarNavigation = memo(function SidebarNavigation({
  host,
  mailbox,
  view,
  active,
  online,
  openMailbox,
  navigationRef,
  searchBarRef,
  setup,
  manageAccounts,
}: {
  host: Host;
  mailbox: MailboxController;
  view: StudioView;
  active: boolean;
  online: boolean;
  openMailbox: (action: () => void) => Promise<boolean>;
  navigationRef: Ref<NavigationHandle>;
  searchBarRef: React.RefObject<SearchBarHandle | null>;
  setup(): void;
  manageAccounts(): void;
}) {
  useUiLocale();
  const accounts = useStore(host.state, (s) => s.snapshot.accounts);
  const { syncingScopes } = useStore(
    mailbox.store,
    (s) => ({
      folders: s.folders,
      foldersVersion: s.foldersVersion,
      syncingScopes: s.syncingScopes,
    }),
    shallowEqual,
  );
  const unread = accounts.reduce(
    (n, a) =>
      n +
      mailbox
        .foldersOf(a.account)
        .filter((f) => f.role === "inbox")
        .reduce((acc, f) => acc + f.unseen, 0),
    0,
  );
  const folderActions = useMemo<FolderActions>(
    () => ({
      open: (folder) => void openMailbox(() => mailbox.selectFolder(folder)),
      openUnread: (folder) =>
        void openMailbox(() => {
          mailbox.selectFolder(folder);
          mailbox.setUnreadFilter(true);
        }),
      searchIn: (folder) => searchBarRef.current?.searchInFolder(folder),
      sync: (folder) =>
        void mailbox.syncNow({ account: folder.account, folder: folder.name }),
      canSync: (folder) => online && !mailbox.isSyncPending(folder.account),
      syncing: (folder) =>
        syncingScopes.get(folder.account)?.folder === folder.name,
    }),
    [mailbox, online, openMailbox, searchBarRef, syncingScopes],
  );
  return (
    <MailboxNavigation
      mailbox={mailbox}
      view={view}
      active={active}
      unread={unread}
      navigate={openMailbox}
      focusRef={navigationRef}
      setup={setup}
      manageAccounts={manageAccounts}
      folders={(account, filter) => (
        <FolderBranches
          nodes={folderTree(mailbox.foldersOf(account))}
          depth={0}
          filter={filter}
          matchingNames={
            filter
              ? matchingFolderNames(mailbox.foldersOf(account), filter)
              : undefined
          }
          messageContext={view === "unified"}
          active={active}
          mailbox={mailbox}
          actions={folderActions}
        />
      )}
    />
  );
});

const ActiveViewHost = memo(function ActiveViewHost({
  View,
  active = true,
}: {
  View: React.ComponentType<{ active: boolean }> | undefined;
  active?: boolean;
}) {
  return View ? <View active={active} /> : null;
});

export function Studio({
  host,
  mailbox,
  composer,
  language,
  setup,
  manageAccounts,
  openSettingsSection,
}: {
  host: Host;
  mailbox: MailboxController;
  composer: ComposeHandle;
  language?: LanguageController;
  setup(): void;
  manageAccounts(): void;
  openSettingsSection?: (sectionId: string) => void;
}) {
  // 订阅界面语言：切换时整棵树随根组件重新渲染（不重挂载、不丢状态）。
  useUiLocale();
  // 根组件仅订阅最小外壳切片：搜索输入、写信输入、邮件列表与正文变化均不触发根重渲染。
  const shellState = useStore(
    host.state,
    (s) => ({
      activeViewId: s.activeViewId,
      preferences: s.preferences,
      online: s.snapshot.phase === "online",
      identityFailure: s.snapshot.identity_failure,
      compat: s.snapshot.compat,
    }),
    shallowEqual,
  );
  const registry = useExternal(
    host.registry.subscribe,
    host.registry.getSnapshot,
  );
  const active = registry.views.find(
    (v) => v.value.id === shellState.activeViewId,
  )?.value;
  const mailView = registry.views.find((v) => v.value.id === MAIL)?.value;
  const View = active?.render;
  const MailView = mailView?.render;
  const isMailActive = shellState.activeViewId === MAIL;
  const [mailMounted, setMailMounted] = useState(isMailActive);
  if (isMailActive && !mailMounted) {
    setMailMounted(true);
  }
  const dark = useDarkShell(shellState.preferences.theme);
  const online = shellState.online;
  const [view, setView] = useState(readStudioView);
  const [paletteOpen, setPaletteOpen] = useState(false);
  const [paletteMounted, setPaletteMounted] = useState(false);
  const [shortcutsOpen, setShortcutsOpen] = useState(false);
  const [shortcutsMounted, setShortcutsMounted] = useState(false);

  const searchBarRef = useRef<SearchBarHandle>(null),
    navigation = useRef<NavigationHandle>(null),
    shortcutsTriggerRef = useRef<HTMLButtonElement>(null),
    paletteInvokerRef = useRef<HTMLElement | null>(null),
    shortcutsReturnFocusRef = useRef<HTMLElement | null>(null),
    shortcutsOpenRef = useRef(shortcutsOpen);
  shortcutsOpenRef.current = shortcutsOpen;

  useIsoLayoutEffect(() => {
    applyTheme(shellState.preferences);
  }, [shellState.preferences]);
  useIsoLayoutEffect(() => {
    document.documentElement.dataset.studioTheme = dark ? "dark" : "light";
  }, [dark]);
  useEffect(() => {
    document.title = "Featherpost Studio";
    void host.bridge.compose.ready().catch(() => {});
  }, [host]);

  // Post-first-paint sequential pure-module preheating (zero controller instantiation, zero RPCs).
  useEffect(() => {
    if (typeof window === "undefined") return;
    let cancelled = false;
    let idleId: number | null = null;
    const tasks: Array<() => Promise<unknown>> = [
      () => preloadSettingsRuntime(),
      () => preloadComposeRuntime(),
      () => preloadActivityView(),
      () => PreloadableCommandPalette.preload(),
      () => PreloadableShortcutHelpDialog.preload(),
      () => preloadSearchFilterForm(),
    ];
    const scheduleStep = (fn: () => void) => {
      const ric = (
        window as unknown as {
          requestIdleCallback?: (cb: () => void, opts?: { timeout: number }) => number;
        }
      ).requestIdleCallback;
      if (typeof ric === "function") {
        idleId = ric(fn, { timeout: 1000 });
      } else {
        idleId = window.setTimeout(fn, 60);
      }
    };
    const runNext = (index: number) => {
      if (cancelled || index >= tasks.length) return;
      void tasks[index]!()
        .catch(() => {})
        .finally(() => {
          if (!cancelled && index + 1 < tasks.length) {
            scheduleStep(() => runNext(index + 1));
          }
        });
    };
    const timer = window.setTimeout(() => {
      scheduleStep(() => runNext(0));
    }, IDLE_PREHEAT_DELAY_MS);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
      if (idleId !== null) {
        const cic = (
          window as unknown as { cancelIdleCallback?: (id: number) => void }
        ).cancelIdleCallback;
        if (typeof cic === "function") cic(idleId);
        else window.clearTimeout(idleId);
      }
    };
  }, []);

  const openMailbox = useCallback(
    (action: () => void): Promise<boolean> => {
      const current = mailbox.navigationGuard();
      return new Promise<boolean>((resolve) => {
        host.runAfterLeave(
          MAIL,
          () => {
            if (!current()) {
              resolve(false);
              return;
            }
            if (host.openView(MAIL)) {
              action();
              resolve(true);
              return;
            }
            resolve(false);
          },
          () => resolve(false),
        );
      });
    },
    [host, mailbox],
  );
  const changeView = useCallback(
    (next: StudioView) =>
      void openMailbox(() => {
        setView((previous) => {
          saveStudioView(next);
          if (next === "unified" && previous !== next) {
            mailbox.selectSmart("inbox");
          }
          return next;
        });
      }),
    [mailbox, openMailbox],
  );
  const focusSearch = useCallback(() => {
    searchBarRef.current?.focus();
  }, []);
  const focusSidebarFilter = useCallback(() => {
    navigation.current?.focus();
  }, []);
  const navigateSettingsSection = useCallback(
    (sectionId: string) => {
      if (openSettingsSection) {
        openSettingsSection(sectionId);
        return;
      }
      host.openRole("settings");
    },
    [host, openSettingsSection],
  );
  const openSearchFilters = useCallback(() => {
    searchBarRef.current?.openFilters();
  }, []);
  const runPaletteMailSearch = useCallback((query: string) => {
    searchBarRef.current?.runPaletteMailSearch(query);
  }, []);
  const openPalette = useCallback((invoker?: HTMLElement | null) => {
    const active =
      invoker ??
      (typeof document !== "undefined" &&
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null);
    paletteInvokerRef.current = active;
    setPaletteMounted(true);
    setPaletteOpen(true);
  }, []);
  const openShortcutsHelp = useCallback((invoker?: HTMLElement | null) => {
    if (shortcutsOpenRef.current) return;
    const preservedPaletteInvoker = paletteInvokerRef.current;
    paletteInvokerRef.current = null;
    const active =
      invoker ??
      preservedPaletteInvoker ??
      (typeof document !== "undefined" &&
      document.activeElement instanceof HTMLElement
        ? document.activeElement
        : null);
    shortcutsReturnFocusRef.current = active;
    setShortcutsMounted(true);
    setShortcutsOpen(true);
  }, []);
  const openShortcutsHelpRef = useRef(openShortcutsHelp);
  openShortcutsHelpRef.current = openShortcutsHelp;

  useEffect(() => {
    // Runs after child CommandPalette's close effect so handoff actions can consume
    // paletteInvokerRef first, while normal palette closes clear any stale reference.
    if (!paletteOpen) {
      paletteInvokerRef.current = null;
    }
  }, [paletteOpen]);

  useEffect(() => {
    if (host.registry.has(STUDIO_SHELL_MODULE_ID)) return;
    const handle = host.registerBuiltin(
      studioShellModule(() => openShortcutsHelpRef.current()),
    );
    return () => handle.dispose();
  }, [host]);

  const resolveShortcutsFinalFocus = useCallback((): HTMLElement | null => {
    const saved = shortcutsReturnFocusRef.current;
    shortcutsReturnFocusRef.current = null;
    const isFocusable = (el: HTMLElement | null): el is HTMLElement =>
      Boolean(
        el &&
          el.isConnected &&
          !el.hasAttribute("disabled") &&
          !el.closest("[hidden], [inert]") &&
          el !== document.body &&
          el !== document.documentElement,
      );
    if (isFocusable(saved)) {
      return saved;
    }
    if (
      typeof document !== "undefined" &&
      document.body.dataset.studioSettings === "true"
    ) {
      const settingsReturn =
        document.querySelector<HTMLElement>(".studio-return");
      if (isFocusable(settingsReturn)) return settingsReturn;
    }
    if (isFocusable(shortcutsTriggerRef.current)) {
      return shortcutsTriggerRef.current;
    }
    return null;
  }, []);

  useEffect(() => {
    const key = (e: KeyboardEvent) => {
      if (isImeEvent(e) || isGlobalShortcutBlocked(e)) return;
      if (e.metaKey || e.ctrlKey) {
        if (e.altKey) return;
        const lower = e.key.toLowerCase();
        if (lower === "k" && !e.shiftKey && !e.repeat) {
          e.preventDefault();
          openPalette();
          return;
        }
        if (lower === "f" && e.shiftKey && !e.repeat) {
          e.preventDefault();
          focusSearch();
          return;
        }
        if (lower === "l" && !e.shiftKey && !e.repeat) {
          e.preventDefault();
          focusSidebarFilter();
          return;
        }
        if (e.key === "," && !e.shiftKey && !e.repeat) {
          e.preventDefault();
          host.openRole("settings");
        }
        return;
      }
      if (
        isQuestionMarkShortcut(e) &&
        !isShortcutBlockedTarget(e.target) &&
        !isShortcutBlockedTarget(document.activeElement)
      ) {
        e.preventDefault();
        openShortcutsHelp();
        return;
      }
      // Single-character `/` mail search is strictly scoped to message list focus.
      if (!e.altKey && !e.repeat && e.key === "/") {
        const target = e.target as
          | { closest?(selector: string): Element | null }
          | null
          | undefined;
        if (
          target &&
          typeof target.closest === "function" &&
          target.closest(".message-column") &&
          !isShortcutBlockedTarget(target)
        ) {
          e.preventDefault();
          focusSearch();
        }
      }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [focusSearch, focusSidebarFilter, host, openPalette, openShortcutsHelp]);

  const actions = useMemo<StudioActions>(
    () => ({
      search(text, all = false) {
        if (searchBarRef.current) {
          searchBarRef.current.search(text, all);
          return;
        }
        void openMailbox(() => {
          const scope = mailbox.store.getSnapshot().scope;
          searchMail(mailbox, text, all ? "all" : "folder", scope);
        });
      },
      findFromSender(address) {
        if (searchBarRef.current) {
          searchBarRef.current.findFromSender(address);
          return;
        }
        void openMailbox(() => {
          applySearchQuery(mailbox, { from: address });
        });
      },
      openSearchFilters,
      updateSearchFilters(nextQuery, nextMeta) {
        void openMailbox(() => {
          applySearchQuery(mailbox, nextQuery, nextMeta);
        });
      },
      openShortcuts: () => openShortcutsHelp(),
      openSettingsSection: navigateSettingsSection,
      copy: clipboardCopier((text) => host.notify(text)),
    }),
    [
      host,
      mailbox,
      navigateSettingsSection,
      openMailbox,
      openSearchFilters,
      openShortcutsHelp,
    ],
  );

  const selectionMenuFactory = useCallback(
    (text: string) =>
      selectionMenu(text, {
        copy: actions.copy,
        search: (query) => actions.search(query, true),
      }),
    [actions],
  );

  return (
    <StudioActionsContext.Provider value={actions}>
      <StudioTooltipProvider>
        <ContextMenuHost selection={selectionMenuFactory}>
          <div className={`studio studio-${view}`} data-studio-view={view}>
            <a className="skip-link" href="#workspace">
              {m.studio_shell_skip_to_content()}
            </a>
            <header className="studio-topbar" data-tauri-drag-region>
              <div className="studio-brand" data-tauri-drag-region>
                <svg
                  className="brand-feather"
                  viewBox="0 0 24 24"
                  fill="none"
                  aria-hidden="true"
                >
                  <path d="M20 3C11 1 4 8 5 17l-2 4 5-2C17 20 22 12 20 3ZM5 19 16 7M9 15v-5M9 15h5" />
                </svg>
                <strong data-tauri-drag-region>Featherpost</strong>
              </div>
              <SearchBar
                ref={searchBarRef}
                mailbox={mailbox}
                openMailbox={openMailbox}
              />
              <div className="topbar-actions">
                <StudioTooltip
                  label={m.studio_palette_open()}
                  roleType="description"
                  side="bottom"
                  suppress={paletteOpen}
                >
                  <button
                    type="button"
                    className="palette-trigger"
                    aria-label={m.studio_palette_open()}
                    aria-keyshortcuts={formatAriaKeyShortcuts(
                      STUDIO_SHORTCUT_KEYS.openPalette,
                    )}
                    onPointerEnter={() => void PreloadableCommandPalette.preload()}
                    onFocus={() => void PreloadableCommandPalette.preload()}
                    onClick={(e) =>
                      paletteOpen
                        ? setPaletteOpen(false)
                        : openPalette(e.currentTarget)
                    }
                  >
                    <Icon name="search" />
                    <span>{m.studio_palette_open()}</span>
                    <ShortcutKeys
                      shortcut={STUDIO_SHORTCUT_KEYS.openPalette}
                      variant="inline"
                    />
                  </button>
                </StudioTooltip>
                <div
                  className="view-switch"
                  role="group"
                  aria-label={m.studio_view_switch_label()}
                >
                  <button
                    aria-pressed={view === "standard"}
                    onClick={() => changeView("standard")}
                  >
                    {m.studio_view_switch_standard()}
                  </button>
                  <button
                    aria-pressed={view === "unified"}
                    onClick={() => changeView("unified")}
                  >
                    {m.studio_view_switch_unified()}
                  </button>
                </div>
                <SyncStatusButton mailbox={mailbox} online={online} />
                <DraftsShortcutButton
                  host={host}
                  composer={composer}
                  active={shellState.activeViewId === DRAFTS_VIEW}
                />
                <StudioTooltip
                  label={m.studio_compose()}
                  shortcut={STUDIO_SHORTCUT_KEYS.composeNew}
                  roleType="description"
                  side="bottom"
                >
                  <button
                    className="compose-button"
                    onPointerEnter={() => void preloadComposeRuntime()}
                    onFocus={() => void preloadComposeRuntime()}
                    onClick={() => void composer.create()}
                  >
                    <span aria-hidden="true">{PLUS}</span> {m.studio_compose()}
                  </button>
                </StudioTooltip>
              </div>
            </header>
            <aside
              className="studio-sidebar"
              aria-label={m.studio_sidebar_label()}
            >
              <div className="sidebar-scroll">
                <SidebarNavigation
                  host={host}
                  mailbox={mailbox}
                  view={view}
                  active={shellState.activeViewId === MAIL}
                  online={online}
                  openMailbox={openMailbox}
                  navigationRef={navigation}
                  searchBarRef={searchBarRef}
                  setup={setup}
                  manageAccounts={manageAccounts}
                />
              </div>
              <footer className="sidebar-footer">
                <button
                  type="button"
                  className="add-account"
                  onPointerEnter={() => void preloadSettingsRuntime()}
                  onFocus={() => void preloadSettingsRuntime()}
                  onClick={setup}
                >
                  <span aria-hidden="true">{PLUS}</span>
                  <span className="add-account-label">
                    {m.studio_account_add()}
                  </span>
                </button>
                <StudioTooltip
                  label={m.studio_shortcuts_open()}
                  shortcut={STUDIO_SHORTCUT_KEYS.openShortcuts}
                  roleType="label"
                  side="top"
                  suppress={shortcutsOpen}
                >
                  <button
                    ref={shortcutsTriggerRef}
                    type="button"
                    className="icon-button"
                    aria-label={m.studio_shortcuts_open()}
                    onPointerEnter={() => void PreloadableShortcutHelpDialog.preload()}
                    onFocus={() => void PreloadableShortcutHelpDialog.preload()}
                    onClick={(e) => openShortcutsHelp(e.currentTarget)}
                  >
                    <Icon name="keyboard" />
                  </button>
                </StudioTooltip>
                <StudioTooltip
                  label={m.studio_view_activity()}
                  roleType="label"
                  side="top"
                >
                  <button
                    className={`icon-button${shellState.activeViewId === ACTIVITY ? " active" : ""}`}
                    aria-label={m.studio_view_activity()}
                    onPointerEnter={() => void preloadActivityView()}
                    onFocus={() => void preloadActivityView()}
                    onClick={() => host.openView(ACTIVITY)}
                  >
                    <Icon name="activity" />
                  </button>
                </StudioTooltip>
                <StudioTooltip
                  label={m.studio_sidebar_settings()}
                  shortcut={STUDIO_SHORTCUT_KEYS.openSettings}
                  roleType="label"
                  side="top"
                >
                  <button
                    className="icon-button"
                    aria-label={m.studio_sidebar_settings()}
                    onPointerEnter={() => void preloadSettingsRuntime()}
                    onFocus={() => void preloadSettingsRuntime()}
                    onClick={() => host.openRole("settings")}
                  >
                    <Icon name="settings" />
                  </button>
                </StudioTooltip>
              </footer>
            </aside>
            <main id="workspace" className="studio-workspace">
              {shellState.identityFailure && (
                <div className="notice error" role="alert">
                  {m.studio_notice_identity_failure()}
                </div>
              )}
              {(shellState.compat === "app_outdated" ||
                shellState.compat === "kernel_outdated") && (
                <div className="notice" role="alert">
                  {m.studio_notice_version_mismatch()}
                </div>
              )}
              {MailView && mailMounted && (
                <ReactActivity mode={isMailActive ? "visible" : "hidden"}>
                  <ActiveViewHost View={MailView} active={isMailActive} />
                </ReactActivity>
              )}
              {(!isMailActive || !MailView) && (
                <ActiveViewHost View={View} active />
              )}
            </main>
            {paletteMounted && (
              <PreloadableCommandPalette
                open={paletteOpen}
                onOpenChange={setPaletteOpen}
                host={host}
                mailbox={mailbox}
                composer={composer}
                view={view}
                language={language}
                focusSearch={focusSearch}
                openSearchFilters={openSearchFilters}
                focusSidebarFilter={focusSidebarFilter}
                changeView={changeView}
                openMailbox={openMailbox}
                openSettingsSection={navigateSettingsSection}
                runMailSearch={runPaletteMailSearch}
              />
            )}
            {shortcutsMounted && (
              <PreloadableShortcutHelpDialog
                open={shortcutsOpen}
                onOpenChange={setShortcutsOpen}
                host={host}
                finalFocus={resolveShortcutsFinalFocus}
              />
            )}
            <StudioToast host={host} />
          </div>
        </ContextMenuHost>
      </StudioTooltipProvider>
    </StudioActionsContext.Provider>
  );
}

type Folder = FolderNode["folder"];
interface FolderActions {
  open(folder: Folder): void;
  openUnread(folder: Folder): void;
  searchIn(folder: Folder): void;
  sync(folder: Folder): void;
  canSync(folder: Folder): boolean;
  syncing(folder: Folder): boolean;
}

function FolderBranches({
  nodes,
  depth,
  filter,
  matchingNames,
  active,
  messageContext,
  mailbox,
  actions,
}: {
  nodes: FolderNode[];
  depth: number;
  filter: string;
  matchingNames?: ReadonlySet<string>;
  active: boolean;
  messageContext?: boolean;
  mailbox: MailboxController;
  actions: FolderActions;
}) {
  useUiLocale();
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const menu = useContextMenu(),
    { copy } = useStudioActions();
  const toggle = (name: string) =>
    setCollapsed((previous) => {
      const next = new Set(previous);
      next.has(name) ? next.delete(name) : next.add(name);
      return next;
    });
  const { scope, selectedRow } = useStore(
    mailbox.store,
    (s) => ({
      scope: s.scope,
      selectedRow: messageContext ? s.selectedRow : null,
    }),
    shallowEqual,
  );
  const current = (account: string, name: string) =>
    selectedFolder(
      scope,
      account,
      name,
      messageContext ? selectedRow : undefined,
    );
  const matches = (n: FolderNode): boolean =>
    !filter ||
    !!matchingNames?.has(n.folder.name) ||
    n.children.some(matches);
  const labels = folderNavigationLabels(
    nodes.map((n) => n.folder),
    depth > 0,
  );
  return (
    <div className={`folder-branches ${depth === 0 ? "folder-directory" : ""}`}>
      {nodes.filter(matches).map(({ folder, children }) => {
        const expanded = !!filter || !collapsed.has(folder.name);
        const label = labels.get(folder)!;
        const count = folder.role === "drafts" ? folder.total : folder.unseen;
        const syncing = actions.syncing(folder);
        return (
          <div key={folder.name}>
            <div
              className={`folder-row ${depth === 0 ? "folder-root-row" : ""} ${active && current(folder.account, folder.name) ? "is-active" : ""}`}
              aria-busy={syncing || undefined}
              style={{ "--depth": depth } as CSSProperties}
              onContextMenu={(e) =>
                menu.offer(e, () =>
                  folderMenu(folder, {
                    open: () => actions.open(folder),
                    openUnread: () => actions.openUnread(folder),
                    searchIn: () => actions.searchIn(folder),
                    sync: () => actions.sync(folder),
                    canSync: actions.canSync(folder),
                    copy,
                    expansion:
                      children.length && !filter
                        ? { expanded, toggle: () => toggle(folder.name) }
                        : undefined,
                  }),
                )
              }
            >
              {children.length > 0 ? (
                <StudioTooltip
                  label={
                    expanded
                      ? m.studio_folder_collapse({ folder: label })
                      : m.studio_folder_expand({ folder: label })
                  }
                  roleType="label"
                  side="right"
                >
                  <button
                    type="button"
                    className="folder-disclosure"
                    aria-label={
                      expanded
                        ? m.studio_folder_collapse({ folder: label })
                        : m.studio_folder_expand({ folder: label })
                    }
                    aria-expanded={expanded}
                    onClick={() => toggle(folder.name)}
                  >
                    <span
                      className={expanded ? "chevron" : "chevron collapsed"}
                    >
                      ⌄
                    </span>
                  </button>
                </StudioTooltip>
              ) : (
                <span className="folder-disclosure" />
              )}
              <button
                className="folder-link"
                aria-current={
                  active && current(folder.account, folder.name)
                    ? "page"
                    : undefined
                }
                disabled={!folder.present}
                title={folder.name}
                onClick={() => actions.open(folder)}
              >
                <Icon name={folderIcon(folder)} />
                <span>{label}</span>
                <SyncCount count={count} busy={syncing} />
              </button>
            </div>
            {children.length > 0 && expanded && (
              <FolderBranches
                nodes={children}
                depth={depth + 1}
                messageContext={messageContext}
                filter={filter}
                matchingNames={matchingNames}
                active={active}
                mailbox={mailbox}
                actions={actions}
              />
            )}
          </div>
        );
      })}
    </div>
  );
}
