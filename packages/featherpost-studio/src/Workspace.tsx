import { m } from "@featherpost/i18n/messages";
import {
  Fragment,
  memo,
  useCallback,
  useEffect,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
  type MouseEvent,
} from "react";
import { preloadable } from "./app/preloadable";
import type { Host } from "./host/host";
import { shallowEqual, useStore } from "./host/hooks";
import { useUiLocale } from "./i18n";
import { Icon } from "./app/Icon";
import {
  PAGE_SIZE,
  messageKey,
  type MailboxController,
} from "./mailbox/controller";
import type { UiSummary } from "./bridge/types";
import type { MailboxQuery } from "./mailbox/types";
import { createMessageListActions } from "./mailbox/listActions";
import {
  DEFAULT_BATCH_PILL_CLEARANCE,
  computeAnchoredScrollTop,
  useVirtualListMetrics,
  useVirtualSelectedRowScroll,
} from "./mailbox/listScroll";
import {
  COMPACT_ROW_HEIGHT,
  DEFAULT_GROUP_HEIGHT,
  DEFAULT_ROW_HEIGHT,
  computeVirtualLayout,
} from "./mailbox/virtualList";
import { pluralRules } from "./mailbox/format";
import { BatchActionPill, BatchOverlays } from "./mailbox/Actions";
import { MessageRow } from "./mailbox/MessageRow";
import type { DocumentController } from "./mailbox/document";
import type { TranslationHandle } from "./mailbox/lazyTranslation";
import type { ComposeHandle } from "./compose/lazyModule";
import { ReadingPane } from "./ReadingPane";
import { applySearchQuery, scopeContext, filterUnread } from "./navigation";
import {
  activeFilterChips,
  canonicalScopeKey,
  clearStructuredFilters,
  hasActiveSearch,
  removeFilterChip,
  type SearchFilterMeta,
} from "./searchFilters";
import { ACTIVITY } from "./views";
import { useContextMenu } from "./ContextMenu";
import { messageMenu, type MailMenuDeps } from "./menus";
import {
  senderRulePreset,
  toggleThreadMute,
  type RuleEditorPreset,
} from "./declutter";
import { useStudioActions } from "./studioActions";
import { StudioTooltip } from "./ui/Tooltip";
import { ShortcutKeys } from "./ShortcutKeys";
import {
  STUDIO_SHORTCUT_KEYS,
  isGlobalShortcutBlocked,
  isImeEvent,
  isShortcutBlockedTarget,
} from "./shortcuts";
import { isTraceEnabled, traceMilestone } from "./bridge/trace";

const PreloadableRuleEditorDialog = preloadable(() =>
  import("./settings/RuleEditorDialog").then((mod) => mod.RuleEditorDialog),
);

export { isShortcutBlockedTarget } from "./shortcuts";

const useIsoLayoutEffect =
  typeof window !== "undefined" ? useLayoutEffect : useEffect;

/** Menu actions shared by list rows and the reading pane. */
export function useMailMenu(
  controller: MailboxController,
  composer: ComposeHandle,
  extra?: Pick<MailMenuDeps, "toggleMute" | "autoDeclutterSender">,
): MailMenuDeps {
  const actions = useStudioActions();
  return {
    controller,
    reply(row, mode) {
      // Replies open inline under the message, so the message must be open.
      if (mode !== "forward") controller.selectMessage(row);
      void composer.reply(row, mode);
    },
    copy: actions.copy,
    findSender: (address) =>
      actions.findFromSender
        ? actions.findFromSender(address)
        : actions.search(address, true),
    ...extra,
  };
}

export const Workspace = memo(function Workspace({
  host,
  controller,
  documents,
  composer,
  setup,
  translation,
  onMessageRowRender,
}: {
  host: Host;
  controller: MailboxController;
  documents: DocumentController;
  composer: ComposeHandle;
  setup(): void;
  translation?: TranslationHandle;
  onMessageRowRender?: (key: string) => void;
}) {
  const locale = useUiLocale();
  // Granular selector: excludes detail/loadingDetail/detailError/selectedRow/thread*
  // so opening/loading an email detail never re-renders Workspace or its message rows.
  const s = useStore(
    controller.store,
    (state) => ({
      snapshotPhase: state.snapshot.phase,
      accounts: state.snapshot.accounts,
      scope: state.scope,
      foldersVersion: state.foldersVersion,
      profiles: state.profiles,
      rows: state.rows,
      windowStart: state.windowStart,
      total: state.total,
      loadingRows: state.loadingRows,
      loadingMore: state.loadingMore,
      rowsError: state.rowsError,
      folderError: state.folderError,
      selected: state.selected,
      checkedCount: state.checked.length,
      checkedKeys: state.checkedKeys,
      busy: state.busy,
      remote: state.remote,
      syncNotice: state.syncNotice,
      syncError: state.syncError,
    }),
    shallowEqual,
  );
  const actions = useStudioActions();
  const context = scopeContext(controller, s.scope);
  const searching = s.scope.kind === "search" && hasActiveSearch(s.scope.query);
  const unread =
    s.scope.kind === "unread" ||
    (s.scope.kind === "smart" && s.scope.name === "unread");
  const baseScope = s.scope.kind === "unread" ? s.scope.base : s.scope;
  const isStarredScope =
    baseScope.kind === "smart" && baseScope.name === "starred";
  const isAttachmentsScope =
    baseScope.kind === "smart" && baseScope.name === "attachments";
  const folderUnread = context.folder?.unseen;
  const title = searching ? m.studio_list_search_results() : context.name;
  const scopeKey = canonicalScopeKey(s.scope);
  const chips =
    s.scope.kind === "search"
      ? activeFilterChips(s.scope.query, s.scope.meta)
      : [];
  const applyNextFilterQuery = (
    nextQuery: MailboxQuery,
    nextMeta?: SearchFilterMeta,
  ) => {
    if (actions.updateSearchFilters) {
      actions.updateSearchFilters(nextQuery, nextMeta);
    } else {
      applySearchQuery(controller, nextQuery, nextMeta);
    }
  };
  const [rulePreset, setRulePreset] = useState<RuleEditorPreset | null>(null);
  const canMuteBridge = typeof host.bridge.setThreadMuted === "function";
  const canRulesBridge =
    typeof host.bridge.getInboxRules === "function" &&
    typeof host.bridge.setInboxRules === "function";
  const menu = useContextMenu(),
    menuDeps = useMailMenu(controller, composer, {
      toggleMute: canMuteBridge
        ? (row, muted) => void toggleThreadMute(host, controller, row, muted)
        : undefined,
      autoDeclutterSender: canRulesBridge
        ? (row) => setRulePreset(senderRulePreset(row.sender, row.account))
        : undefined,
    });
  const listActions = useMemo(
    () => createMessageListActions(controller),
    [controller],
  );
  const menuRef = useRef(menu);
  menuRef.current = menu;
  const menuDepsRef = useRef(menuDeps);
  menuDepsRef.current = menuDeps;

  const selectedKey = s.selected ? messageKey(s.selected) : null;
  const selectedLocalIndex = useMemo(
    () =>
      selectedKey === null
        ? -1
        : s.rows.findIndex((row) => messageKey(row) === selectedKey),
    [s.rows, selectedKey],
  );
  const selectedGlobalIndex =
    selectedLocalIndex >= 0 ? s.windowStart + selectedLocalIndex : -1;

  const [scrollTop, setScrollTop] = useState(0);
  const savedScrollTopRef = useRef(0);
  const [focusedGlobalIndex, setFocusedGlobalIndex] = useState<number | null>(null);
  const focusedGlobalIndexRef = useRef<number | null>(null);
  const focusedControlRef = useRef<"open" | "check">("open");
  const listHasFocusRef = useRef(false);
  const scrollContainerRef = useRef<HTMLDivElement>(null);
  const stageRef = useRef<HTMLDivElement>(null);
  const hasBatchPill = s.checkedCount > 0;

  const handleOpenRow = useCallback(
    (key: string) => listActions.openByKey(key),
    [listActions],
  );
  const handleCheckRow = useCallback(
    (key: string, next: boolean, range: boolean) =>
      listActions.setCheckedByKey(key, next, { range }),
    [listActions],
  );
  const handleFocusRow = useCallback(
    (globalIndex: number, control: "open" | "check") => {
      listHasFocusRef.current = true;
      focusedControlRef.current = control;
      focusedGlobalIndexRef.current = globalIndex;
      setFocusedGlobalIndex(globalIndex);
    },
    [],
  );
  const handleRowContextMenu = useCallback(
    (e: MouseEvent, row: UiSummary) => {
      menuRef.current.offer(e, () => messageMenu(row, menuDepsRef.current));
    },
    [],
  );

  const todayDateString = new Date().toDateString();
  const day = useCallback(
    (at: number) =>
      new Date(at * 1000).toDateString() === todayDateString
        ? m.studio_list_day_today()
        : m.studio_list_day_earlier(),
    [todayDateString],
  );

  const density = useStore(host.state, (h) => h.preferences.density);
  const bootstrapping = useStore(host.state, (h) => h.bootstrapping);
  const listLoading =
    s.loadingRows ||
    (s.rows.length === 0 &&
      !s.rowsError &&
      (bootstrapping ||
        s.snapshotPhase === "connecting" ||
        s.snapshotPhase === "synchronizing"));
  const listOffline =
    !listLoading &&
    s.rows.length === 0 &&
    !s.rowsError &&
    s.snapshotPhase !== "online";
  const listEmpty =
    !listLoading && !listOffline && !s.rowsError && s.rows.length === 0;
  const defaultRowHeight =
    density === "compact" ? COMPACT_ROW_HEIGHT : DEFAULT_ROW_HEIGHT;
  const metrics = useVirtualListMetrics(
    scrollContainerRef,
    `${scopeKey}:${density}:${s.rows.length > 0 ? 1 : 0}:${hasBatchPill ? 1 : 0}:${s.selected ? 1 : 0}`,
    {
      minBottomInset: hasBatchPill ? DEFAULT_BATCH_PILL_CLEARANCE : 0,
      defaultRowHeight,
      defaultGroupHeight: DEFAULT_GROUP_HEIGHT,
    },
  );

  const layout = useMemo(
    () =>
      computeVirtualLayout({
        rows: s.rows,
        windowStart: s.windowStart,
        total: s.total,
        scrollTop,
        viewportHeight: metrics.viewportHeight,
        rowHeight: metrics.rowHeight,
        groupHeight: metrics.groupHeight,
        dayOf: day,
      }),
    [
      s.rows,
      s.windowStart,
      s.total,
      scrollTop,
      metrics.viewportHeight,
      metrics.rowHeight,
      metrics.groupHeight,
      day,
    ],
  );

  const hasRenderedRows = layout.items.length > 0;
  useEffect(() => {
    if (!hasRenderedRows || !isTraceEnabled()) return;
    if (
      typeof document !== "undefined" &&
      document.visibilityState === "hidden"
    ) {
      traceMilestone("first_inbox_row");
      return;
    }
    let emitted = false;
    const emit = () => {
      if (emitted) return;
      emitted = true;
      traceMilestone("first_inbox_row");
    };
    if (typeof requestAnimationFrame === "function") {
      const rafId = requestAnimationFrame(emit);
      // macOS WebKit throttles/suspends rAF on occluded background windows even when
      // visibilityState is not 'hidden'; race with a macrotask fallback when tracing is
      // active so first_inbox_row stays deterministic in background CI without changing
      // normal rendering behavior.
      const timerId = setTimeout(emit, 0);
      return () => {
        emitted = true;
        cancelAnimationFrame(rafId);
        clearTimeout(timerId);
      };
    }
    emit();
  }, [hasRenderedRows]);

  const prevGeometryRef = useRef({
    scopeKey,
    rowHeight: metrics.rowHeight,
    groupHeight: metrics.groupHeight,
  });
  const selectedVisibleBeforeSwitchRef = useRef(true);
  const shouldRealignOnGeometryChange = useCallback(
    () => selectedVisibleBeforeSwitchRef.current,
    [],
  );

  const {
    listRef,
    setRemoteSelectedRowRef,
    setPendingIntent,
    revealSelected,
    cancelScroll,
  } = useVirtualSelectedRowScroll<HTMLDivElement, HTMLElement>({
    selectedKey,
    selectedLocalIndex,
    scope: scopeKey,
    getRowGeometry: layout.getRowGeometry,
    totalHeight: layout.totalHeight,
    viewportHeight: metrics.viewportHeight,
    topInset: metrics.topInset,
    bottomInset: metrics.bottomInset,
    rowHeight: metrics.rowHeight,
    groupHeight: metrics.groupHeight,
    shouldRealignOnGeometryChange,
    onSyncScrollTop: (nextTop) => {
      savedScrollTopRef.current = nextTop;
      setScrollTop(nextTop);
    },
  });

  // 共享同一个 DOM ref 给 ResizeObserver、焦点保活与虚拟滚动控制器。
  const setScrollEl = useCallback(
    (el: HTMLDivElement | null) => {
      scrollContainerRef.current = el;
      (listRef as { current: HTMLDivElement | null }).current = el;
    },
    [listRef],
  );

  // 切换密度导致行高/分组头高度变化时，先保留首条可见邮件与相对像素偏移，
  // 并记录切换前选中行是否在视口内，供选中行重对齐使用。
  useIsoLayoutEffect(() => {
    const prev = prevGeometryRef.current;
    prevGeometryRef.current = {
      scopeKey,
      rowHeight: metrics.rowHeight,
      groupHeight: metrics.groupHeight,
    };
    if (
      prev.scopeKey !== scopeKey ||
      (prev.rowHeight === metrics.rowHeight &&
        prev.groupHeight === metrics.groupHeight)
    ) {
      return;
    }
    const container = scrollContainerRef.current;
    const oldScrollTop = container ? container.scrollTop : scrollTop;
    const effectiveViewport =
      container && container.clientHeight > 0
        ? container.clientHeight
        : metrics.viewportHeight;
    const oldLayout = computeVirtualLayout({
      rows: s.rows,
      windowStart: s.windowStart,
      total: s.total,
      scrollTop: oldScrollTop,
      viewportHeight: effectiveViewport,
      rowHeight: prev.rowHeight,
      groupHeight: prev.groupHeight,
      dayOf: day,
    });
    if (selectedLocalIndex >= 0) {
      const oldSelectedGeom = oldLayout.getRowGeometry(selectedLocalIndex);
      const oldVisibleTop = oldScrollTop + metrics.topInset;
      const oldVisibleBottom =
        oldScrollTop + effectiveViewport - metrics.bottomInset;
      selectedVisibleBeforeSwitchRef.current =
        oldSelectedGeom !== null &&
        oldSelectedGeom.itemBottom > oldVisibleTop &&
        oldSelectedGeom.itemTop < oldVisibleBottom;
    } else {
      selectedVisibleBeforeSwitchRef.current = false;
    }
    const anchoredTop = computeAnchoredScrollTop({
      scrollTop: oldScrollTop,
      oldLayout,
      newLayout: layout,
      windowStart: s.windowStart,
      rowCount: s.rows.length,
      oldRowHeight: prev.rowHeight,
      newRowHeight: metrics.rowHeight,
      oldGroupHeight: prev.groupHeight,
      newGroupHeight: metrics.groupHeight,
      viewportHeight: effectiveViewport,
      bottomInset: metrics.bottomInset,
    });
    cancelScroll();
    savedScrollTopRef.current = anchoredTop;
    if (container && container.scrollTop !== anchoredTop) {
      container.scrollTop = anchoredTop;
    }
    if (scrollTop !== anchoredTop) {
      setScrollTop(anchoredTop);
    }
  }, [
    cancelScroll,
    day,
    layout,
    metrics.bottomInset,
    metrics.groupHeight,
    metrics.rowHeight,
    metrics.topInset,
    metrics.viewportHeight,
    s.rows,
    s.total,
    s.windowStart,
    scopeKey,
    scrollTop,
    selectedLocalIndex,
  ]);

  // 切换作用域时复位滚动位置与焦点索引（仅作用域真正变化时触发，兼容 <Activity> 隐藏/显示）。
  const prevScopeKeyRef = useRef(scopeKey);
  useEffect(() => {
    if (prevScopeKeyRef.current === scopeKey) return;
    prevScopeKeyRef.current = scopeKey;
    savedScrollTopRef.current = 0;
    setScrollTop(0);
    focusedGlobalIndexRef.current = null;
    setFocusedGlobalIndex(null);
    if (scrollContainerRef.current) {
      scrollContainerRef.current.scrollTop = 0;
    }
  }, [scopeKey]);

  // <Activity> 从 hidden 切回 visible 时浏览器可能将 display:none 容器的 scrollTop 归零，
  // 同步恢复之前记录的滚动位置，并在隐藏/卸载时清除列表焦点标记避免切回后意外抢焦点。
  useIsoLayoutEffect(() => {
    const container = scrollContainerRef.current;
    if (
      container &&
      savedScrollTopRef.current > 0 &&
      container.scrollTop !== savedScrollTopRef.current
    ) {
      container.scrollTop = savedScrollTopRef.current;
    }
  }, []);
  useEffect(
    () => () => {
      listHasFocusRef.current = false;
    },
    [],
  );

  // 上报当前视口可见区间给控制器，供 `{scope, rev}` 失效刷新精准刷新可见窗口。
  useEffect(() => {
    controller.setVisibleRange(layout.visibleGlobalStart, layout.visibleGlobalEnd);
  }, [controller, layout.visibleGlobalStart, layout.visibleGlobalEnd]);

  // 焦点保活：若焦点原本在列表内，且因虚拟卸载或窗口刷新意外掉回 document.body，
  // 立即将焦点交还给当前挂载的目标行按钮或滚动容器（绝不掉到 document.body）。
  useLayoutEffect(() => {
    const container = scrollContainerRef.current;
    if (!container || typeof document === "undefined") return;
    const active = document.activeElement;
    const targetIdx =
      focusedGlobalIndexRef.current ??
      (selectedGlobalIndex >= 0 ? selectedGlobalIndex : null);

    if (active === container && targetIdx !== null) {
      const selector =
        focusedControlRef.current === "check"
          ? `[data-index="${targetIdx}"] .row-check`
          : `[data-index="${targetIdx}"] .message-open`;
      const targetBtn = container.querySelector<HTMLElement>(selector);
      if (targetBtn) {
        targetBtn.focus({ preventScroll: true });
      }
      return;
    }

    if (
      listHasFocusRef.current &&
      (active === null || active === document.body || active === document.documentElement)
    ) {
      const fallbackIdx =
        targetIdx !== null &&
        targetIdx >= layout.mountGlobalStart &&
        targetIdx < layout.mountGlobalEnd
          ? targetIdx
          : null;
      if (fallbackIdx !== null) {
        const selector =
          focusedControlRef.current === "check"
            ? `[data-index="${fallbackIdx}"] .row-check`
            : `[data-index="${fallbackIdx}"] .message-open`;
        const targetBtn = container.querySelector<HTMLElement>(selector);
        if (targetBtn) {
          targetBtn.focus({ preventScroll: true });
          return;
        }
      }
      container.focus({ preventScroll: true });
    }
  }, [layout.mountGlobalStart, layout.mountGlobalEnd, selectedGlobalIndex]);

  const handleListScroll = useCallback(
    (e: React.UIEvent<HTMLDivElement>) => {
      const el = e.currentTarget;
      const nextTop = el.scrollTop;
      const nextLayout = computeVirtualLayout({
        rows: s.rows,
        windowStart: s.windowStart,
        total: s.total,
        scrollTop: nextTop,
        viewportHeight: el.clientHeight > 0 ? el.clientHeight : metrics.viewportHeight,
        rowHeight: metrics.rowHeight,
        groupHeight: metrics.groupHeight,
        dayOf: day,
      });

      // 关键 P1-13 焦点保护：若当前获得焦点的行即将在本次渲染中因滚出视口被卸载，
      // 必须先将焦点同步移交至滚动容器（tabIndex=-1），避免 React 卸载节点后浏览器把焦点丢给 document.body。
      const focusedIdx = focusedGlobalIndexRef.current;
      if (
        focusedIdx !== null &&
        typeof document !== "undefined" &&
        document.activeElement &&
        document.activeElement !== el &&
        el.contains(document.activeElement) &&
        (focusedIdx < nextLayout.mountGlobalStart ||
          focusedIdx >= nextLayout.mountGlobalEnd)
      ) {
        listHasFocusRef.current = true;
        el.focus({ preventScroll: true });
      }

      savedScrollTopRef.current = nextTop;
      setScrollTop(nextTop);
      controller.setVisibleRange(
        nextLayout.visibleGlobalStart,
        nextLayout.visibleGlobalEnd,
      );

      const loadedEnd = s.windowStart + s.rows.length;
      if (
        nextLayout.visibleGlobalStart > loadedEnd + PAGE_SIZE ||
        nextLayout.visibleGlobalEnd < s.windowStart - PAGE_SIZE
      ) {
        void controller.jumpToIndex(nextLayout.visibleGlobalStart);
      } else if (
        nextLayout.visibleGlobalEnd >= loadedEnd - 10 &&
        controller.canLoadMore
      ) {
        void controller.loadMore();
      } else if (
        nextLayout.visibleGlobalStart <= s.windowStart + 10 &&
        controller.canLoadPrevious
      ) {
        void controller.loadPrevious();
      }
    },
    [
      controller,
      day,
      metrics.groupHeight,
      metrics.rowHeight,
      metrics.viewportHeight,
      s.rows,
      s.total,
      s.windowStart,
    ],
  );

  const tabbableGlobalIndex = useMemo(() => {
    if (
      focusedGlobalIndex !== null &&
      focusedGlobalIndex >= layout.mountGlobalStart &&
      focusedGlobalIndex < layout.mountGlobalEnd
    ) {
      return focusedGlobalIndex;
    }
    if (
      selectedGlobalIndex >= layout.mountGlobalStart &&
      selectedGlobalIndex < layout.mountGlobalEnd
    ) {
      return selectedGlobalIndex;
    }
    return layout.items[0]?.globalIndex ?? 0;
  }, [
    focusedGlobalIndex,
    layout.items,
    layout.mountGlobalEnd,
    layout.mountGlobalStart,
    selectedGlobalIndex,
  ]);

  const restoreFocusToMessageList = useCallback(() => {
    const container = scrollContainerRef.current;
    if (!container) return;
    const targetIdx =
      focusedGlobalIndexRef.current ??
      (selectedGlobalIndex >= 0 ? selectedGlobalIndex : tabbableGlobalIndex);
    const targetBtn =
      container.querySelector<HTMLElement>(
        `[data-index="${targetIdx}"] .message-open`,
      ) ??
      container.querySelector<HTMLElement>('.message-open[tabindex="0"]') ??
      container.querySelector<HTMLElement>(".message-open");
    listHasFocusRef.current = true;
    if (targetBtn) {
      targetBtn.focus({ preventScroll: true });
    } else {
      container.focus({ preventScroll: true });
    }
  }, [selectedGlobalIndex, tabbableGlobalIndex]);

  useEffect(() => {
    const stepList = (delta: 1 | -1, repeat: boolean) => {
      const intent = { repeat, revealGroupHeader: delta < 0 };
      setPendingIntent(intent);
      const result = listActions.step(delta);
      if (result.row) {
        const snap = controller.store.getSnapshot();
        const nextLocalIdx = snap.rows.findIndex(
          (row) => messageKey(row) === messageKey(result.row!),
        );
        if (nextLocalIdx >= 0) {
          const nextGlobal = snap.windowStart + nextLocalIdx;
          focusedGlobalIndexRef.current = nextGlobal;
          setFocusedGlobalIndex(nextGlobal);
          const container = scrollContainerRef.current;
          if (
            container &&
            typeof document !== "undefined" &&
            document.activeElement &&
            container.contains(document.activeElement)
          ) {
            listHasFocusRef.current = true;
            const targetBtn = container.querySelector<HTMLElement>(
              `[data-index="${nextGlobal}"] .message-open`,
            );
            if (targetBtn) {
              targetBtn.focus({ preventScroll: true });
            } else {
              container.focus({ preventScroll: true });
            }
          }
        }
      }
      if (result.atBoundary) {
        setPendingIntent(null);
        revealSelected(intent);
      }
    };
    const key = (e: KeyboardEvent) => {
      if (
        isImeEvent(e) ||
        isGlobalShortcutBlocked(e) ||
        e.metaKey ||
        e.ctrlKey ||
        e.altKey ||
        isShortcutBlockedTarget(e.target) ||
        isShortcutBlockedTarget(document.activeElement)
      )
        return;
      if (e.key === "ArrowDown" || e.key === "j") {
        e.preventDefault();
        stepList(1, e.repeat);
      }
      if (e.key === "ArrowUp" || e.key === "k") {
        e.preventDefault();
        stepList(-1, e.repeat);
      }
      if (e.key === "Escape") {
        if (controller.store.getSnapshot().checked.length > 0) {
          e.preventDefault();
          const pill = stageRef.current?.querySelector(".batch-pill");
          const focusInPill = Boolean(
            pill &&
              typeof document !== "undefined" &&
              document.activeElement &&
              pill.contains(document.activeElement),
          );
          controller.selectLoaded(false);
          if (focusInPill) {
            restoreFocusToMessageList();
          }
        } else {
          listActions.clearOpenSelection();
        }
      }
      if (
        e.shiftKey &&
        !e.repeat &&
        (e.key === "T" || e.key === "t") &&
        translation?.available &&
        controller.store.getSnapshot().selectedRow &&
        controller.store.getSnapshot().detail
      ) {
        e.preventDefault();
        void translation.toggleTranslate(() => {
          if (actions.openSettingsSection) {
            actions.openSettingsSection("maild.settings.translation");
          } else {
            host.openRole("settings");
          }
        });
      }
    };
    window.addEventListener("keydown", key);
    return () => window.removeEventListener("keydown", key);
  }, [
    actions,
    controller,
    host,
    listActions,
    restoreFocusToMessageList,
    revealSelected,
    setPendingIntent,
    translation,
  ]);
  const total = (count: number) =>
    pluralRules().select(count) === "one"
      ? m.studio_list_total_one({ count })
      : m.studio_list_total_other({ count });
  return (
    <section className="mail-view">
      {s.syncNotice && (
        <div className="notice" role="status">
          {s.syncNotice}
        </div>
      )}
      {s.syncError && (
        <div className="notice error" role="alert">
          {s.syncError}
        </div>
      )}
      <BatchOverlays
        controller={controller}
        openActivity={() => host.openView(ACTIVITY)}
      />
      <div
        className={`mail-columns ${s.selected ? "has-selection" : ""} ${s.snapshotPhase === "online" && !s.accounts.length ? "is-onboarding" : ""}`}
      >
        <section
          className={`message-column${hasBatchPill ? " is-selecting" : ""}`}
          aria-label={m.studio_list_label()}
        >
          <header className="list-heading">
            <div className="breadcrumb">
              {context.account
                ? controller.label(context.account)
                : (context.group ??
                  (context.accounts
                    ? m.studio_scope_selected_group()
                    : m.studio_scope_all_accounts()))}
              <span>›</span>
              {context.name}
            </div>
            <h1>
              {title}
              <span className="mail-count">{s.total}</span>
            </h1>
            <div className="list-controls">
              {searching ? (
                <button
                  className="search-return text-button"
                  onClick={() => controller.exitSearch()}
                >
                  {m.studio_list_exit_search()}
                </button>
              ) : (
                <div className="filter-tabs" aria-label={m.studio_list_filter_label()}>
                  <button
                    className={!unread ? "selected" : ""}
                    aria-pressed={!unread}
                    onClick={() => filterUnread(controller, false)}
                  >
                    {m.studio_list_filter_all()}
                  </button>
                  <button
                    className={unread ? "selected" : ""}
                    aria-pressed={unread}
                    onClick={() => filterUnread(controller, true)}
                  >
                    {m.studio_list_filter_unread()}
                    {folderUnread !== undefined && <span>{folderUnread}</span>}
                  </button>
                </div>
              )}
              <StudioTooltip
                label={m.studio_list_order_title()}
                roleType="description"
                side="bottom"
              >
                <span className="list-order">
                  {m.studio_list_order()}
                </span>
              </StudioTooltip>
            </div>
            {s.scope.kind === "search" && chips.length > 0 && (
              <div
                className="search-filter-chips"
                role="group"
                aria-label={m.studio_search_chips_label()}
              >
                {chips.map((chip) => (
                  <span className="search-filter-chip" key={chip.id}>
                    <button
                      type="button"
                      className="search-filter-chip-body"
                      title={chip.label}
                      aria-label={m.studio_search_chip_edit({
                        label: chip.label,
                      })}
                      onClick={() => actions.openSearchFilters?.()}
                    >
                      <span>{chip.label}</span>
                    </button>
                    <StudioTooltip
                      label={m.studio_search_chip_remove({
                        label: chip.label,
                      })}
                      roleType="label"
                      side="bottom"
                    >
                      <button
                        type="button"
                        className="search-filter-chip-remove"
                        aria-label={m.studio_search_chip_remove({
                          label: chip.label,
                        })}
                        onClick={() => {
                          if (s.scope.kind !== "search") return;
                          const next = removeFilterChip(
                            s.scope.query,
                            s.scope.meta,
                            chip.id,
                          );
                          applyNextFilterQuery(next.query, next.meta);
                        }}
                      >
                        ×
                      </button>
                    </StudioTooltip>
                  </span>
                ))}
                <button
                  type="button"
                  className="search-filter-chips-clear"
                  onClick={() => {
                    if (s.scope.kind !== "search") return;
                    applyNextFilterQuery(clearStructuredFilters(s.scope.query));
                  }}
                >
                  {m.studio_search_chips_clear()}
                </button>
              </div>
            )}
          </header>
          {/*
            P1-13 虚拟化与页内查找取舍说明：
            为在 10 万封邮件下将挂载 DOM 严格限制在 ≤40 个 `.message-row` 并保持 JS 堆有界，
            视口外的邮件行不会挂载到 DOM，因此 WKWebView 原生页内查找（Cmd+F）仅覆盖当前视口附近已挂载行；
            全库检索请使用 Featherpost 内置搜索（`/` 或 `⌘⇧F`，直连 daemon SQLite FTS5 + `instr` 精准语义）。
          */}
          <div ref={stageRef} className="message-list-stage">
            <div
              ref={setScrollEl}
              className={`message-scroll${hasBatchPill ? " has-batch-pill" : ""}`}
              tabIndex={-1}
              aria-busy={s.loadingRows}
              onWheel={cancelScroll}
              onScroll={handleListScroll}
              onFocus={() => {
                listHasFocusRef.current = true;
              }}
              onBlur={(e) => {
                if (
                  e.relatedTarget instanceof Node &&
                  e.currentTarget.contains(e.relatedTarget)
                ) {
                  return;
                }
                if (e.relatedTarget !== null) {
                  listHasFocusRef.current = false;
                }
              }}
            >
            <div className="message-list-body">
            {s.rowsError && (
              <div className="notice error" role="alert">
                {s.rowsError}
                <button
                  className="text-button"
                  onClick={() => void controller.refresh()}
                >
                  {m.studio_list_retry()}
                </button>
              </div>
            )}
            {s.folderError && (
              <div className="notice error" role="alert">
                {s.folderError}
              </div>
            )}
            {listLoading && !s.rows.length && (
              <div
                className="fp-list-skeleton"
                role="status"
                aria-label={m.studio_list_loading()}
              >
                <div className="fp-list-skeleton-row">
                  <span className="fp-sk" style={{ width: "48%", height: "12px" }} />
                  <span className="fp-sk fp-sk-soft" style={{ width: "82%", height: "11px" }} />
                </div>
                <div className="fp-list-skeleton-row">
                  <span className="fp-sk" style={{ width: "42%", height: "12px" }} />
                  <span className="fp-sk fp-sk-soft" style={{ width: "76%", height: "11px" }} />
                </div>
                <div className="fp-list-skeleton-row">
                  <span className="fp-sk" style={{ width: "54%", height: "12px" }} />
                  <span className="fp-sk fp-sk-soft" style={{ width: "88%", height: "11px" }} />
                </div>
                <div className="fp-list-skeleton-row">
                  <span className="fp-sk" style={{ width: "38%", height: "12px" }} />
                  <span className="fp-sk fp-sk-soft" style={{ width: "70%", height: "11px" }} />
                </div>
                <div className="fp-list-skeleton-row">
                  <span className="fp-sk" style={{ width: "46%", height: "12px" }} />
                  <span className="fp-sk fp-sk-soft" style={{ width: "80%", height: "11px" }} />
                </div>
              </div>
            )}
            {listOffline && (
              <div className="empty-list" role="status">
                <Icon name="inbox" />
                <h2>{m.studio_phase_offline()}</h2>
                <p>{m.common_bridge_reason_offline()}</p>
              </div>
            )}
            {listEmpty && (
              <div className="empty-list">
                <Icon
                  name={
                    searching
                      ? "inbox"
                      : isStarredScope
                        ? "star"
                        : isAttachmentsScope
                          ? "paperclip"
                          : "inbox"
                  }
                />
                <h2>
                  {searching
                    ? m.studio_list_empty_search()
                    : unread
                      ? m.studio_list_empty_unread()
                      : isStarredScope
                        ? m.studio_list_empty_starred()
                        : isAttachmentsScope
                          ? m.studio_list_empty_attachments()
                          : m.studio_list_empty()}
                </h2>
                <p>
                  {searching
                    ? m.studio_list_empty_search_hint()
                    : !unread && isStarredScope
                      ? m.studio_list_empty_starred_hint()
                      : !unread && isAttachmentsScope
                        ? m.studio_list_empty_attachments_hint()
                        : m.studio_list_empty_hint()}
                </p>
                {searching && controller.canSearchServer && (
                  <button
                    className="text-button"
                    onClick={() => void controller.searchServer()}
                  >
                    {m.studio_list_search_server()}
                  </button>
                )}
              </div>
            )}
            {layout.items.length > 0 && (
              <div
                className="message-virtual-list"
                role="list"
                aria-label={title}
                style={{
                  paddingTop: `${layout.topSpacerPx}px`,
                  paddingBottom: `${layout.bottomSpacerPx}px`,
                }}
              >
                {layout.items.map((item) => {
                  const { row, globalIndex, groupLabel } = item;
                  const key = messageKey(row);
                  const selected = selectedKey === key;
                  const checked = s.checkedKeys.has(key);
                  const isTabbable = globalIndex === tabbableGlobalIndex;
                  const accountLabel = !context.account
                    ? controller.label(row.account)
                    : null;
                  return (
                    <Fragment key={key}>
                      {groupLabel !== null && (
                        <div className="date-group" role="presentation">
                          {groupLabel}
                        </div>
                      )}
                      <MessageRow
                        row={row}
                        rowKey={key}
                        globalIndex={globalIndex}
                        setSize={Math.max(s.total, s.windowStart + s.rows.length)}
                        selected={selected}
                        checked={checked}
                        busy={s.busy}
                        isTabbable={isTabbable}
                        accountLabel={accountLabel}
                        locale={locale}
                        onOpen={handleOpenRow}
                        onCheckedChange={handleCheckRow}
                        onRowFocus={handleFocusRow}
                        onRowContextMenu={handleRowContextMenu}
                        onRender={onMessageRowRender}
                      />
                    </Fragment>
                  );
                })}
              </div>
            )}
            {controller.canLoadMore && (
              <button
                className="load-more"
                disabled={s.loadingRows || s.loadingMore}
                onClick={() => void controller.loadMore()}
              >
                {m.studio_list_load_more()}
              </button>
            )}
            {searching && s.rows.length > 0 && controller.canSearchServer && (
              <button
                className="load-more"
                disabled={s.remote.status === "loading"}
                onClick={() => void controller.searchServer()}
              >
                {m.studio_list_search_server()}
              </button>
            )}
            {s.remote.error && (
              <div className="notice error" role="alert">
                {s.remote.error}
              </div>
            )}
            {s.remote.rows.length > 0 && (
              <>
                <p className="date-group">{m.studio_list_server_history()}</p>
                {s.remote.rows.map((row) => {
                  const key = messageKey(row);
                  const selected = selectedKey === key;
                  return (
                    <button
                      ref={selected ? setRemoteSelectedRowRef : undefined}
                      className={`remote-row ${selected ? "selected" : ""}`}
                      aria-current={selected ? "true" : undefined}
                      key={key}
                      onClick={() => listActions.openByKey(key)}
                    >
                      <strong>{row.subject || m.studio_message_no_subject()}</strong>
                      <span>
                        {row.sender} · {controller.label(row.account)}
                      </span>
                    </button>
                  );
                })}
              </>
            )}
            </div>
            </div>
            <BatchActionPill
              controller={controller}
              stageRef={stageRef}
              restoreFocus={restoreFocusToMessageList}
            />
          </div>
          <footer className="list-footer">
            <span>
              {s.loadingRows ? m.studio_list_updating() : total(s.total)}
              {unread ? ` · ${m.studio_list_footer_unread()}` : ""}
            </span>
            <span className="list-footer-shortcuts">
              <span>{m.studio_list_keyboard_hint()}</span>
              {actions.openShortcuts && (
                <StudioTooltip
                  label={m.studio_shortcuts_open()}
                  roleType="description"
                  side="top"
                >
                  <button
                    type="button"
                    className="list-footer-help"
                    aria-label={m.studio_shortcuts_open()}
                    onClick={() => actions.openShortcuts?.()}
                  >
                    <ShortcutKeys
                      shortcut={STUDIO_SHORTCUT_KEYS.openShortcuts}
                      variant="inline"
                    />
                    <span>{m.studio_list_shortcuts_button()}</span>
                  </button>
                </StudioTooltip>
              )}
            </span>
          </footer>
        </section>
        {s.snapshotPhase === "online" && !s.accounts.length ? (
          <section className="reader-column welcome-studio">
            <Icon name="inbox" />
            <h2>{m.studio_welcome_title()}</h2>
            <p>
              {m.studio_welcome_local()}
              <br />
              {m.studio_welcome_protocols()}
            </p>
            <button className="primary-button" onClick={setup}>
              {m.studio_account_add_mailbox()}
            </button>
          </section>
        ) : (
          <ReadingPane
            host={host}
            controller={controller}
            documents={documents}
            composer={composer}
            translation={translation}
            onOpenRuleEditor={setRulePreset}
          />
        )}
      </div>
      {rulePreset && (
        <PreloadableRuleEditorDialog
          host={host}
          accounts={
            s.profiles.length > 0
              ? s.profiles.map((p) => ({
                  id: p.id,
                  label: controller.label(p.id),
                }))
              : s.accounts.map((a) => ({
                  id: a.account,
                  label: controller.label(a.account),
                }))
          }
          preset={rulePreset}
          foldersByAccount={
            rulePreset.account
              ? {
                  [rulePreset.account]: controller.foldersOf(
                    rulePreset.account,
                  ),
                }
              : undefined
          }
          onClose={() => setRulePreset(null)}
        />
      )}
    </section>
  );
});
