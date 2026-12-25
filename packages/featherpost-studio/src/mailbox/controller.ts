import { m } from "@featherpost/i18n/messages";

import { folderLabel } from "../i18n";
import type {
  FolderIdentity,
  MailBridge,
  MessageIdentity,
  UiBootstrapSnapshot,
  UiFolder,
  UiMailboxInvalidation,
  UiMessage,
  UiPage,
  UiSetThreadMutedResult,
  UiSnapshot,
  UiSummary,
  UiSummaryCursor,
} from "../bridge/types";
import { compatBlocksWrites } from "../bridge/types";
import { errorCode } from "../bridge/errors";
import { Store } from "../host/store";
import {
  canonicalScopeKey,
  canonicalSearchQuery,
  hasStructuredFilters,
  type SearchFilterMeta,
} from "../searchFilters";
import type {
  BatchReport,
  IndexStatus,
  MailAction,
  MailboxQuery,
  Profile,
  Receipt,
  Scope,
  SmartFolder,
  WriteRequest,
} from "./types";
export const PAGE_SIZE = 50;
/**
 * Phase 3'B（P1-13）：前端内存滑动窗口硬上限。
 * 虚拟 DOM 只挂载 ≤40 个 `.message-row`，同时数据层通过双向 keyset 分页与远端页淘汰
 * 将常驻内存中的 `rows` 严格封顶在 `MAX_WINDOW_ROWS` 内，确保 10 万封邮件下 JS 堆有界。
 */
export const MAX_WINDOW_ROWS = 1000;
const MAX_ROWS = MAX_WINDOW_ROWS;
/** 单次可见窗口刷新最多拉取的页数（彻底消除 20 页串行 `OFFSET` 补齐风暴）。 */
const MAX_REFRESH_PAGES = 2;
const INVALIDATION_DEBOUNCE_MS = 120;
const RECONCILE_FALLBACK_MS = 60_000;
const MARK_READ_DWELL_MS = 1500;
const BACKGROUND_SYNC_POLL_MS = 1000;
const BACKGROUND_SYNC_WAIT_MS = 5 * 60 * 1000;
export const folderKey = ({ account, folder }: FolderIdentity) =>
  JSON.stringify([account, folder]);
export const messageKey = ({ account, folder, uid }: MessageIdentity) =>
  JSON.stringify([account, folder, uid]);
const scopeKey = canonicalScopeKey;
export class RequestGeneration {
  private generation = 0;
  begin() {
    const generation = ++this.generation;
    return () => generation === this.generation;
  }
  invalidate() {
    this.generation++;
  }
}
/** 服务器历史搜索（本地缓存有界，更早的邮件按需从服务器取）。 */
export interface RemoteSearch {
  status: "idle" | "loading" | "ready" | "error";
  query: string;
  accounts: string[];
  rows: UiSummary[];
  /** 已拉回本地库的远端结果（messageKey）。 */
  fetched: string[];
  error: string | null;
}
export const idleRemote = (): RemoteSearch => ({
  status: "idle",
  query: "",
  accounts: [],
  rows: [],
  fetched: [],
  error: null,
});
export interface MailboxState {
  snapshot: UiSnapshot;
  scope: Scope;
  account: string;
  folders: UiFolder[];
  foldersVersion: number;
  folder: UiFolder | null;
  profiles: Profile[];
  rows: UiSummary[];
  /** 当前有界窗口第一行在完整匹配列表中的 0-based 全局索引。 */
  windowStart: number;
  hasOlder: boolean;
  hasNewer: boolean;
  loadingPrevious: boolean;
  loadingMore: boolean;
  total: number;
  nextOffset: number;
  selected: MessageIdentity | null;
  selectedRow: UiSummary | null;
  detail: UiMessage | null;
  checked: MessageIdentity[];
  checkedKeys: ReadonlySet<string>;
  busy: boolean;
  report: BatchReport | null;
  prompt: { kind: "move" | "delete"; rows: UiSummary[] } | null;
  loadingFolders: boolean;
  loadingRows: boolean;
  loadingDetail: boolean;
  folderError: string | null;
  rowsError: string | null;
  detailError: string | null;
  index: IndexStatus | null;
  indexError: string | null;
  threadOpen: boolean;
  threadRoot: MessageIdentity | null;
  threadId: number;
  threadRows: UiSummary[];
  threadTotal: number;
  threadOffset: number;
  threadLoading: boolean;
  threadError: string | null;
  syncingScopes: ReadonlyMap<string | undefined, { folder?: string }>;
  syncError: string | null;
  syncNotice: string | null;
  remote: RemoteSearch;
}
interface LoadedPage {
  rows: UiSummary[];
  prevCursor: UiSummaryCursor | null;
  nextCursor: UiSummaryCursor | null;
}
interface Cached {
  scope: Scope;
  pages: LoadedPage[];
  windowStart: number;
  rows: UiSummary[];
  total: number;
  nextOffset: number;
  hasOlder: boolean;
}
function isInvalidationRelevant(
  event: UiMailboxInvalidation,
  scope: Scope,
  activeAccounts?: readonly string[],
): boolean {
  if (event.lagged || event.scope === "all" || !event.account) return true;
  if (scope.kind === "unread")
    return isInvalidationRelevant(event, scope.base, activeAccounts);
  if (scope.kind === "folder") {
    return (
      event.account === scope.account &&
      (!event.folder || event.folder === scope.folder)
    );
  }
  const q = queryOf(scope, activeAccounts);
  if (q.account) return event.account === q.account;
  if (q.accounts) return q.accounts.includes(event.account);
  return true;
}
const describe = (error: unknown, fallback: string) =>
  errorCode(error) === "offline"
    ? m.mailbox_error_offline()
    : errorCode(error) === "denied"
      ? m.mailbox_error_denied()
      : errorCode(error) === "not_found"
        ? m.mailbox_error_not_found()
        : fallback;
const unconfirmedWrite = (error: unknown) =>
  errorCode(error)
    ? m.mailbox_error_submit_unconfirmed()
    : error instanceof Error
      ? error.message
      : m.mailbox_error_unconfirmed();
function validateReceipt(receipt: Receipt, uids: string[]) {
  const { queued, queued_uids, unchanged_uids, missing_uids } = receipt;
  if (!Number.isInteger(queued) || queued < 0 || queued > uids.length)
    throw new Error(m.mailbox_error_receipt_invalid());
  if (queued_uids && unchanged_uids && missing_uids) {
    const ids = [...queued_uids, ...unchanged_uids, ...missing_uids];
    if (
      ids.length !== uids.length ||
      new Set(ids).size !== ids.length ||
      ids.some((uid) => !uids.includes(uid)) ||
      queued_uids.length !== queued
    )
      throw new Error(m.mailbox_error_receipt_identity());
    return {
      queued,
      unchanged: unchanged_uids.length,
      accepted: [...queued_uids, ...unchanged_uids],
      error: missing_uids.length ? m.mailbox_error_receipt_missing() : null,
    };
  }
  return {
    queued,
    unchanged: 0,
    accepted: queued === uids.length ? uids : [],
    error: queued === uids.length ? null : m.mailbox_error_receipt_partial(),
  };
}
function boundedSet<K, V>(cache: Map<K, V>, key: K, value: V, limit: number) {
  cache.delete(key);
  cache.set(key, value);
  while (cache.size > limit) cache.delete(cache.keys().next().value as K);
}
export function queryOf(
  scope: Scope,
  activeAccounts?: readonly string[],
): MailboxQuery {
  if (scope.kind === "unread")
    return { ...queryOf(scope.base, activeAccounts), seen: false };
  if (scope.kind === "search") return canonicalSearchQuery(scope.query);
  if (scope.kind === "folder")
    return { account: scope.account, folder: scope.folder };
  const filters: MailboxQuery =
    scope.name === "inbox"
      ? { role: "inbox" }
      : scope.name === "unread"
        ? { seen: false }
        : scope.name === "starred"
          ? { flagged: true, exclude_trash_spam: true }
          : scope.name === "attachments"
            ? { has_attachments: true, exclude_trash_spam: true }
            : {};
  const accounts = scope.group
    ? scope.group.accounts
    : (scope.name === "starred" || scope.name === "attachments") &&
        activeAccounts !== undefined
      ? [...activeAccounts]
      : undefined;
  return {
    ...filters,
    ...(accounts !== undefined ? { accounts } : {}),
  };
}
function matchesMailbox(row: UiSummary, query: MailboxQuery): boolean {
  return (
    (!query.account || row.account === query.account) &&
    (!query.accounts || query.accounts.includes(row.account)) &&
    (!query.folder || row.folder === query.folder)
  );
}

function unreadPinIndex(
  row: UiSummary,
  rows: readonly UiSummary[],
  previous: readonly UiSummary[],
  grouped: boolean,
): number {
  const key = messageKey(row);
  const previousIndex = previous.findIndex((r) => messageKey(r) === key);
  if (previousIndex < 0) return -1;
  const compare = (other: UiSummary) =>
    row.sort_at - other.sort_at ||
    (grouped && row.account !== other.account ? (row.account < other.account ? 1 : -1) : 0);
  const knownOrder = new Map(previous.map((r, i) => [messageKey(r), i]));
  let afterKnownPredecessor: number | null = null;
  let firstTie: number | null = null;
  for (let i = 0; i < rows.length; i++) {
    const order = compare(rows[i]);
    if (order < 0) continue;
    if (order > 0) return afterKnownPredecessor ?? firstTie ?? i;
    // The daemon's same-timestamp row IDs are not on the bridge; keep known ties in their list order.
    firstTie ??= i;
    const prior = knownOrder.get(messageKey(rows[i]));
    if (prior !== undefined && prior > previousIndex) return i;
    if (prior !== undefined && prior < previousIndex) afterKnownPredecessor = i + 1;
  }
  return afterKnownPredecessor ?? firstTie ?? rows.length;
}

export function scopeTitle(scope: Scope) {
  if (scope.kind === "unread") return scopeTitle(scope.base);
  if (scope.kind === "smart" && scope.group) return m.mailbox_scope_group_inbox({ group: scope.group.name });
  return scope.kind === "folder"
    ? scope.title
    : scope.kind === "search"
      ? m.mailbox_scope_search()
      : {
          inbox: m.mailbox_smart_inbox,
          all: m.mailbox_smart_all,
          unread: m.mailbox_smart_unread,
          starred: m.mailbox_smart_starred,
          attachments: m.mailbox_smart_attachments,
        }[scope.name]();
}
export class MailboxController {
  readonly store: Store<MailboxState>;
  private rowRequests = new RequestGeneration();
  private navigationRequests = new RequestGeneration();
  private detailRequests = new RequestGeneration();
  private readDwellRequests = new RequestGeneration();
  private threadRequests = new RequestGeneration();
  private metadataRequests = new RequestGeneration();
  private remoteRequests = new RequestGeneration();
  private folders = new Map<string, UiFolder[]>();
  private rows = new Map<string, Cached>();
  private loadedPages: LoadedPage[] = [];
  private unreadPin: string | null = null;
  private details = new Map<string, UiMessage>();
  private openingReads = new Map<string, Promise<void>>();
  private manualSeen = new Set<string>();
  private folderLoads = new Map<string, Promise<void>>();
  private backgroundSyncs = new Map<string, { timer: ReturnType<typeof setTimeout> }>();
  private context = 0;
  private stopped = false;
  private refreshTimer: ReturnType<typeof setTimeout> | null = null;
  private invalidationTimer: ReturnType<typeof setTimeout> | null = null;
  private reconcileTimer: ReturnType<typeof setTimeout> | null = null;
  private reconcileFallbackEnabled = false;
  private lastInvalidationRev = 0;
  private awaitingBootstrap = false;
  private preOnlineInvalidations: UiMailboxInvalidation[] = [];
  private pendingInvalidation: {
    allFolders: boolean;
    accounts: Set<string>;
  } | null = null;
  private visibleRange = { start: 0, end: PAGE_SIZE };
  private readDwellTimer: ReturnType<typeof setTimeout> | null = null;
  private pendingLocate: { account: string; uid: string; folder?: string } | null = null;
  private previousSearch: { scope: Scope; selection: UiSummary | null } | null =
    null;
  constructor(
    private readonly bridge: MailBridge,
    private readonly onSelection?: (
      selection: { identity: MessageIdentity; subject: string } | null,
    ) => void,
  ) {
    this.store = new Store<MailboxState>({
      snapshot: {
        frontend_id: "",
        phase: "disconnected",
        attempt: null,
        retry_in_ms: null,
        revision: -1,
        connection_epoch: 0,
        version: null,
        accounts: [],
        principal: null,
        identity_failure: null,
        partial: false,
        compat: "unknown",
      },
      scope: { kind: "smart", name: "inbox" },
      account: "",
      folders: [],
      foldersVersion: 0,
      folder: null,
      profiles: [],
      rows: [],
      windowStart: 0,
      hasOlder: false,
      hasNewer: false,
      loadingPrevious: false,
      loadingMore: false,
      total: 0,
      nextOffset: 0,
      selected: null,
      selectedRow: null,
      detail: null,
      checked: [],
      checkedKeys: new Set(),
      busy: false,
      report: null,
      prompt: null,
      loadingFolders: false,
      loadingRows: false,
      loadingDetail: false,
      folderError: null,
      rowsError: null,
      detailError: null,
      index: null,
      indexError: null,
      threadOpen: false,
      threadRoot: null,
      threadId: 0,
      threadRows: [],
      threadTotal: 0,
      threadOffset: 0,
      threadLoading: false,
      threadError: null,
      syncingScopes: new Map(),
      syncError: null,
      syncNotice: null,
      remote: idleRemote(),
    });
  }
  navigationGuard(){return this.navigationRequests.begin();}
  invalidateNavigation() {
    this.pendingLocate = null;
    this.navigationRequests.invalidate();
    this.cancelReadDwell();
  }
  get state() {
    return this.store.getSnapshot();
  }
  private get unreadPinCount() {
    return this.unreadPin === null ? 0 : 1;
  }
  get canLoadMore() {
    return (
      this.state.nextOffset < this.state.total - this.unreadPinCount &&
      !this.state.loadingRows &&
      !this.state.loadingMore &&
      this.state.snapshot.phase === "online"
    );
  }
  get canLoadPrevious() {
    return (
      this.state.windowStart > 0 &&
      !this.state.loadingRows &&
      !this.state.loadingPrevious &&
      this.state.snapshot.phase === "online"
    );
  }
  get capped() {
    return false;
  }
  /** 虚拟列表上报当前视口覆盖的全局数据索引区间，供 `{scope, rev}` 失效刷新精准锁定可见窗口。 */
  setVisibleRange(start: number, end: number) {
    const safeStart = Math.max(0, Math.floor(start));
    const safeEnd = Math.max(safeStart, Math.ceil(end));
    this.visibleRange = { start: safeStart, end: safeEnd };
  }
  /** 启用低频兜底对账轮询（60s），仅在生产装配开启，防止极端漏推或跨进程变更长时间不对齐。 */
  enableReconcileFallback() {
    this.reconcileFallbackEnabled = true;
    this.scheduleReconcileFallback();
  }
  private scheduleReconcileFallback() {
    if (this.reconcileTimer) clearTimeout(this.reconcileTimer);
    this.reconcileTimer = null;
    if (!this.reconcileFallbackEnabled || this.stopped || this.state.snapshot.phase !== "online") {
      return;
    }
    this.reconcileTimer = setTimeout(() => {
      this.reconcileTimer = null;
      if (this.stopped || this.state.snapshot.phase !== "online") return;
      void this.refreshVisibleWindow(true);
    }, RECONCILE_FALLBACK_MS);
  }
  private activeAccounts(): string[] | undefined {
    const { snapshot, profiles } = this.state;
    const fromSnapshot = snapshot.accounts
      .map((a) => a.account)
      .filter(Boolean);
    if (fromSnapshot.length > 0) return [...new Set(fromSnapshot)];
    const fromProfiles = profiles.map((p) => p.id).filter(Boolean);
    if (fromProfiles.length > 0) return [...new Set(fromProfiles)];
    return snapshot.phase === "online" ? [] : undefined;
  }
  label(account: string) {
    const p = this.state.profiles.find((p) => p.id === account);
    return p?.display_name.trim() || p?.address.trim() || account;
  }
  private patch(p: Partial<MailboxState>) {
    if (p.checked !== undefined && p.checkedKeys === undefined) {
      this.store.patch({
        ...p,
        checkedKeys: new Set(p.checked.map(messageKey)),
      });
      return;
    }
    this.store.patch(p);
  }
  stop() {
    this.stopped = true;
    this.awaitingBootstrap = false;
    this.preOnlineInvalidations = [];
    this.pendingLocate = null;
    this.cancelBackgroundSyncs();
    this.invalidate();
    if (this.refreshTimer) clearTimeout(this.refreshTimer);
    if (this.invalidationTimer) clearTimeout(this.invalidationTimer);
    if (this.reconcileTimer) clearTimeout(this.reconcileTimer);
    this.refreshTimer = null;
    this.invalidationTimer = null;
    this.reconcileTimer = null;
  }
  /** 标记正在等待 `ui_bootstrap` 首帧注水：在此窗口到达的 `maild://mailbox-changed` 会暂存并在注水后回放。 */
  setAwaitingBootstrap(waiting: boolean) {
    this.awaitingBootstrap = waiting;
    if (!waiting) {
      this.preOnlineInvalidations = [];
    }
  }
  /**
   * 用单次只读 `ui_bootstrap` 快照直接注水账户资料、全部文件夹与统一收件箱首页，
   * 避免冷启动再并发 `listAccountProfiles` + `A × listFolders` + `listMessageSummaries`。
   */
  hydrateFromBootstrap(boot: UiBootstrapSnapshot, snapshot: UiSnapshot) {
    if (this.stopped) return;
    this.awaitingBootstrap = false;
    const queued = this.preOnlineInvalidations.splice(0);
    const before = this.state.snapshot;
    if (snapshot.connection_epoch !== before.connection_epoch) {
      this.cancelBackgroundSyncs();
      this.lastInvalidationRev = 0;
    }
    this.invalidate(false);

    const beforeAccounts = before.accounts.map((a) => a.account);
    const nextAccounts = snapshot.accounts.map((a) => a.account);
    if (
      beforeAccounts.length !== nextAccounts.length ||
      beforeAccounts.some((id, i) => id !== nextAccounts[i])
    ) {
      this.rows.clear();
    }

    const patch: Partial<MailboxState> = {
      snapshot,
      loadingFolders: false,
      folderError: null,
    };

    if (boot.profiles !== undefined && boot.profiles !== null) {
      patch.profiles = boot.profiles;
    }

    if (boot.folders !== undefined && boot.folders !== null) {
      const grouped = new Map<string, UiFolder[]>();
      for (const account of nextAccounts) {
        grouped.set(account, []);
      }
      for (const folder of boot.folders) {
        const list = grouped.get(folder.account);
        if (list) list.push(folder);
        else grouped.set(folder.account, [folder]);
      }
      for (const [account, list] of grouped) {
        this.folders.set(account, list);
      }
      patch.foldersVersion = this.state.foldersVersion + 1;
      const source =
        this.state.scope.kind === "unread"
          ? this.state.scope.base
          : this.state.scope;
      if (source.kind === "folder") {
        const list = this.foldersOf(source.account);
        patch.folders = list;
        patch.folder =
          list.find((f) => f.name === source.folder) ?? this.state.folder;
      }
    }

    const isDefaultInboxScope =
      this.state.scope.kind === "smart" &&
      this.state.scope.name === "inbox" &&
      !this.state.scope.group;

    if (boot.inbox !== undefined && boot.inbox !== null) {
      const inboxPage: LoadedPage = {
        rows: boot.inbox.messages.map((r) => this.withOpeningRead(r)),
        prevCursor: boot.inbox.prev_cursor ?? null,
        nextCursor: boot.inbox.next_cursor ?? null,
      };
      const flat = [
        ...new Map(inboxPage.rows.map((r) => [messageKey(r), r])).values(),
      ].slice(0, MAX_ROWS);
      const total = boot.inbox.total;
      const nextOffset = flat.length;
      const hasOlder =
        boot.inbox.has_more !== undefined
          ? boot.inbox.has_more
          : nextOffset < total;
      const inboxScope: Scope = { kind: "smart", name: "inbox" };
      const inboxScopeKey = scopeKey(inboxScope);
      boundedSet(
        this.rows,
        inboxScopeKey,
        {
          scope: inboxScope,
          pages: [{ ...inboxPage }],
          windowStart: 0,
          rows: flat,
          total,
          nextOffset,
          hasOlder,
        },
        32,
      );
      if (isDefaultInboxScope) {
        this.loadedPages = [inboxPage];
        this.visibleRange = { start: 0, end: PAGE_SIZE };
        patch.rows = flat;
        patch.windowStart = 0;
        patch.total = total;
        patch.nextOffset = nextOffset;
        patch.hasOlder = hasOlder;
        patch.hasNewer = false;
        patch.loadingRows = false;
        patch.loadingMore = false;
        patch.loadingPrevious = false;
        patch.rowsError = null;
      }
    }

    this.patch(patch);

    if (snapshot.phase === "online") {
      this.scheduleReconcileFallback();
      if (!isDefaultInboxScope && boot.inbox !== undefined && boot.inbox !== null) {
        void this.refreshRows("refresh");
      }
      if (!this.stopped && this.pendingLocate) {
        const pending = this.pendingLocate;
        this.pendingLocate = null;
        void this.locate(pending.account, pending.uid, pending.folder);
      }
      for (const event of queued) {
        this.acceptInvalidation(event);
      }
    } else if (this.reconcileTimer) {
      clearTimeout(this.reconcileTimer);
      this.reconcileTimer = null;
    }
  }
  private invalidate(invalidateNavigation = true) {
    this.cancelReadDwell();
    this.folderLoads.clear();
    if (invalidateNavigation) this.navigationRequests.invalidate();
    this.rowRequests.invalidate();
    this.detailRequests.invalidate();
    this.threadRequests.invalidate();
    this.metadataRequests.invalidate();
    this.remoteRequests.invalidate();
    this.context++;
    this.patch({
      loadingRows: false,
      loadingMore: false,
      loadingPrevious: false,
      loadingDetail: false,
      loadingFolders: false,
      threadLoading: false,
      ...(this.state.remote.status === "loading"
        ? { remote: { ...this.state.remote, status: "idle" as const } }
        : {}),
    });
  }
  acceptSnapshot(snapshot: UiSnapshot) {
    const before = this.state.snapshot;
    if (
      snapshot.connection_epoch === before.connection_epoch &&
      snapshot.revision <= before.revision
    )
      return;
    if (snapshot.phase === "online") {
      this.awaitingBootstrap = false;
      this.preOnlineInvalidations = [];
    }
    const reconnect =
      snapshot.connection_epoch !== before.connection_epoch ||
      before.phase !== "online";
    if (snapshot.connection_epoch !== before.connection_epoch) {
      this.cancelBackgroundSyncs();
      this.lastInvalidationRev = 0;
    }
    if (snapshot.phase !== "online" || reconnect) {
      this.invalidate(snapshot.phase !== "online" || before.phase === "online");
    }
    const beforeAccounts = before.accounts.map((a) => a.account);
    const nextAccounts = snapshot.accounts.map((a) => a.account);
    if (
      beforeAccounts.length !== nextAccounts.length ||
      beforeAccounts.some((id, i) => id !== nextAccounts[i])
    ) {
      this.rows.clear();
    }
    this.patch({ snapshot });
    if (snapshot.phase === "online") {
      this.scheduleReconcileFallback();
      if (reconnect) void this.refresh();
      else {
        if (this.refreshTimer) clearTimeout(this.refreshTimer);
        this.refreshTimer = setTimeout(() => {
          this.refreshTimer = null;
          void this.refreshVisibleWindow(true);
        }, 250);
      }
      if (!this.stopped && this.pendingLocate) {
        const pending = this.pendingLocate;
        this.pendingLocate = null;
        void this.locate(pending.account, pending.uid, pending.folder);
      }
    } else if (this.reconcileTimer) {
      clearTimeout(this.reconcileTimer);
      this.reconcileTimer = null;
    }
  }
  /**
   * Phase 3'B（P1-12）：接收 daemon 提交后的 `{scope, account, folder, rev}` 失效提示或 `stream/lagged`。
   * 绝不在 JS 重算智能视图（未读/星标/搜索/多账户）成员关系，而是合并去抖后仅刷新当前可见窗口。
   */
  acceptInvalidation(event: UiMailboxInvalidation) {
    if (this.stopped) return;
    if (this.state.snapshot.phase !== "online") {
      if (this.awaitingBootstrap) {
        if (this.preOnlineInvalidations.length >= 64) {
          const maxRev = Math.max(
            event.rev,
            ...this.preOnlineInvalidations.map((e) => e.rev),
          );
          this.preOnlineInvalidations = [
            { scope: "all", rev: maxRev, lagged: true },
          ];
        } else {
          this.preOnlineInvalidations.push(event);
        }
      }
      return;
    }
    if (!event.lagged && event.rev > 0 && event.rev <= this.lastInvalidationRev) return;
    if (event.rev > this.lastInvalidationRev) {
      this.lastInvalidationRev = event.rev;
    }
    // 使缓存中受影响的视图失效，但绝不盲目清空详情缓存。
    this.invalidateCachedScopes(event);
    const affectsActiveScope = isInvalidationRelevant(
      event,
      this.state.scope,
      this.activeAccounts(),
    );
    const pending = (this.pendingInvalidation ??= {
      allFolders: false,
      accounts: new Set<string>(),
    });
    if (event.lagged || event.scope === "all" || !event.account) {
      pending.allFolders = true;
    } else {
      pending.accounts.add(event.account);
    }
    if (!affectsActiveScope && !event.lagged) {
      // 非当前视图：仅后台更新受影响账户的文件夹未读计数，不重查当前消息列表。
      if (event.account) void this.ensureFolders(event.account, true);
      return;
    }
    if (this.invalidationTimer) clearTimeout(this.invalidationTimer);
    this.invalidationTimer = setTimeout(() => {
      this.invalidationTimer = null;
      const batch = this.pendingInvalidation;
      this.pendingInvalidation = null;
      if (this.stopped || this.state.snapshot.phase !== "online") return;
      void this.refreshVisibleWindow(
        Boolean(batch?.allFolders),
        batch && !batch.allFolders ? [...batch.accounts] : undefined,
      );
    }, INVALIDATION_DEBOUNCE_MS);
  }
  private invalidateCachedScopes(event: UiMailboxInvalidation) {
    if (event.lagged || event.scope === "all" || !event.account) {
      this.rows.clear();
      return;
    }
    const activeKey = scopeKey(this.state.scope);
    const activeAccounts = this.activeAccounts();
    for (const [cachedKey, cached] of [...this.rows.entries()]) {
      if (cachedKey === activeKey) continue;
      if (isInvalidationRelevant(event, cached.scope, activeAccounts)) {
        this.rows.delete(cachedKey);
      }
    }
  }
  foldersOf(account: string) {
    return this.folders.get(account) ?? [];
  }
  preferredInbox(account: string) {
    const present = this.foldersOf(account).filter((f) => f.present);
    const unclassified = present.filter((f) => f.is_primary === undefined);
    return present.find((f) => f.is_primary === true) ??
      unclassified.find((f) => f.name.toUpperCase() === "INBOX") ??
      unclassified.find((f) => f.role === "inbox");
  }
  async ensureFolders(account: string, force = false): Promise<void> {
    if (this.state.snapshot.phase !== "online" || this.stopped) return;
    const existing = this.folderLoads.get(account);
    if (existing) return existing;
    if (this.folders.has(account) && !force) return;
    const epoch = this.state.snapshot.connection_epoch;
    const task = (async () => {
      try {
        const folders = await this.bridge.folders(account);
        if (
          this.stopped ||
          epoch !== this.state.snapshot.connection_epoch ||
          this.state.snapshot.phase !== "online"
        )
          return;
        if (folders.some((f) => f.account !== account))
          throw new Error("scope mismatch");
        this.folders.set(account, folders);
        const current = this.state.scope.kind === "unread"
          ? this.state.scope.base : this.state.scope;
        const nextFoldersVersion = this.state.foldersVersion + 1;
        this.patch(
          current.kind === "folder" && current.account === account
            ? {
                folders,
                foldersVersion: nextFoldersVersion,
                folder:
                  folders.find((f) => f.name === current.folder) ??
                  this.state.folder,
              }
            : { foldersVersion: nextFoldersVersion },
        );
      } catch (e) {
        if (!this.stopped && epoch === this.state.snapshot.connection_epoch)
          this.patch({
            folderError: describe(e, m.mailbox_error_folders()),
          });
      }
    })();
    this.folderLoads.set(account, task);
    return task.finally(() => {
      if (this.folderLoads.get(account) === task)
        this.folderLoads.delete(account);
    });
  }
  private async metadata() {
    const current = this.metadataRequests.begin();
    this.patch({ loadingFolders: true, folderError: null });
    const accounts = this.state.snapshot.accounts.map((a) => a.account);
    const profiles = this.bridge.mailbox
      .profiles()
      .then((profiles) => {
        if (current() && !this.stopped) this.patch({ profiles });
      })
      .catch(() => {});
    await Promise.all([
      ...accounts.map((a) => this.ensureFolders(a, true)),
      profiles,
    ]);
    if (current() && !this.stopped) this.patch({ loadingFolders: false });
  }
  selectAccount(account: string) {
    this.pendingLocate = null;
    if (!this.state.snapshot.accounts.some((a) => a.account === account))
      return;
    const choose = () => {
      const fs = this.foldersOf(account);
      const f =
        this.preferredInbox(account) ??
        fs.find((f) => f.present) ??
        fs[0];
      if (f) this.selectFolder(f);
    };
    if (this.folders.has(account)) choose();
    else {
      const current = this.navigationRequests.begin();
      void this.ensureFolders(account).then(() => {
        if (current()) choose();
      });
    }
  }
  selectSmart(name: SmartFolder) {
    this.previousSearch = null;
    this.changeScope({ kind: "smart", name });
  }
  selectGroup(id: string, name: string, accounts: string[], unread = false) {
    this.previousSearch = null;
    const base = { kind: "smart" as const, name: "inbox" as const, group: { id, name, accounts } };
    this.changeScope(unread ? { kind: "unread", base } : base);
  }
  /** List filters use listMessageSummaries, never the full-text search protocol. */
  setUnreadFilter(unread: boolean) {
    const current = this.state.scope;
    if (current.kind === "search") return;
    const base = current.kind === "unread" ? current.base : current;
    this.previousSearch = null;
    this.changeScope(unread ? { kind: "unread", base }
      : base.kind === "smart" && base.name === "unread" ? { kind: "smart", name: "all" } : base);
  }
  selectFolder(folder: UiFolder) {
    this.previousSearch = null;
    this.changeScope({
      kind: "folder",
      account: folder.account,
      folder: folder.name,
      title: folderLabel(folder),
    });
  }
  private changeScope(scope: Scope) {
    this.pendingLocate = null;
    this.context++;
    this.rowRequests.invalidate();
    this.remoteRequests.invalidate();
    this.clearSelection();
    const cached = this.rows.get(scopeKey(scope));
    const source = scope.kind === "unread" ? scope.base : scope;
    const account = source.kind === "folder" ? source.account : "";
    const folders = this.foldersOf(account);
    this.loadedPages = cached ? cached.pages.map((p) => ({ ...p })) : [];
    this.visibleRange = {
      start: cached?.windowStart ?? 0,
      end: (cached?.windowStart ?? 0) + PAGE_SIZE,
    };
    this.anchor = null;
    this.anchorGlobalIndex = null;
    this.patch({
      scope,
      account,
      folders,
      folder:
        source.kind === "folder"
          ? (folders.find((f) => f.name === source.folder) ?? null)
          : null,
      rows: cached?.rows ?? [],
      windowStart: cached?.windowStart ?? 0,
      hasOlder: cached?.hasOlder ?? false,
      hasNewer: (cached?.windowStart ?? 0) > 0,
      loadingPrevious: false,
      loadingMore: false,
      total: cached?.total ?? 0,
      nextOffset: cached?.nextOffset ?? 0,
      checked: [],
      report: null,
      prompt: null,
      loadingRows: false,
      rowsError: null,
      index: null,
      indexError: null,
      remote: idleRemote(),
    });
    if (this.state.snapshot.phase === "online") void this.refreshRows("refresh");
  }
  search(query: MailboxQuery, meta?: SearchFilterMeta) {
    if (this.state.scope.kind !== "search")
      this.previousSearch = {
        scope: this.state.scope,
        selection: this.state.selectedRow,
      };
    const nextQuery = canonicalSearchQuery(query);
    this.changeScope(
      meta
        ? { kind: "search", query: nextQuery, meta }
        : { kind: "search", query: nextQuery },
    );
  }
  exitSearch() {
    const previous = this.previousSearch;
    this.previousSearch = null;
    this.changeScope(previous?.scope ?? { kind: "smart", name: "inbox" });
    if (previous?.selection) this.openRow(previous.selection);
  }
  selectMessage(identity: MessageIdentity, preserveThread = false) {
    const row = [...this.state.rows, ...this.state.threadRows].find(
      (r) => messageKey(r) === messageKey(identity),
    );
    if (!row) return;
    this.openRow(row, { preserveThread, markRead: true });
  }
  private openRow(
    row: UiSummary,
    { preserveThread = false, markRead = false } = {},
  ) {
    this.pendingLocate = null;
    const key = messageKey(row);
    if (markRead || !this.state.selected || key !== messageKey(this.state.selected))
      this.cancelReadDwell();
    const readCurrent = markRead ? this.readDwellRequests.begin() : null;
    this.navigationRequests.invalidate();
    if (!preserveThread) {
      this.threadRequests.invalidate();
      this.patch({
        threadOpen: false,
        threadRoot: null,
        threadRows: [],
        threadTotal: 0,
        threadOffset: 0,
        threadError: null,
        threadLoading: false,
      });
    }
    const current = this.detailRequests.begin();
    const cached = this.details.get(key);
    this.setSelected(this.withOpeningRead(row));
    this.patch({
      detail: cached ?? null,
      detailError: null,
      loadingDetail: !cached,
    });
    if (this.state.snapshot.phase !== "online") {
      this.patch({
        loadingDetail: false,
        detailError: cached
          ? null
          : m.mailbox_error_detail_offline(),
      });
      return;
    }
    const pendingRead = this.openingReads.get(key);
    const load = () => this.bridge.message(row);
    void (pendingRead ? pendingRead.then(load) : load())
      .then((detail) => {
        if (!current() || this.stopped) return;
        if (messageKey(detail) !== key) throw new Error("identity mismatch");
        detail = this.withOpeningRead(detail);
        boundedSet(this.details, key, detail, 24);
        this.patch({ detail, selectedRow: detail, loadingDetail: false });
        if (readCurrent?.()) this.scheduleReadDwell(detail);
      })
      .catch((e) => {
        if (current() && !this.stopped)
          this.patch({
            loadingDetail: false,
            detailError: describe(e, m.mailbox_error_detail()),
          });
      });
  }
  private cancelReadDwell() {
    this.readDwellRequests.invalidate();
    if (this.readDwellTimer !== null) clearTimeout(this.readDwellTimer);
    this.readDwellTimer = null;
  }
  private scheduleReadDwell(detail: UiMessage) {
    if (detail.seen) return;
    const key = messageKey(detail);
    this.readDwellTimer = setTimeout(() => {
      this.readDwellTimer = null;
      const { selected, selectedRow, detail: latest } = this.state;
      if (
        !this.stopped &&
        selected &&
        messageKey(selected) === key &&
        !selectedRow?.seen
      )
        this.markOpenedRead(latest && messageKey(latest) === key ? latest : detail);
    }, MARK_READ_DWELL_MS);
  }
  private withOpeningRead<T extends UiSummary>(row: T): T {
    return !row.seen && this.openingReads.has(messageKey(row))
      ? { ...row, seen: true }
      : row;
  }
  private updateSeen(key: string, seen: boolean) {
    const update = <T extends UiSummary>(row: T): T =>
      messageKey(row) === key && row.seen !== seen ? { ...row, seen } : row;
    const { rows, threadRows, remote, detail, selectedRow } = this.state;
    for (const cached of this.rows.values()) {
      cached.rows = cached.rows.map(update);
      cached.pages = cached.pages.map((p) => ({ ...p, rows: p.rows.map(update) }));
    }
    this.loadedPages = this.loadedPages.map((p) => ({ ...p, rows: p.rows.map(update) }));
    const cached = this.details.get(key);
    if (cached) this.details.set(key, update(cached));
    this.patch({
      rows: rows.map(update),
      threadRows: threadRows.map(update),
      remote: { ...remote, rows: remote.rows.map(update) },
      selectedRow: selectedRow && update(selectedRow),
      detail: detail && update(detail),
    });
  }
  private markOpenedRead({ account, folder, uid, seen }: UiMessage) {
    const { snapshot, remote } = this.state;
    const key = messageKey({ account, folder, uid });
    if (
      seen ||
      snapshot.phase !== "online" ||
      compatBlocksWrites(snapshot) ||
      this.openingReads.has(key) ||
      this.manualSeen.has(key) ||
      (this.isRemote({ account, folder, uid }) && !remote.fetched.includes(key))
    )
      return;
    const context = this.context;
    const write = Promise.resolve().then(async () => {
      let error: string | null = null;
      try {
        if (
          this.stopped ||
          this.state.snapshot.phase !== "online" ||
          this.state.snapshot.connection_epoch !== snapshot.connection_epoch
        )
          throw new Error(m.mailbox_error_connection_changed());
        const receipt = await this.bridge.mailbox.write({
          action: "mark",
          flag: "seen",
          value: true,
          account,
          folder,
          uids: [uid],
        });
        error = validateReceipt(receipt, [uid]).error;
      } catch (e) {
        error = unconfirmedWrite(e);
      } finally {
        this.openingReads.delete(key);
      }
      if (this.stopped) return;
      if (error) {
        this.updateSeen(key, false);
        if (context === this.context)
          this.patch({ report: { requested: 1, queued: 0, unchanged: 0, unconfirmed: 1, error } });
      }
      void this.refresh(false);
    });
    this.openingReads.set(key, write);
    this.updateSeen(key, true);
  }
  async locate(account: string, uid: string, folder?: string) {
    if (this.stopped) return;
    if (this.state.snapshot.phase !== "online") {
      this.pendingLocate = { account, uid, folder };
      return;
    }
    this.pendingLocate = null;
    if (!folder) {
      this.selectAccount(account);
      this.patch({
        rowsError: m.mailbox_error_intent_no_folder(),
      });
      return;
    }
    this.context++;
    const epoch = this.state.snapshot.connection_epoch;
    this.clearSelection();
    const current = this.navigationRequests.begin();
    try {
      const message = await this.bridge.mailbox.locate({
        account,
        folder,
        uid,
      });
      if (
        !current() ||
        epoch !== this.state.snapshot.connection_epoch ||
        this.state.snapshot.phase !== "online"
      )
        return;
      if (messageKey(message) !== messageKey({ account, folder, uid }))
        throw new Error("identity mismatch");
      const source = this.foldersOf(account).find(
        (f) => f.name === message.folder,
      );
      this.changeScope({
        kind: "folder",
        account,
        folder: message.folder,
        title: folderLabel(source, message.folder),
      });
      boundedSet(this.details, messageKey(message), message, 24);
      this.openRow(message, { markRead: true });
    } catch (e) {
      if (current())
        this.patch({
          detailError: describe(e, m.mailbox_error_locate()),
        });
    }
  }
  private setSelected(row: UiSummary | null) {
    const identity = row
      ? { account: row.account, folder: row.folder, uid: row.uid }
      : null;
    const pin = this.unreadPin;
    if (pin !== null && (!identity || messageKey(identity) !== pin)) {
      this.unreadPin = null;
      this.patch({
        selected: identity,
        selectedRow: row,
        rows: this.state.rows.filter((r) => messageKey(r) !== pin),
        checked: this.state.checked.filter((r) => messageKey(r) !== pin),
        total: this.state.total - 1,
      });
    } else this.patch({ selected: identity, selectedRow: row });
    this.onSelection?.(
      row ? { identity: identity!, subject: row.subject } : null,
    );
  }
  clearSelection() {
    this.cancelReadDwell();
    this.navigationRequests.invalidate();
    this.detailRequests.invalidate();
    this.threadRequests.invalidate();
    this.setSelected(null);
    this.patch({
      detail: null,
      detailError: null,
      loadingDetail: false,
      threadOpen: false,
      threadRoot: null,
      threadRows: [],
      threadTotal: 0,
      threadOffset: 0,
      threadLoading: false,
      threadError: null,
    });
  }
  reloadSelected() {
    const row = this.state.selectedRow;
    if (row) {
      this.details.delete(messageKey(row));
      this.openRow(row, { preserveThread: true });
    }
  }
  refresh = async (refreshDetail = true) => {
    if (this.state.snapshot.phase !== "online" || this.stopped) return;
    this.scheduleReconcileFallback();
    const selected = this.state.selected;
    const epoch = this.state.snapshot.connection_epoch;
    await Promise.all([this.metadata(), this.refreshRows("refresh")]);
    if (
      refreshDetail &&
      selected &&
      this.state.selected &&
      messageKey(selected) === messageKey(this.state.selected) &&
      epoch === this.state.snapshot.connection_epoch &&
      this.state.snapshot.phase === "online" &&
      !this.stopped
    )
      this.reloadSelected();
  };
  /** 仅刷新当前可见窗口（及可选文件夹元数据），不触发详情重载、不跑 20 页串行 OFFSET 风暴。 */
  refreshVisibleWindow = async (allFolders = false, accounts?: string[]) => {
    if (this.state.snapshot.phase !== "online" || this.stopped) return;
    this.scheduleReconcileFallback();
    const tasks: Promise<unknown>[] = [this.refreshRows("refresh")];
    if (allFolders) {
      tasks.push(this.metadata());
    } else if (accounts && accounts.length > 0) {
      for (const account of accounts) {
        tasks.push(this.ensureFolders(account, true));
      }
    }
    await Promise.all(tasks);
  };
  loadMore = async () => {
    if (this.canLoadMore) await this.refreshRows("append");
  };
  loadPrevious = async () => {
    if (this.canLoadPrevious) await this.refreshRows("prepend");
  };
  /** 拖动滚动条跳到有界数据窗口外的全局索引：精准加载目标窗口，随后恢复纯 keyset 双向翻页。 */
  jumpToIndex = async (targetIndex: number) => {
    if (this.state.snapshot.phase !== "online" || this.stopped || this.state.loadingRows) return;
    const clamped = Math.max(0, Math.min(Math.floor(targetIndex), Math.max(0, this.state.total - 1)));
    const aligned = Math.floor(clamped / PAGE_SIZE) * PAGE_SIZE;
    if (
      aligned >= this.state.windowStart &&
      aligned < this.state.windowStart + this.state.rows.length
    ) {
      return;
    }
    await this.refreshRows("jump", aligned);
  };
  private readPage(
    scope: Scope,
    q: MailboxQuery,
    opts: { offset: number; before?: UiSummaryCursor; after?: UiSummaryCursor },
  ): Promise<UiPage> {
    if (opts.before || opts.after) {
      return this.bridge.mailbox.query(
        {
          ...q,
          limit: PAGE_SIZE,
          ...(opts.before ? { before: opts.before } : {}),
          ...(opts.after ? { after: opts.after } : {}),
        },
        0,
      );
    }
    return scope.kind === "folder"
      ? this.bridge.messages(
          { account: scope.account, folder: scope.folder },
          opts.offset,
          PAGE_SIZE,
        )
      : this.bridge.mailbox.query(q, opts.offset);
  }
  private async refreshRows(
    mode: "refresh" | "append" | "prepend" | "jump",
    jumpOffset = 0,
  ) {
    if (this.state.snapshot.phase !== "online" || this.stopped) return;
    const scope = this.state.scope;
    const key = scopeKey(scope);
    const current = this.rowRequests.begin();
    this.patch({
      loadingRows: mode === "refresh" || mode === "jump",
      loadingMore: mode === "append",
      loadingPrevious: mode === "prepend",
      rowsError: null,
    });
    if (scope.kind === "search")
      void this.bridge.mailbox
        .index()
        .then((index) => {
          if (current()) this.patch({ index, indexError: null });
        })
        .catch(() => {
          if (current())
            this.patch({ indexError: m.mailbox_error_index() });
        });
    try {
      const q = queryOf(scope, this.activeAccounts());
      let nextPages: LoadedPage[];
      let windowStart = this.state.windowStart;
      let total = this.state.total;
      let hasOlder = this.state.hasOlder;

      const toLoadedPage = (page: UiPage): LoadedPage => ({
        rows: page.messages.map((r) => this.withOpeningRead(r)),
        prevCursor: page.prev_cursor ?? null,
        nextCursor: page.next_cursor ?? null,
      });

      const pageHasOlder = (page: UiPage, endOffset: number) =>
        page.has_more !== undefined ? page.has_more : endOffset < page.total;

      if (mode === "append") {
        const lastPage = this.loadedPages.at(-1);
        const before = lastPage?.nextCursor ?? undefined;
        const offset = this.state.nextOffset;
        const page = await this.readPage(scope, q, before ? { offset: 0, before } : { offset });
        if (!current() || this.stopped) return;
        if (page.messages.some((r) => !matchesMailbox(r, q)))
          throw new Error("scope mismatch");
        if (page.messages.length === 0 && offset < page.total)
          throw new Error("empty incomplete page");
        nextPages = [...this.loadedPages, toLoadedPage(page)];
        total = page.total;
        // 有界滑动窗口：超过 `MAX_WINDOW_ROWS` 时从顶部淘汰最远页，保持 JS 堆严格有界。
        let loadedTotal = nextPages.reduce((sum, p) => sum + p.rows.length, 0);
        while (nextPages.length > 1 && loadedTotal > MAX_ROWS) {
          const evicted = nextPages.shift()!;
          windowStart += evicted.rows.length;
          loadedTotal -= evicted.rows.length;
        }
        hasOlder = pageHasOlder(page, windowStart + loadedTotal);
      } else if (mode === "prepend") {
        const firstPage = this.loadedPages[0];
        const after = firstPage?.prevCursor ?? undefined;
        const targetOffset = Math.max(0, windowStart - PAGE_SIZE);
        const page = await this.readPage(
          scope,
          q,
          after ? { offset: 0, after } : { offset: targetOffset },
        );
        if (!current() || this.stopped) return;
        if (page.messages.some((r) => !matchesMailbox(r, q)))
          throw new Error("scope mismatch");
        nextPages = [toLoadedPage(page), ...this.loadedPages];
        windowStart = Math.max(0, windowStart - page.messages.length);
        total = page.total;
        let loadedTotal = nextPages.reduce((sum, p) => sum + p.rows.length, 0);
        let evictedBottom = false;
        while (nextPages.length > 1 && loadedTotal > MAX_ROWS) {
          const evicted = nextPages.pop()!;
          loadedTotal -= evicted.rows.length;
          evictedBottom = true;
        }
        hasOlder = evictedBottom || windowStart + loadedTotal < total;
      } else if (mode === "jump") {
        const page = await this.readPage(scope, q, { offset: jumpOffset });
        if (!current() || this.stopped) return;
        if (page.messages.some((r) => !matchesMailbox(r, q)))
          throw new Error("scope mismatch");
        nextPages = [toLoadedPage(page)];
        windowStart = jumpOffset;
        total = page.total;
        hasOlder = pageHasOlder(page, windowStart + page.messages.length);
      } else {
        // 可见窗口刷新：严禁跑 20 页串行 `OFFSET` 补齐风暴！
        // 顶部视图最多拉取 `MAX_REFRESH_PAGES`（2 页 = 100 行）；深滚视图只刷新当前视口所在页。
        const currentLoaded = this.state.rows.length - this.unreadPinCount;
        const anchorStart =
          this.state.windowStart > 0
            ? Math.floor(
                Math.max(this.state.windowStart, this.visibleRange.start) / PAGE_SIZE,
              ) * PAGE_SIZE
            : 0;
        const first = await this.readPage(scope, q, { offset: anchorStart });
        if (!current() || this.stopped) return;
        if (first.messages.some((r) => !matchesMailbox(r, q)))
          throw new Error("scope mismatch");
        if (first.messages.length === 0 && anchorStart > 0 && first.total > 0) {
          // 列表缩短导致原锚点越界时，平滑回退到末页。
          const fallbackOffset =
            Math.floor(Math.max(0, first.total - 1) / PAGE_SIZE) * PAGE_SIZE;
          const fallback = await this.readPage(scope, q, { offset: fallbackOffset });
          if (!current() || this.stopped) return;
          if (fallback.messages.some((r) => !matchesMailbox(r, q)))
            throw new Error("scope mismatch");
          nextPages = [toLoadedPage(fallback)];
          windowStart = fallbackOffset;
          total = fallback.total;
          hasOlder = pageHasOlder(fallback, windowStart + fallback.messages.length);
        } else {
          if (first.messages.length === 0 && anchorStart < first.total)
            throw new Error("empty incomplete page");
          nextPages = [toLoadedPage(first)];
          windowStart = anchorStart;
          total = first.total;
          let lastPage = first;
          let loadedSoFar = first.messages.length;
          const maxRefreshGoal = Math.min(
            MAX_REFRESH_PAGES * PAGE_SIZE,
            Math.max(PAGE_SIZE, anchorStart === 0 ? currentLoaded : PAGE_SIZE),
          );
          while (
            current() &&
            nextPages.length < MAX_REFRESH_PAGES &&
            loadedSoFar < Math.min(maxRefreshGoal, Math.max(0, total - windowStart))
          ) {
            const next = await this.readPage(
              scope,
              q,
              lastPage.next_cursor
                ? { offset: 0, before: lastPage.next_cursor }
                : { offset: windowStart + loadedSoFar },
            );
            if (!current() || this.stopped) return;
            if (next.messages.some((r) => !matchesMailbox(r, q)))
              throw new Error("scope mismatch");
            if (!next.messages.length) throw new Error("empty incomplete page");
            nextPages.push(toLoadedPage(next));
            loadedSoFar += next.messages.length;
            total = next.total;
            lastPage = next;
          }
          hasOlder = pageHasOlder(lastPage, windowStart + loadedSoFar);
        }
      }

      if (!current() || this.stopped) return;
      const flat = [
        ...new Map(
          nextPages.flatMap((p) => p.rows).map((r) => [messageKey(r), r]),
        ).values(),
      ].slice(0, MAX_ROWS);
      const nextOffset = windowStart + flat.length;
      this.loadedPages = nextPages;
      boundedSet(
        this.rows,
        key,
        {
          scope,
          pages: nextPages.map((p) => ({ ...p })),
          windowStart,
          rows: flat,
          total,
          nextOffset,
          hasOlder,
        },
        32,
      );
      const selected = this.state.selectedRow;
      const selectedKey = selected && messageKey(selected);
      const inPage = selectedKey && flat.find((r) => messageKey(r) === selectedKey);
      const pinIndex =
        windowStart === 0 &&
        q.seen === false &&
        !q.search &&
        selected?.seen &&
        !inPage &&
        matchesMailbox(selected, q) &&
        (q.flagged === undefined || selected.flagged === q.flagged) &&
        (q.has_attachments === undefined ||
          selected.has_attachments === q.has_attachments) &&
        (!q.exclude_trash_spam ||
          !this.foldersOf(selected.account).some(
            (folder) =>
              folder.name === selected.folder &&
              (folder.role === "trash" ||
                folder.role === "spam" ||
                folder.role === "junk"),
          )) &&
        (!q.role || this.foldersOf(selected.account).some(
          (folder) => folder.name === selected.folder && folder.role === q.role,
        ))
          ? unreadPinIndex(selected, flat, this.state.rows, q.accounts !== undefined)
          : -1;
      const visibleRows = pinIndex < 0 ? flat : [...flat];
      // The open read message keeps its place without taking up a daemon page slot.
      this.unreadPin = pinIndex >= 0 ? selectedKey : null;
      if (selected && pinIndex >= 0) visibleRows.splice(pinIndex, 0, selected);
      const visibleKeys = new Set(visibleRows.map(messageKey));
      this.patch({
        rows: visibleRows,
        windowStart,
        hasOlder,
        hasNewer: windowStart > 0,
        total: total + this.unreadPinCount,
        nextOffset,
        loadingRows: false,
        loadingMore: false,
        loadingPrevious: false,
        checked:
          mode === "refresh" && windowStart === 0
            ? this.state.checked.filter((i) => visibleKeys.has(messageKey(i)))
            : this.state.checked,
        ...(inPage ? { selectedRow: inPage } : {}),
      });
    } catch (e) {
      if (current() && !this.stopped)
        this.patch({
          loadingRows: false,
          loadingMore: false,
          loadingPrevious: false,
          rowsError: describe(e, m.mailbox_error_rows()),
        });
    }
  }
  isSyncing = (account = queryOf(this.state.scope).account) => {
    const scopes = this.state.syncingScopes;
    return scopes.has(undefined) || (account === undefined ? scopes.size > 0 : scopes.has(account));
  };
  isSyncPending = (account = queryOf(this.state.scope).account) =>
    this.isSyncing(account) ||
    (account === undefined ? this.backgroundSyncs.size > 0 : this.backgroundSyncs.has(account));

  private cancelBackgroundSyncs() {
    for (const sync of this.backgroundSyncs.values()) clearTimeout(sync.timer);
    this.backgroundSyncs.clear();
    if (this.state.syncNotice !== null) this.patch({ syncNotice: null });
  }

  private async refreshAfterSync(account?: string) {
    if (account !== undefined) await this.folderLoads.get(account);
    await this.refresh();
  }

  private trackBackgroundSync(account: string, syncId: number) {
    const mailbox = this.bridge.mailbox;
    const status = mailbox.syncStatus?.bind(mailbox);
    if (!status) return;
    const deadline = Date.now() + BACKGROUND_SYNC_WAIT_MS;
    const current = () => this.backgroundSyncs.get(account) === sync;
    const poll = async () => {
      if (!current()) return;
      let result: { syncError?: string } = {};
      try {
        if (Date.now() < deadline && !(await status(account, syncId))) {
          if (current()) sync.timer = setTimeout(poll, BACKGROUND_SYNC_POLL_MS);
          return;
        }
      } catch (e) {
        result = { syncError: describe(e, m.mailbox_error_sync()) };
      }
      if (!current()) return;
      try {
        await this.refreshAfterSync(account);
      } finally {
        if (current()) {
          this.backgroundSyncs.delete(account);
          this.patch({
            syncNotice: this.backgroundSyncs.size ? m.mailbox_sync_background() : null,
            ...result,
          });
        }
      }
    };
    const sync = { timer: setTimeout(poll, BACKGROUND_SYNC_POLL_MS) };
    this.backgroundSyncs.set(account, sync);
  }
  /**
   * 「立即同步」：先敲醒后台检查新邮件（后台不支持时静默降级），再刷新当前列表。
   */
  syncNow = async (scope?: { account: string; folder?: string }) => {
    const account = scope?.account ?? queryOf(this.state.scope).account;
    if (this.state.snapshot.phase !== "online" || this.stopped || this.isSyncPending(account)) return;
    const epoch = this.state.snapshot.connection_epoch;
    this.patch({
      syncingScopes: new Map(this.state.syncingScopes).set(account, { folder: scope?.folder }),
      syncError: null,
    });
    const finish = (result: { syncError?: string; syncNotice?: string }) => {
      if (this.stopped) return;
      const syncingScopes = new Map(this.state.syncingScopes);
      syncingScopes.delete(account);
      this.patch({ syncingScopes, ...result });
    };
    let syncError: string | null = null;
    let background = false;
    try {
      if (scope && this.bridge.mailbox.syncScope) {
        const outcome = await this.bridge.mailbox.syncScope(scope.account, scope.folder);
        if (
          outcome !== "complete" &&
          !this.stopped &&
          epoch === this.state.snapshot.connection_epoch
        ) {
          background = true;
          this.trackBackgroundSync(scope.account, outcome.background.sync_id);
        }
      } else {
        await this.bridge.mailbox.syncNow?.(account);
      }
    } catch (e) {
      syncError = describe(e, m.mailbox_error_sync());
    }
    if (background) finish({ syncNotice: m.mailbox_sync_background() });
    try {
      await this.refreshAfterSync(scope?.account);
    } finally {
      if (!background) finish(syncError === null ? {} : { syncError });
    }
  };
  get serverSearchSupported() {
    return typeof this.bridge.mailbox.serverSearch === "function";
  }
  /** 服务器搜索的目标：选定账户（及文件夹），否则所有在线账户的收件箱。 */
  serverTargets(): FolderIdentity[] {
    const scope = this.state.scope;
    if (scope.kind !== "search") return [];
    const inbox = (account: string) => {
      const folders = this.foldersOf(account).filter((f) => f.present);
      const unknown = folders.filter((f) => f.is_search_inbox === undefined);
      return folders.find((f) => f.is_search_inbox === true)?.name ??
        unknown.find((f) => f.name.toUpperCase() === "INBOX")?.name ??
        unknown.find((f) => f.role === "inbox")?.name ??
        "INBOX";
    };
    if (scope.query.account)
      return [{ account: scope.query.account, folder: scope.query.folder ?? inbox(scope.query.account) }];
    return this.state.snapshot.accounts
      .filter((a) => a.state === "online" && (!scope.query.accounts || scope.query.accounts.includes(a.account)))
      .map((a) => ({ account: a.account, folder: inbox(a.account) }));
  }
  get canSearchServer() {
    const s = this.state;
    return (
      this.serverSearchSupported &&
      s.scope.kind === "search" &&
      !!s.scope.query.query?.trim() &&
      !hasStructuredFilters(s.scope.query) &&
      s.snapshot.phase === "online" &&
      s.remote.status !== "loading" &&
      this.serverTargets().length > 0
    );
  }
  async searchServer() {
    if (!this.canSearchServer || this.state.scope.kind !== "search") return;
    const scopeQuery = this.state.scope.query;
    const query = scopeQuery.query!.trim();
    const since = scopeQuery.since;
    const until = scopeQuery.until;
    const targets = this.serverTargets();
    const current = this.remoteRequests.begin();
    const epoch = this.state.snapshot.connection_epoch;
    this.patch({
      remote: { ...idleRemote(), status: "loading", query, accounts: targets.map((t) => t.account) },
    });
    const inRange = (r: UiSummary) =>
      (since === undefined || r.sort_at >= since) &&
      (until === undefined || (r.sort_at > 0 && r.sort_at <= until));
    const found: UiSummary[] = [];
    let failed = 0,
      lastError: unknown = null;
    for (const target of targets) {
      try {
        const rows = await this.bridge.mailbox.serverSearch!(
          target.account,
          target.folder,
          query,
          { since, until },
        );
        if (!current() || this.stopped) return;
        // 越界结果（别的账户 / 文件夹 / 日期范围外）一律丢弃。
        found.push(
          ...rows.filter(
            (r) =>
              r.account === target.account &&
              r.folder === target.folder &&
              inRange(r),
          ),
        );
      } catch (e) {
        if (!current() || this.stopped) return;
        failed++;
        lastError = e;
      }
    }
    if (!current() || this.stopped || epoch !== this.state.snapshot.connection_epoch) return;
    const local = new Set(this.state.rows.map(messageKey));
    const rows = [
      ...new Map(found.filter((r) => !local.has(messageKey(r))).map((r) => [messageKey(r), this.withOpeningRead(r)])).values(),
    ]
      .sort((a, b) => b.sort_at - a.sort_at)
      .slice(0, 200);
    this.patch({
      remote: {
        ...this.state.remote,
        status: failed === targets.length ? "error" : "ready",
        rows: failed === targets.length ? [] : rows,
        error:
          failed === targets.length
            ? describe(lastError, m.mailbox_error_server_search())
            : failed
              ? m.mailbox_error_server_search_partial()
              : null,
      },
    });
  }
  isRemote(identity: MessageIdentity) {
    const key = messageKey(identity);
    return (
      this.state.remote.rows.some((r) => messageKey(r) === key) &&
      !this.state.rows.some((r) => messageKey(r) === key)
    );
  }
  /** 打开一封服务器历史邮件：先拉回本地库，再原位渲染（HTML 走同一条隔离文档通道）。 */
  openRemote(row: UiSummary) {
    this.pendingLocate = null;
    const key = messageKey(row);
    if (this.state.remote.fetched.includes(key)) {
      this.openRow(row, { markRead: true });
      return;
    }
    const fetch = this.bridge.mailbox.fetchServerMessage;
    if (!fetch) return;
    this.cancelReadDwell();
    const readCurrent = this.readDwellRequests.begin();
    this.navigationRequests.invalidate();
    this.threadRequests.invalidate();
    this.patch({
      threadOpen: false,
      threadRoot: null,
      threadRows: [],
      threadTotal: 0,
      threadOffset: 0,
      threadError: null,
      threadLoading: false,
    });
    const current = this.detailRequests.begin();
    this.setSelected(this.withOpeningRead(row));
    this.patch({ detail: null, detailError: null, loadingDetail: true });
    if (this.state.snapshot.phase !== "online") {
      this.patch({
        loadingDetail: false,
        detailError: m.mailbox_error_remote_offline(),
      });
      return;
    }
    void fetch
      .call(this.bridge.mailbox, row.account, row.folder, row.uid)
      .then((detail) => {
        if (!current() || this.stopped) return;
        if (!detail) {
          this.patch({
            loadingDetail: false,
            detailError: m.mailbox_error_remote_gone(),
          });
          return;
        }
        if (messageKey(detail) !== key) throw new Error("identity mismatch");
        detail = this.withOpeningRead(detail);
        boundedSet(this.details, key, detail, 24);
        this.patch({
          detail,
          selectedRow: detail,
          loadingDetail: false,
          remote: {
            ...this.state.remote,
            fetched: [...this.state.remote.fetched.filter((k) => k !== key), key],
          },
        });
        if (readCurrent()) this.scheduleReadDwell(detail);
      })
      .catch((e) => {
        if (current() && !this.stopped)
          this.patch({
            loadingDetail: false,
            detailError: describe(e, m.mailbox_error_remote_fetch()),
          });
      });
  }
  /** j / k：按数据索引在当前列表（或服务器历史结果）里前后移动并打开，支持跨未挂载虚拟行与边缘预加载。 */
  step(delta: 1 | -1): UiSummary | null {
    const s = this.state;
    const selected = s.selected ? messageKey(s.selected) : null;
    const remote = selected !== null && this.isRemote(s.selected!);
    const list = remote ? s.remote.rows : s.rows;
    if (!list.length) return null;
    const index = selected === null ? -1 : list.findIndex((r) => messageKey(r) === selected);
    const next =
      index < 0
        ? delta > 0
          ? 0
          : list.length - 1
        : Math.max(0, Math.min(list.length - 1, index + delta));
    const row = list[next]!;
    if (!remote) {
      if (delta > 0 && next >= list.length - 5 && this.canLoadMore) {
        void this.loadMore();
      } else if (delta < 0 && next <= 5 && this.canLoadPrevious) {
        void this.loadPrevious();
      }
    }
    if (index === next) return row;
    if (remote) this.openRemote(row);
    else this.openRow(row, { markRead: true });
    return row;
  }
  /** s / u：切换当前邮件的星标或已读。尚未拉回本地的服务器结果不能写。 */
  async toggleSelected(flag: "seen" | "flagged") {
    const row = this.state.selectedRow;
    if (!row) return null;
    const key = messageKey(row);
    if (this.isRemote(row) && !this.state.remote.fetched.includes(key)) return null;
    return this.perform({ action: "mark", flag, value: !row[flag] }, [row]);
  }
  async setThreadMuted(
    row: UiSummary,
    muted: boolean,
    opts?: { archiveExisting?: boolean },
  ): Promise<UiSetThreadMutedResult | null> {
    const { snapshot, busy } = this.state;
    if (
      busy ||
      snapshot.phase !== "online" ||
      compatBlocksWrites(snapshot) ||
      !this.bridge.setThreadMuted
    )
      return null;
    const key = messageKey(row);
    if (this.isRemote(row) && !this.state.remote.fetched.includes(key)) return null;
    const result = await this.bridge.setThreadMuted(
      { account: row.account, folder: row.folder, uid: row.uid },
      muted,
      opts ?? { archiveExisting: muted },
    );
    const resolvedThreadId = result.thread_id ?? (row.thread_id > 0 ? row.thread_id : null);
    const matchesTarget = (item: UiSummary) =>
      messageKey(item) === key ||
      (resolvedThreadId !== null &&
        resolvedThreadId > 0 &&
        item.account === row.account &&
        item.thread_id === resolvedThreadId);
    const patchRow = <T extends UiSummary>(item: T): T =>
      matchesTarget(item) && Boolean(item.thread_muted) !== result.muted
        ? { ...item, thread_muted: result.muted }
        : item;
    for (const cached of this.rows.values()) {
      cached.rows = cached.rows.map(patchRow);
      cached.pages = cached.pages.map((p) => ({ ...p, rows: p.rows.map(patchRow) }));
    }
    this.loadedPages = this.loadedPages.map((p) => ({ ...p, rows: p.rows.map(patchRow) }));
    for (const [detailKey, cachedDetail] of this.details.entries()) {
      if (matchesTarget(cachedDetail)) {
        this.details.set(detailKey, patchRow(cachedDetail));
      }
    }
    const { rows, threadRows, remote, selectedRow, detail } = this.state;
    this.patch({
      rows: rows.map(patchRow),
      threadRows: threadRows.map(patchRow),
      remote: { ...remote, rows: remote.rows.map(patchRow) },
      selectedRow: selectedRow && patchRow(selectedRow),
      detail: detail && patchRow(detail),
    });
    if (this.state.snapshot.phase === "online") {
      void this.refresh(false);
    }
    return result;
  }
  private anchor: string | null = null;
  private anchorGlobalIndex: number | null = null;
  toggle(row: UiSummary, range = false) {
    if (this.state.busy) return;
    const key = messageKey(row),
      checked = new Map(this.state.checked.map((i) => [messageKey(i), i]));
    let a = this.state.rows.findIndex((r) => messageKey(r) === this.anchor);
    const b = this.state.rows.findIndex((r) => messageKey(r) === key);
    // 若锚点因滑动窗口淘汰移出当前页，按其记录的全局数据索引钳制到当前窗口边界。
    if (range && a < 0 && b >= 0 && this.anchorGlobalIndex !== null) {
      a = this.anchorGlobalIndex < this.state.windowStart ? 0 : this.state.rows.length - 1;
    }
    if (range && a >= 0 && b >= 0) {
      for (const r of this.state.rows.slice(Math.min(a, b), Math.max(a, b) + 1))
        checked.set(messageKey(r), r);
    } else if (checked.has(key)) checked.delete(key);
    else checked.set(key, row);
    this.anchor = key;
    this.anchorGlobalIndex = b >= 0 ? this.state.windowStart + b : null;
    this.patch({ checked: [...checked.values()], report: null });
  }
  selectLoaded(value: boolean) {
    if (!this.state.busy)
      this.patch({
        checked: value
          ? this.state.rows.map((r) => ({
              account: r.account,
              folder: r.folder,
              uid: r.uid,
            }))
          : [],
        report: null,
      });
  }
  targets(): UiSummary[] {
    const ids = this.state.checked.length
      ? this.state.checked
      : this.state.selected
        ? [this.state.selected]
        : [];
    return ids
      .map((i) =>
        [
          ...this.state.rows,
          ...this.state.threadRows,
          ...(this.state.selectedRow ? [this.state.selectedRow] : []),
        ].find((r) => messageKey(r) === messageKey(i)),
      )
      .filter((r): r is UiSummary => !!r);
  }
  dismissReport() {
    this.patch({ report: null });
  }
  closePrompt() {
    if (!this.state.busy) this.patch({ prompt: null });
  }
  /** Defaults to the checked set or current message; context menus pass the row they were opened on. */
  requestAction(kind: "move" | "delete", rows = this.targets()) {
    if (this.state.busy || this.state.snapshot.phase !== "online") return;
    if (!rows.length) return;
    if (kind === "move" && new Set(rows.map((r) => r.account)).size !== 1) {
      this.patch({
        report: {
          requested: rows.length,
          queued: 0,
          unconfirmed: rows.length,
          error: m.mailbox_error_cross_account(),
        },
      });
      return;
    }
    this.patch({ prompt: { kind, rows: rows.map((r) => ({ ...r })) } });
  }
  async perform(
    action: MailAction,
    targets = this.targets(),
  ): Promise<BatchReport | null> {
    if (
      this.state.busy ||
      !targets.length ||
      this.state.snapshot.phase !== "online"
    )
      return null;
    const frozen = [
      ...new Map(targets.map((r) => [messageKey(r), { ...r }])).values(),
    ];
    const context = this.context,
      epoch = this.state.snapshot.connection_epoch;
    const writesSeen = action.action === "mark" && action.flag === "seen";
    if (writesSeen) {
      const selected = this.state.selected && messageKey(this.state.selected);
      for (const row of frozen) {
        const key = messageKey(row);
        this.manualSeen.add(key);
        if (key === selected) this.cancelReadDwell();
      }
    }
    this.patch({ busy: true, report: null });
    let queued = 0,
      unchanged = 0;
    const accepted = new Set<string>();
    let error: string | null = null;
    try {
      const groups = new Map<string, UiSummary[]>();
      for (const row of frozen) {
        const k = folderKey(row);
        groups.set(k, [...(groups.get(k) ?? []), row]);
      }
      if (
        action.action === "move" &&
        new Set(frozen.map((r) => r.account)).size > 1
      )
        throw new Error(m.mailbox_error_cross_account());
      for (const group of groups.values())
        for (let offset = 0; offset < group.length; offset += 500) {
          const rows = group.slice(offset, offset + 500),
            first = rows[0];
          try {
            if (writesSeen) {
              const opening = rows.flatMap((row) => this.openingReads.get(messageKey(row)) ?? []);
              if (opening.length) await Promise.all(opening);
            }
            if (
              this.state.snapshot.phase !== "online" ||
              this.state.snapshot.connection_epoch !== epoch
            )
              throw new Error(m.mailbox_error_connection_changed());
            let request: WriteRequest;
            if (action.action === "archive") {
              const target = this.foldersOf(first.account).find(
                (f) =>
                  f.present && f.role === "archive" && f.name !== first.folder,
              );
              if (!target) {
                error=m.mailbox_error_no_archive({ account: this.label(first.account) });
                continue;
              }
              request = {
                action: "move",
                target: target.name,
                account: first.account,
                folder: first.folder,
                uids: rows.map((r) => r.uid),
              };
            } else
              request = {
                ...action,
                account: first.account,
                folder: first.folder,
                uids: rows.map((r) => r.uid),
              };
            const receipt = await this.bridge.mailbox.write(request);
            const result = validateReceipt(receipt, request.uids);
            queued += result.queued;
            unchanged += result.unchanged;
            for (const uid of result.accepted)
              accepted.add(messageKey({ ...first, uid }));
            if (result.error) error = result.error;
          } catch (e) {
            error = unconfirmedWrite(e);
          }
        }
    } catch (e) {
      error = e instanceof Error ? e.message : m.mailbox_error_unconfirmed();
    } finally {
      if (writesSeen)
        for (const row of frozen) this.manualSeen.delete(messageKey(row));
      // 仅失效受写入影响的缓存条目与非当前作用域，避免盲目清空无关邮件详情。
      const activeKey = scopeKey(this.state.scope);
      for (const cachedKey of [...this.rows.keys()]) {
        if (cachedKey !== activeKey) this.rows.delete(cachedKey);
      }
      for (const row of frozen) {
        this.details.delete(messageKey(row));
      }
      const selected = this.state.selectedRow;
      if (selected && accepted.has(messageKey(selected))) {
        if (action.action === "mark")
          this.patch({
            selectedRow: { ...selected, [action.flag]: action.value },
          });
        else this.clearSelection();
      }
      const report = {
        requested: frozen.length,
        queued,
        unconfirmed: frozen.length - queued - unchanged,
        unchanged,
        error,
      };
      if (context === this.context)
        this.patch({
          report,
          checked: [
            ...this.state.checked.filter(
              (r) => !frozen.some((f) => messageKey(f) === messageKey(r)),
            ),
            ...frozen.filter((r) => !accepted.has(messageKey(r))),
          ],
        });
      this.patch({ busy: false });
      // Refresh after the durable receipts, not optimistic JS mutations.
      if (this.state.snapshot.phase === "online") void this.refresh(false);
    }
    return {
      requested: frozen.length,
      queued,
      unconfirmed: frozen.length - queued - unchanged,
      unchanged,
      error,
    };
  }
  async openThread() {
    if (this.state.threadOpen) {
      this.threadRequests.invalidate();
      this.patch({ threadOpen: false, threadLoading: false });
      return;
    }
    const row = this.state.selectedRow;
    if (!row) return;
    this.threadRequests.invalidate();
    this.patch({
      threadOpen: true,
      threadLoading: false,
      threadRoot: { account: row.account, folder: row.folder, uid: row.uid },
      threadRows: [],
      threadId: 0,
      threadOffset: 0,
      threadTotal: 0,
      threadError: null,
    });
    await this.moreThread();
  }
  async moreThread() {
    const s = this.state;
    if (
      !s.threadRoot ||
      s.threadLoading ||
      s.threadRows.length >= MAX_ROWS ||
      s.snapshot.phase !== "online"
    )
      return;
    const current = this.threadRequests.begin(),
      root = s.threadRoot,
      offset = s.threadOffset;
    this.patch({ threadLoading: true, threadError: null });
    try {
      const page = await this.bridge.mailbox.thread(root, offset);
      if (!current() || this.stopped) return;
      if (offset > 0 && page.total !== s.threadTotal)
        throw new Error("thread membership changed");
      if (
        page.messages.some((message) => message.account !== root.account) ||
        (offset > 0 && s.threadId !== page.thread_id)
      )
        throw new Error("thread changed");
      const rows = [
        ...new Map(
          [...this.state.threadRows, ...page.messages].map((r) => [
            messageKey(r),
            this.withOpeningRead(r),
          ]),
        ).values(),
      ];
      if (page.messages.length === 0 && offset < page.total)
        throw new Error("empty incomplete page");
      this.patch({
        threadRows: rows,
        threadId: page.thread_id,
        threadTotal: page.total,
        threadOffset: offset + page.messages.length,
        threadLoading: false,
      });
    } catch (e) {
      if (current())
        this.patch({
          threadLoading: false,
          threadError: describe(e, m.mailbox_error_thread()),
        });
    }
  }
}
