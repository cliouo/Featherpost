import { applyEffectiveLocales } from '@featherpost/i18n';
import { m } from '@featherpost/i18n/messages';

import type {
  MailBridge,
  MessageIdentity,
  OpenIntent,
  UiAgentInfo,
  UiBootstrapSnapshot,
  UiFrontendInfo,
  UiReadingPolicy,
  UiSnapshot,
} from '../bridge/types';
import { errorCode } from '../bridge/errors';
import { compatBlocksWrites } from '../bridge/types';
import type { Preferences } from '../preferences';
import { preferenceStorage, readPreferences, savePreferences } from '../preferences';
import { ContributionRegistry, copyContribution, type Disposable } from './registry';
import { Store } from './store';
import type {
  Bundle,
  CommandContext,
  CommandContribution,
  EnabledWhen,
  HostComposeContext,
  HostContextProviders,
  HostContextSnapshot,
  HostMailboxContext,
  HostScopeSummary,
  HostSettingsContext,
  View,
} from './types';

const VALID_SCOPE_KINDS = new Set<HostScopeSummary['kind']>(['smart', 'folder', 'unread', 'search']);
const VALID_SMART_FOLDERS = new Set<NonNullable<HostScopeSummary['smartFolder']>>([
  'inbox',
  'all',
  'unread',
  'starred',
  'attachments',
]);
const VALID_SEND_STATES = new Set<NonNullable<HostComposeContext['sendState']>>([
  'editing',
  'failed',
  'sending',
  'unknown',
  'sent',
]);
const MAX_INTENTS_PER_DRAIN = 16;

function sanitizeIdentity(value: MessageIdentity | null | undefined): Readonly<MessageIdentity> | null {
  if (!value || typeof value.account !== 'string' || typeof value.folder !== 'string' || typeof value.uid !== 'string') {
    return null;
  }
  return Object.freeze({
    account: value.account,
    folder: value.folder,
    uid: value.uid,
  });
}

function sanitizeScope(scope: HostScopeSummary | null | undefined): Readonly<HostScopeSummary> | null {
  if (!scope || !VALID_SCOPE_KINDS.has(scope.kind)) return null;
  const clean: HostScopeSummary = { kind: scope.kind };
  if (typeof scope.account === 'string' && scope.account) clean.account = scope.account;
  if (Array.isArray(scope.accounts)) {
    clean.accounts = Object.freeze(scope.accounts.filter((id): id is string => typeof id === 'string'));
  }
  if (typeof scope.folder === 'string' && scope.folder) clean.folder = scope.folder;
  if (scope.smartFolder && VALID_SMART_FOLDERS.has(scope.smartFolder)) clean.smartFolder = scope.smartFolder;
  if (typeof scope.groupId === 'string' && scope.groupId) clean.groupId = scope.groupId;
  if (typeof scope.groupName === 'string' && scope.groupName) clean.groupName = scope.groupName;
  if (typeof scope.unreadOnly === 'boolean') clean.unreadOnly = scope.unreadOnly;
  if (typeof scope.searchQuery === 'string' && scope.searchQuery) clean.searchQuery = scope.searchQuery;
  return Object.freeze(clean);
}

function sanitizeMailboxContext(raw: HostMailboxContext | null | undefined): Readonly<HostMailboxContext> | null {
  if (!raw || typeof raw !== 'object') return null;
  const checked = Array.isArray(raw.checkedMessages)
    ? raw.checkedMessages
        .map((item) => sanitizeIdentity(item))
        .filter((item): item is Readonly<MessageIdentity> => item !== null)
    : [];
  const selectedThreadId =
    typeof raw.selectedThreadId === 'number' && Number.isInteger(raw.selectedThreadId) && raw.selectedThreadId > 0
      ? raw.selectedThreadId
      : null;
  const targetMessages = Array.isArray(raw.targetMessages)
    ? Object.freeze(
        raw.targetMessages
          .map((item) => sanitizeIdentity(item))
          .filter((item): item is Readonly<MessageIdentity> => item !== null),
      )
    : undefined;
  return Object.freeze({
    scope: sanitizeScope(raw.scope),
    selectedMessage: sanitizeIdentity(raw.selectedMessage),
    selectedThreadId,
    checkedMessages: Object.freeze(checked),
    threadOpen: Boolean(raw.threadOpen),
    totalMessages: typeof raw.totalMessages === 'number' && Number.isFinite(raw.totalMessages) ? Math.max(0, Math.trunc(raw.totalMessages)) : 0,
    ...(typeof raw.busy === 'boolean' ? { busy: raw.busy } : {}),
    ...(targetMessages !== undefined ? { targetMessages } : {}),
  });
}

function sanitizeComposeContext(raw: HostComposeContext | null | undefined): Readonly<HostComposeContext> | null {
  if (!raw || typeof raw !== 'object') return null;
  const draftId = typeof raw.draftId === 'string' && raw.draftId ? raw.draftId : null;
  const sendState = raw.sendState && VALID_SEND_STATES.has(raw.sendState) ? raw.sendState : null;
  return Object.freeze({
    draftId,
    sendState,
    inline: Boolean(raw.inline),
    collapsed: Boolean(raw.collapsed),
    dirty: Boolean(raw.dirty),
  });
}

function sanitizeSettingsContext(raw: HostSettingsContext | null | undefined): Readonly<HostSettingsContext> | null {
  if (!raw || typeof raw !== 'object') return null;
  return Object.freeze({
    section: typeof raw.section === 'string' && raw.section ? raw.section : null,
    dirty: Boolean(raw.dirty),
  });
}

export interface HostState {
  activeViewId: string;
  snapshot: UiSnapshot;
  bootstrapping: boolean;
  preferences: Preferences;
  toast: string | null;
  /** 注册失败等宿主诊断（「设置 → 扩展」展示）。邮箱照常启动。 */
  diagnostics: readonly string[];
  frontendInfo: UiFrontendInfo | null;
  frontendInfoError: string | null;
  /** 启动快照携带的后台版本与协议代（不含本机路径与 PID）。 */
  agentInfo: UiAgentInfo | null;
  /** 启动快照携带的阅读与远程内容策略（按需在「设置 → 阅读与隐私」中复用与刷新）。 */
  readingPolicy: UiReadingPolicy | null;
  /** 当前选中的邮件——命令的受限上下文之一。 */
  selection: { identity: MessageIdentity; subject: string } | null;
}

const initialSnapshot: UiSnapshot = {
  frontend_id: '',
  phase: 'disconnected',
  attempt: null,
  retry_in_ms: null,
  revision: -1,
  connection_epoch: 0,
  version: null,
  accounts: [],
  principal: null,
  identity_failure: null,
  partial: false,
  compat: 'unknown',
};

export type OptionalModule = {
  /** 停用时「设置 → 扩展」仍要显示人话名字，不能只剩 id。 */
  title: string;
  bundle: () => Bundle;
  defaultEnabled: boolean;
};

/**
 * 宿主：注册表 + 布局状态 + 命令上下文 + 可选模块开关。它不知道任何邮件领域逻辑——
 * 那些在模块里；它只保证坏模块不拖垮邮箱、命令只拿到受限上下文。
 */
export class Host {
  readonly registry = new ContributionRegistry<View>();
  readonly state = new Store<HostState>({
    activeViewId: '',
    snapshot: initialSnapshot,
    bootstrapping: false,
    preferences: readPreferences(preferenceStorage()),
    toast: null,
    diagnostics: [],
    frontendInfo: null,
    frontendInfoError: null,
    agentInfo: null,
    readingPolicy: null,
    selection: null,
  });
  private optional = new Map<string, { module: OptionalModule; handle: { dispose(): void } | null }>();
  private toastTimer: ReturnType<typeof setTimeout> | null = null;
  private lifecycle = 0;
  private navigationGuards = new Set<(id:string, next:()=>void,cancel:()=>void)=>boolean>();
  private unsubscribe: Array<() => void> = [];
  private intentHandlers = new Set<(intent: OpenIntent) => void>();
  private intentDrain: Promise<void> | null = null;
  private intentDrainLifecycle = 0;
  private intentDrainRerun = false;
  private contextProviders = new Map<keyof HostContextProviders, () => unknown>();
  private startupBarriers: Array<Promise<unknown>> = [];
  private bootstrapConsumers = new Set<
    (boot: UiBootstrapSnapshot, snapshot: UiSnapshot) => void
  >();
  private bootstrapping = false;
  private initialBootstrapResolved = false;
  private initialBootstrapWaiters: Array<() => void> = [];
  private pendingStateSnapshot: UiSnapshot | null = null;
  private hydratedEpoch = 0;
  private bootstrapSupported: boolean | null = null;
  private frontendInfoEpoch = 0;
  private frontendInfoInFlight: Promise<void> | null = null;

  constructor(readonly bridge: MailBridge) {}

  /** 内置模块：注册失败是宿主 bug，直接抛——没有邮箱视图的壳不该起来。 */
  registerBuiltin(bundle: Bundle): Disposable {
    return this.registry.register(copyContribution(bundle, { builtin: true }));
  }

  /** 可选模块：失败只记诊断，不影响其他模块（ADR-0031 决策 5「失败可见」）。 */
  registerOptional(moduleId: string, module: OptionalModule) {
    this.optional.set(moduleId, { module, handle: null });
    if (module.defaultEnabled) this.setModuleEnabled(moduleId, true);
  }

  setModuleEnabled(moduleId: string, enabled: boolean): boolean {
    const entry = this.optional.get(moduleId);
    if (!entry) return false;
    if (enabled && !entry.handle) {
      try {
        entry.handle = this.registry.register(entry.module.bundle());
      } catch (error) {
        this.diagnose(
          m.extensions_host_enable_failed({
            id: moduleId,
            reason: error instanceof Error ? error.message : String(error),
          }),
        );
        return false;
      }
    } else if (!enabled && entry.handle) {
      const wasActive = this.registry
        .getSnapshot()
        .views.some(({ moduleId: owner, value }) => owner === moduleId && value.id === this.state.getSnapshot().activeViewId);
      entry.handle.dispose();
      entry.handle = null;
      // 停用无遗留：正在看的视图属于它，就回邮箱。
      if (wasActive) this.openRole('mailbox');
    }
    return true;
  }

  isModuleEnabled(moduleId: string): boolean {
    return this.optional.get(moduleId)?.handle != null;
  }

  optionalModules(): { moduleId: string; title: string; enabled: boolean }[] {
    return [...this.optional.entries()].map(([moduleId, entry]) => ({
      moduleId,
      title: entry.module.title,
      enabled: entry.handle != null,
    }));
  }

  finishAssembly() {
    this.registry.requireRoles(['mailbox', 'settings']);
    this.openRole('mailbox');
  }

  openRole(role: 'mailbox' | 'settings'): boolean {
    return this.openView(this.registry.resolveRole(role).id);
  }

  beforeNavigate(guard: (id: string, next: () => void, cancel: () => void) => boolean) {
    this.navigationGuards.add(guard);
    return () => {
      this.navigationGuards.delete(guard);
    };
  }

  /**
   * 统一的「先获准离开，再执行一次」导航守卫入口。
   * 无需确认时同步调用 `run` 并返回 `true`；需要用户确认时返回 `false`，
   * 待确认后再执行一次 `run`，取消则调用一次 `onCancel`。
   */
  runAfterLeave(
    targetViewId: string,
    run: () => void,
    onCancel: () => void = () => {},
  ): boolean {
    const guards = [...this.navigationGuards];
    let settled = false;
    const finishCancel = () => {
      if (settled) return;
      settled = true;
      onCancel();
    };
    const finishRun = () => {
      if (settled) return;
      settled = true;
      run();
    };
    if (targetViewId === this.state.getSnapshot().activeViewId || guards.length === 0) {
      finishRun();
      return true;
    }
    const step = (index: number): boolean => {
      for (let i = index; i < guards.length; i++) {
        const guard = guards[i]!;
        let continued = false;
        const allowed = guard(
          targetViewId,
          () => {
            if (continued || settled) return;
            continued = true;
            if (step(i + 1)) finishRun();
          },
          finishCancel,
        );
        if (!allowed) return false;
      }
      return true;
    };
    if (step(0)) {
      finishRun();
      return true;
    }
    return false;
  }

  approveNavigation(id: string): Promise<boolean> {
    return new Promise((resolve) => {
      this.runAfterLeave(
        id,
        () => resolve(true),
        () => resolve(false),
      );
    });
  }

  openView(id: string): boolean {
    if (!this.registry.findView(id)) {
      this.diagnose(m.extensions_host_view_missing({ id }));
      return false;
    }
    return this.runAfterLeave(id, () => {
      if (!this.registry.findView(id)) return;
      this.state.patch({ activeViewId: id });
    });
  }

  execute(commandId: string) {
    const command = this.registry.findCommand(commandId);
    if (!command) return;
    if (!this.canExecute(command)) return;
    try {
      command.execute(this.commandContext());
    } catch (error) {
      this.diagnose(
        m.extensions_host_command_failed({
          id: commandId,
          reason: error instanceof Error ? error.message : String(error),
        }),
      );
      this.notify(m.extensions_host_command_failed_toast());
    }
  }

  canExecute(
    commandOrId: string | CommandContribution,
    contextSnapshot?: HostContextSnapshot,
  ): boolean {
    const command =
      typeof commandOrId === 'string'
        ? this.registry.findCommand(commandOrId)
        : commandOrId;
    if (!command) return false;
    if (!this.isEnabled(command.enabledWhen, contextSnapshot)) return false;
    if (command.canExecute) {
      try {
        return Boolean(command.canExecute(this.commandContext()));
      } catch {
        return false;
      }
    }
    return true;
  }

  isEnabled(when: EnabledWhen | undefined, contextSnapshot?: HostContextSnapshot): boolean {
    const state = this.state.getSnapshot();
    const phase = contextSnapshot?.phase ?? state.snapshot.phase;
    const compat = contextSnapshot?.compat ?? state.snapshot.compat;
    // 版本不一致时，「在线」类命令（写信、标记、归档等写入口）一律禁用；桥侧另有同一道闸门。
    const writable = phase === 'online' && !compatBlocksWrites({ compat });
    const condition = when ?? 'always';
    if (condition === 'always') return true;
    if (condition === 'online') return writable;
    if (
      condition === 'message-selected' ||
      condition === 'online-message-selected' ||
      condition === 'targets' ||
      condition === 'online-targets' ||
      condition === 'checked-messages'
    ) {
      const activeViewId = contextSnapshot?.activeViewId ?? state.activeViewId;
      if (!this.isMailboxViewActive(activeViewId)) return false;
      const mailbox = contextSnapshot
        ? contextSnapshot.mailbox
        : sanitizeMailboxContext(this.readProvider('mailbox'));
      const mailboxBusy = Boolean(mailbox?.busy);
      const selected = contextSnapshot
        ? contextSnapshot.selectedMessage
        : (mailbox?.selectedMessage ?? sanitizeIdentity(state.selection?.identity));
      const checked = contextSnapshot?.checkedMessages ?? mailbox?.checkedMessages ?? [];
      const hasTargets =
        mailbox?.targetMessages !== undefined
          ? mailbox.targetMessages.length > 0
          : checked.length > 0 || selected !== null;
      switch (condition) {
        case 'message-selected':
          return selected !== null;
        case 'online-message-selected':
          return selected !== null && writable && !mailboxBusy;
        case 'targets':
          return hasTargets;
        case 'online-targets':
          return hasTargets && writable && !mailboxBusy;
        case 'checked-messages':
          return checked.length > 0 && !mailboxBusy;
      }
    }
    // 未知条件运行时 fail-closed 拒绝，避免宽放未识别的声明式守卫。
    return false;
  }

  setSelection(selection: HostState['selection']) {
    this.state.patch({ selection });
  }

  /** 注册非秘密只读上下文提供者（邮箱范围/选中线程、草稿 ID、设置分区），返回注销函数。 */
  registerContextProvider<K extends keyof HostContextProviders>(
    key: K,
    provider: () => HostContextProviders[K] | null,
  ): () => void {
    this.contextProviders.set(key, provider);
    return () => {
      if (this.contextProviders.get(key) === provider) {
        this.contextProviders.delete(key);
      }
    };
  }

  private readProvider<K extends keyof HostContextProviders>(key: K): HostContextProviders[K] | null {
    const provider = this.contextProviders.get(key);
    if (!provider) return null;
    try {
      return (provider() as HostContextProviders[K] | null | undefined) ?? null;
    } catch {
      return null;
    }
  }

  private isMailboxViewActive(activeViewId: string): boolean {
    const mailboxView = this.registry
      .getSnapshot()
      .views.find(({ value }) => value.role === 'mailbox')?.value;
    if (!mailboxView) return true;
    return activeViewId === mailboxView.id;
  }

  /**
   * 返回只读、经过白名单净化的 UI 上下文快照。
   * 绝不包含任何凭据、密码、令牌、身份主体、邮件正文或原始 HTML。
   */
  getContextSnapshot(): HostContextSnapshot {
    const state = this.state.getSnapshot();
    const mailbox = sanitizeMailboxContext(this.readProvider('mailbox'));
    const compose = sanitizeComposeContext(this.readProvider('compose'));
    const settings = sanitizeSettingsContext(this.readProvider('settings'));
    const selectedMessage = mailbox?.selectedMessage ?? sanitizeIdentity(state.selection?.identity);
    const checkedMessages = mailbox?.checkedMessages ?? Object.freeze([]);
    const accountIds = Object.freeze(
      state.snapshot.accounts
        .map((item) => item.account)
        .filter((account): account is string => typeof account === 'string'),
    );

    return Object.freeze({
      activeViewId: state.activeViewId,
      online: state.snapshot.phase === 'online',
      phase: state.snapshot.phase,
      compat: state.snapshot.compat,
      accountIds,
      selectedMessage,
      selectedThreadId: mailbox?.selectedThreadId ?? null,
      checkedMessages,
      scope: mailbox?.scope ?? null,
      activeDraftId: compose?.draftId ?? null,
      activeSettingsSection: settings?.section ?? null,
      theme: state.preferences.theme,
      density: state.preferences.density,
      mailbox,
      compose,
      settings,
    });
  }

  notify(text: string) {
    if (this.toastTimer) clearTimeout(this.toastTimer);
    this.state.patch({ toast: text });
    this.toastTimer = setTimeout(() => this.state.patch({ toast: null }), 3200);
  }

  setPreferences(preferences: Preferences) {
    this.state.patch({ preferences });
    savePreferences(preferences, preferenceStorage());
  }

  onIntent(handler: (intent: OpenIntent) => void) {
    this.intentHandlers.add(handler);
    return () => {
      this.intentHandlers.delete(handler);
    };
  }

  /** 注册在 `ui_bootstrap` 之前必须完成的推送订阅屏障（subscribe-before-snapshot，零漏失效）。 */
  registerStartupBarrier(task: Promise<unknown>) {
    this.startupBarriers.push(task);
  }

  /** 注册只读启动快照同步注水消费方（邮箱/草稿角标/语言偏好），返回注销函数。 */
  registerBootstrapConsumer(
    consumer: (boot: UiBootstrapSnapshot, snapshot: UiSnapshot) => void,
  ): () => void {
    this.bootstrapConsumers.add(consumer);
    return () => {
      this.bootstrapConsumers.delete(consumer);
    };
  }

  setReadingPolicy(readingPolicy: UiReadingPolicy | null) {
    this.state.patch({ readingPolicy });
  }

  /** 按需拉取前端清单（仅「设置 → 连接」打开时调用，启动阶段零 `listFrontends` RPC）。 */
  async ensureFrontendInfo(): Promise<void> {
    const snap = this.state.getSnapshot().snapshot;
    if (snap.phase !== 'online') return;
    const epoch = snap.connection_epoch;
    if (
      this.frontendInfoEpoch === epoch &&
      this.state.getSnapshot().frontendInfo !== null
    ) {
      return;
    }
    if (this.frontendInfoInFlight) return this.frontendInfoInFlight;
    const task = this.loadFrontendInfo(epoch).finally(() => {
      if (this.frontendInfoInFlight === task) {
        this.frontendInfoInFlight = null;
      }
    });
    this.frontendInfoInFlight = task;
    return task;
  }

  /**
   * Waits for the initial startup snapshot/bootstrap to settle (online or offline)
   * or until `timeoutMs` elapses, keeping the static HTML skeleton on screen until
   * real data arrives on fast launches while never stalling offline/slow boots.
   */
  waitForInitialBootstrap(timeoutMs = 250): Promise<void> {
    if (!this.bridge.available || this.initialBootstrapResolved) {
      return Promise.resolve();
    }
    return new Promise<void>((resolve) => {
      let settled = false;
      const done = () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve();
      };
      const timer = setTimeout(done, timeoutMs);
      this.initialBootstrapWaiters.push(done);
    });
  }

  private settleInitialBootstrap() {
    if (this.state.getSnapshot().bootstrapping) {
      this.state.patch({ bootstrapping: false });
    }
    if (this.initialBootstrapResolved) return;
    this.initialBootstrapResolved = true;
    const waiters = this.initialBootstrapWaiters.splice(0);
    for (const resolve of waiters) resolve();
  }

  async start() {
    const lifecycle = ++this.lifecycle;
    if (!this.bridge.available) {
      this.settleInitialBootstrap();
      return;
    }
    this.state.patch({ bootstrapping: true });
    try {
      let pushed = false;
      const [stopState, stopIntent] = await Promise.all([
        this.bridge.subscribe((snapshot) => {
          if (lifecycle !== this.lifecycle) return;
          pushed = true;
          this.acceptSnapshot(snapshot);
        }),
        this.bridge.onIntent((intent) => {
          if (lifecycle !== this.lifecycle) return;
          this.deliverIntent(intent);
        }),
        // 先注册全部 `maild://` 推送订阅再读快照（Codex B3），避免冷启动窗口漏掉失效推送。
        ...this.startupBarriers.map((barrier) => barrier.catch(() => {})),
      ]);
      if (lifecycle !== this.lifecycle) {
        stopState();
        stopIntent();
        this.settleInitialBootstrap();
        return;
      }
      this.unsubscribe.push(stopState, stopIntent);

      if (this.bridge.bootstrap) {
        this.bootstrapping = true;
        this.pendingStateSnapshot = null;
        let boot: UiBootstrapSnapshot | null = null;
        try {
          boot = await this.bridge.bootstrap();
        } catch {
          boot = null;
        } finally {
          this.bootstrapping = false;
        }
        if (lifecycle !== this.lifecycle) {
          this.settleInitialBootstrap();
          return;
        }
        if (boot) {
          this.applyBootstrapSnapshot(boot);
        } else {
          const buffered = this.pendingStateSnapshot;
          this.pendingStateSnapshot = null;
          if (buffered) {
            this.acceptSnapshot(buffered);
          } else {
            const initial = await this.bridge.snapshot();
            if (lifecycle !== this.lifecycle) {
              this.settleInitialBootstrap();
              return;
            }
            if (!pushed) this.acceptSnapshot(initial);
          }
        }
      } else {
        // 先订阅再读：若等待期间状态泵已推过帧，迟到的首读快照直接丢弃，避免覆盖同 revision 的握手补推。
        const initial = await this.bridge.snapshot();
        if (lifecycle !== this.lifecycle) {
          this.settleInitialBootstrap();
          return;
        }
        if (!pushed) {
          this.acceptSnapshot(initial);
        }
      }
      this.settleInitialBootstrap();
      // 冷启动兜底：在注册完意图监听并接纳首帧快照后，主动排空 WKWebView 启动前已排队的意图。
      await this.drainIntents(lifecycle);
    } catch {
      this.settleInitialBootstrap();
      this.diagnose(m.extensions_host_subscribe_failed());
    }
  }

  stop() {
    this.lifecycle++;
    this.bootstrapping = false;
    this.settleInitialBootstrap();
    this.pendingStateSnapshot = null;
    this.intentDrainRerun = false;
    for (const stop of this.unsubscribe) stop();
    this.unsubscribe = [];
  }

  private deliverIntent(intent: OpenIntent) {
    for (const handler of this.intentHandlers) handler(intent);
  }

  private drainIntents(lifecycle: number): Promise<void> {
    const claim = this.bridge.claimIntent;
    if (!claim || lifecycle !== this.lifecycle) return Promise.resolve();
    if (this.intentDrain && this.intentDrainLifecycle === lifecycle) {
      this.intentDrainRerun = true;
      return this.intentDrain;
    }
    this.intentDrainLifecycle = lifecycle;
    const run = async () => {
      try {
        let delivered = 0;
        do {
          this.intentDrainRerun = false;
          while (delivered < MAX_INTENTS_PER_DRAIN) {
            if (lifecycle !== this.lifecycle) return;
            let intent: OpenIntent | null;
            try {
              intent = await claim.call(this.bridge);
            } catch {
              return;
            }
            if (lifecycle !== this.lifecycle) return;
            if (!intent) break;
            delivered++;
            this.deliverIntent(intent);
          }
        } while (
          this.intentDrainRerun &&
          delivered < MAX_INTENTS_PER_DRAIN &&
          lifecycle === this.lifecycle
        );
      } finally {
        if (this.intentDrain === current) {
          this.intentDrain = null;
        }
      }
    };
    const current = run();
    this.intentDrain = current;
    return current;
  }

  private mergeNewerSnapshot(base: UiSnapshot, candidate: UiSnapshot | null): UiSnapshot {
    if (!candidate) return base;
    if (candidate.connection_epoch > base.connection_epoch) return candidate;
    if (candidate.connection_epoch < base.connection_epoch) return base;
    if (candidate.revision > base.revision) return candidate;
    if (candidate.revision < base.revision) return base;
    if (candidate.compat !== 'unknown' && base.compat === 'unknown') {
      return { ...base, compat: candidate.compat };
    }
    return base;
  }

  private applyBootstrapSnapshot(boot: UiBootstrapSnapshot) {
    const buffered = this.pendingStateSnapshot;
    this.pendingStateSnapshot = null;

    if (boot.locale?.effective) {
      applyEffectiveLocales(boot.locale.effective);
    }

    const metaPatch: Partial<HostState> = {};
    if (boot.agent_info !== undefined) {
      metaPatch.agentInfo = boot.agent_info ?? null;
    }
    if (boot.reading_policy !== undefined) {
      metaPatch.readingPolicy = boot.reading_policy ?? null;
    }
    if (Object.keys(metaPatch).length > 0) {
      this.state.patch(metaPatch);
    }

    if (!boot.supported) {
      this.bootstrapSupported = false;
      const merged = this.mergeNewerSnapshot(boot.snapshot, buffered);
      this.acceptSnapshot(merged);
      return;
    }

    if (boot.snapshot.phase === 'online') {
      this.bootstrapSupported = true;
      this.hydratedEpoch = Math.max(this.hydratedEpoch, boot.snapshot.connection_epoch);
      // 先同步注水全部启动消费方（MailboxController / LazyComposeHandle / LanguageController），
      // 再推送在线快照，彻底避免订阅方抢跑发起重复的 profiles/folders/query 瀑布请求。
      for (const consumer of this.bootstrapConsumers) {
        consumer(boot, boot.snapshot);
      }
      this.acceptSnapshotDirect(boot.snapshot);
      if (buffered) {
        this.acceptSnapshot(buffered);
      }
      return;
    }

    // 后台尚未上线（connecting/disconnected）：先落盘当前连接状态，待上线沿再触发单次 `ui_bootstrap`。
    const merged = this.mergeNewerSnapshot(boot.snapshot, buffered);
    this.acceptSnapshot(merged);
  }

  private async hydrateOnlineTransition(triggerSnapshot: UiSnapshot, lifecycle: number) {
    if (!this.bridge.bootstrap || this.bootstrapping) return;
    this.bootstrapping = true;
    this.pendingStateSnapshot = triggerSnapshot;
    let boot: UiBootstrapSnapshot | null = null;
    try {
      boot = await this.bridge.bootstrap();
    } catch {
      boot = null;
    } finally {
      this.bootstrapping = false;
    }
    if (lifecycle !== this.lifecycle) return;
    if (boot) {
      this.applyBootstrapSnapshot(boot);
    } else {
      const buffered = this.pendingStateSnapshot;
      this.pendingStateSnapshot = null;
      this.hydratedEpoch = Math.max(this.hydratedEpoch, triggerSnapshot.connection_epoch);
      this.acceptSnapshotDirect(buffered ?? triggerSnapshot);
    }
  }

  private acceptSnapshot(snapshot: UiSnapshot) {
    if (this.bootstrapping) {
      this.pendingStateSnapshot = this.pendingStateSnapshot
        ? this.mergeNewerSnapshot(this.pendingStateSnapshot, snapshot)
        : snapshot;
      return;
    }
    const current = this.state.getSnapshot().snapshot;
    if (snapshot.connection_epoch < current.connection_epoch) return;
    if (snapshot.connection_epoch === current.connection_epoch && snapshot.revision < current.revision) return;
    if (
      snapshot.connection_epoch === current.connection_epoch &&
      snapshot.revision === current.revision &&
      snapshot.compat === current.compat
    ) {
      return;
    }
    if (
      snapshot.phase === 'online' &&
      snapshot.connection_epoch > this.hydratedEpoch &&
      this.bridge.bootstrap &&
      this.bootstrapSupported !== false
    ) {
      void this.hydrateOnlineTransition(snapshot, this.lifecycle);
      return;
    }
    this.acceptSnapshotDirect(snapshot);
  }

  private acceptSnapshotDirect(snapshot: UiSnapshot) {
    const current = this.state.getSnapshot().snapshot;
    if (snapshot.connection_epoch < current.connection_epoch) return;
    if (snapshot.connection_epoch === current.connection_epoch && snapshot.revision < current.revision) return;
    // 握手结论变化时 Rust 侧以同一 revision 补推一帧（单一推送任务，顺序单调），只认同一连接 epoch 内的结论变化。
    if (
      snapshot.connection_epoch === current.connection_epoch &&
      snapshot.revision === current.revision &&
      snapshot.compat === current.compat
    ) {
      return;
    }
    if (snapshot.connection_epoch !== current.connection_epoch) {
      this.frontendInfoEpoch = 0;
    }
    if (this.state.getSnapshot().bootstrapping && !this.bootstrapping) {
      this.state.patch({ snapshot, bootstrapping: false });
    } else {
      this.state.patch({ snapshot });
    }
  }

  private async loadFrontendInfo(epoch: number) {
    try {
      const info = await this.bridge.frontendInfo();
      if (this.state.getSnapshot().snapshot.connection_epoch !== epoch) return;
      this.frontendInfoEpoch = epoch;
      this.state.patch({ frontendInfo: info, frontendInfoError: null });
    } catch (error) {
      if (this.state.getSnapshot().snapshot.connection_epoch !== epoch) return;
      this.state.patch({
        frontendInfoError:
          errorCode(error) === 'denied'
            ? m.extensions_host_frontend_info_denied()
            : m.extensions_host_frontend_info_failed(),
      });
    }
  }

  private commandContext(): CommandContext {
    const state = this.state.getSnapshot();
    return {
      openView: (id) => this.openView(id),
      selection: state.selection?.identity ?? null,
      selectionSubject: state.selection?.subject ?? null,
      online: state.snapshot.phase === 'online',
      notify: (text) => this.notify(text),
    };
  }

  private diagnose(text: string) {
    const diagnostics = [...this.state.getSnapshot().diagnostics, text].slice(-20);
    this.state.patch({ diagnostics });
  }
}
