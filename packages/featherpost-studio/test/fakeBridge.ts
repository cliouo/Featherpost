import {FakeSettings} from './fakeSettings';
import {FakeMailbox} from './fakeMailbox';
import { FakeCompose } from './fakeCompose';
import type {
  FolderIdentity, LocaleBridge, MailBridge, MessageIdentity, OpenIntent, UiBackfillPreview, UiBackfillResult,
  UiDocument, UiFolder, UiFrontendInfo, UiInboxRule, UiInboxRulesSnapshot, UiLink,
  UiLocale, UiLocalePreference, UiLocaleUpdate, UiMessage, UiPage, UiReadingPolicy, UiReadingPolicyPatch,
  UiSetThreadMutedResult, UiSnapshot, UiSummary, UiUnsubscribeResult,
} from '../src/bridge/types';
import { BridgeError } from '../src/bridge/errors';
import { BRAND } from '../src/brand';

export function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

export const online: UiSnapshot = {
  frontend_id: BRAND.bundledFrontendId,
  phase: 'online',
  attempt: null,
  retry_in_ms: null,
  revision: 1,
  connection_epoch: 1,
  version: '0.1.0',
  accounts: [{ account: 'demo', state: 'online', detail: '' }],
  principal: `frontend:${BRAND.bundledFrontendId}`,
  identity_failure: null,
  partial: false,
  compat: 'compatible',
};

export function folder(name: string, role = '', unseen = 0): UiFolder {
  return { account: 'demo', name, display_name: name, role, present: true, total: 1, unseen };
}

export function summary(folderName: string, uid: string, subject = uid): UiSummary {
  return {
    account: 'demo', folder: folderName, uid, sender: 'a@b', recipient: 'me@b', subject, snippet: '',
    received_at: 100, date_at: 100, sort_at: 100, has_attachments: false, seen: true, flagged: false,
    answered: false, deleted: false, thread_id: 0,
  };
}

export function message(folderName: string, uid: string, extra: Partial<UiMessage> = {}): UiMessage {
  return {
    ...summary(folderName, uid), cc: '', reply_to: '', body: `body ${uid}`, has_html: false, html_bytes: 0, attachments: [],
    remote_content: { decision: 'block', reason: 'default' }, ...extra,
  };
}

export function document(token: string, extra: Partial<UiDocument> = {}): UiDocument {
  return {
    token, url: `${BRAND.uriScheme}://localhost/doc/${token}`, has_html: true, truncated: false, remote_refs: 0,
    cid_resolved: 0, cid_missing: 0, dropped_refs: 0, allow_remote: false, links: 0, ...extra,
  };
}

export const noHtml: UiDocument = {
  token: null, url: null, has_html: false, truncated: false, remote_refs: 0, cid_resolved: 0, cid_missing: 0,
  dropped_refs: 0, allow_remote: false, links: 0,
};

/** 每个请求都可挂起，测试自己决定何时、以何顺序完成。 */
export class FakeBridge implements MailBridge {
  settings=new FakeSettings();
  compose=new FakeCompose();
  mailbox=new FakeMailbox();
  get translation() {
    return this.settings.translation;
  }
  available = true;
  snapshotHandler: ((snapshot: UiSnapshot) => void) | null = null;
  intentHandler: ((intent: OpenIntent) => void) | null = null;
  folderRequests: Array<{ account: string; d: ReturnType<typeof deferred<UiFolder[]>> }> = [];
  pageRequests: Array<{ folder: FolderIdentity; offset: number; d: ReturnType<typeof deferred<UiPage>> }> = [];
  detailRequests: Array<{ identity: MessageIdentity; d: ReturnType<typeof deferred<UiMessage>> }> = [];
  refreshes = 0;
  prepareRequests: Array<{ identity: MessageIdentity; allowRemote: boolean; d: ReturnType<typeof deferred<UiDocument>> }> = [];
  released: string[] = [];
  linkHandler: ((link: UiLink) => void) | null = null;
  opened: Array<{ token: string; index: number }> = [];
  saveRequests: Array<{ identity: MessageIdentity; partIndex: number; d: ReturnType<typeof deferred<string | null>> }> = [];
  policy: UiReadingPolicy = { remote_content: 'block', trusted_senders: [], persisted: true };
  policyPatches: UiReadingPolicyPatch[] = [];
  /** ADR-0048：缺省不提供，与没有语言偏好通道的壳一致；需要的用例挂一个 `FakeLocale`。 */
  locale?: LocaleBridge;
  /** P0-PR2：可选主动领取导航意图，供冷启动排空测试挂接。 */
  claimIntent?: () => Promise<OpenIntent | null>;
  /** Phase 2b：可选单次只读启动快照钩子，缺省走旧 `snapshot()` 路径兼容全部既有单测。 */
  bootstrap?: MailBridge['bootstrap'];
  /** P1-PR4：可选 macOS Quick Look 附件预览钩子。 */
  previewAttachment?: (identity: MessageIdentity, partIndex: number) => Promise<'opened' | 'closed'>;
  closeAttachmentPreview?: () => Promise<void>;
  /** 可选外部链接打开钩子。 */
  openedExternalUrls: string[] = [];
  openExternalUrl = async (url: string) => {
    this.openedExternalUrls.push(url);
  };
  /** v0.6 P3：退订、静音与收件箱规则模拟状态。 */
  unsubscribeCalls: Array<{ identity: MessageIdentity; opts?: { recordManual?: boolean } }> = [];
  unsubscribeHook:
    | ((identity: MessageIdentity, opts?: { recordManual?: boolean }) => Promise<UiUnsubscribeResult>)
    | null = null;
  muteCalls: Array<{ identity: MessageIdentity; muted: boolean; opts?: { archiveExisting?: boolean } }> = [];
  muteHook:
    | ((identity: MessageIdentity, muted: boolean, opts?: { archiveExisting?: boolean }) => Promise<UiSetThreadMutedResult>)
    | null = null;
  inboxRulesSnapshot: UiInboxRulesSnapshot = { revision: 1, rules: [], persisted: true };
  setInboxRulesCalls: Array<{ rules: UiInboxRule[]; expectedRevision?: number }> = [];
  setInboxRulesHook:
    | ((rules: UiInboxRule[], expectedRevision?: number) => Promise<UiInboxRulesSnapshot>)
    | null = null;
  backfillPreviews: UiInboxRule[] = [];
  backfillPreviewHook: ((rule: UiInboxRule) => Promise<UiBackfillPreview>) | null = null;
  backfillApplies: UiInboxRule[] = [];
  backfillApplyHook: ((rule: UiInboxRule) => Promise<UiBackfillResult>) | null = null;

  async snapshot() {
    return online;
  }
  async subscribe(handler: (snapshot: UiSnapshot) => void) {
    this.snapshotHandler = handler;
    return () => {
      this.snapshotHandler = null;
    };
  }
  async onIntent(handler: (intent: OpenIntent) => void) {
    this.intentHandler = handler;
    return () => {
      this.intentHandler = null;
    };
  }
  folders(account: string) {
    const d = deferred<UiFolder[]>();
    this.folderRequests.push({ account, d });
    return d.promise;
  }
  messages(folder: FolderIdentity, offset: number) {
    const d = deferred<UiPage>();
    this.pageRequests.push({ folder, offset, d });
    return d.promise;
  }
  message(identity: MessageIdentity) {
    const d = deferred<UiMessage>();
    this.detailRequests.push({ identity, d });
    return d.promise;
  }
  async refresh() {
    this.refreshes++;
  }
  async frontendInfo(): Promise<UiFrontendInfo> {
    return { id: BRAND.bundledFrontendId, name: `${BRAND.productName} UI`, version: '0.1.0', lifecycle: 'independent', capabilities: ['inbox'], permissions: ['mailbox_write'], is_default: false, default_frontend: 'builtin-egui' };
  }
  prepareHtml(identity: MessageIdentity, allowRemote: boolean) {
    const d = deferred<UiDocument>();
    this.prepareRequests.push({ identity, allowRemote, d });
    return d.promise;
  }
  async releaseHtml(token: string) {
    this.released.push(token);
    return true;
  }
  async onLink(handler: (link: UiLink) => void) {
    this.linkHandler = handler;
    return () => {
      this.linkHandler = null;
    };
  }
  async openLink(token: string, index: number) {
    this.opened.push({ token, index });
  }
  saveAttachment(identity: MessageIdentity, partIndex: number) {
    const d = deferred<string | null>();
    this.saveRequests.push({ identity, partIndex, d });
    return d.promise;
  }
  async readingPolicy() {
    return this.policy;
  }
  async setReadingPolicy(patch: UiReadingPolicyPatch) {
    this.policyPatches.push(patch);
    const trusted = this.policy.trusted_senders
      .filter((entry) => !(patch.untrust ?? []).includes(entry.value))
      .concat((patch.trust ?? []).map((value) => ({ value: value.toLowerCase(), kind: value.includes('@') ? 'address' : 'domain', added_at: 1 })));
    this.policy = { ...this.policy, remote_content: patch.remote_content ?? this.policy.remote_content, trusted_senders: trusted };
    return this.policy;
  }
  async unsubscribeMessage(
    identity: MessageIdentity,
    opts?: { recordManual?: boolean },
  ): Promise<UiUnsubscribeResult> {
    this.unsubscribeCalls.push({ identity: { ...identity }, opts });
    if (this.unsubscribeHook) return this.unsubscribeHook(identity, opts);
    return {
      ok: true,
      mode: opts?.recordManual ? 'manual' : 'one_click',
      unsubscribed_at: 1_760_000_000,
      target_host: 'lists.example.com',
    };
  }
  async setThreadMuted(
    identity: MessageIdentity,
    muted: boolean,
    opts?: { archiveExisting?: boolean },
  ): Promise<UiSetThreadMutedResult> {
    this.muteCalls.push({ identity: { ...identity }, muted, opts });
    if (this.muteHook) return this.muteHook(identity, muted, opts);
    return {
      ok: true,
      muted,
      thread_id: 1,
      muted_ref_count: muted ? 1 : 0,
      changed: true,
      archived: muted && opts?.archiveExisting !== false ? 1 : 0,
      archive_unavailable: false,
    };
  }
  async getInboxRules(): Promise<UiInboxRulesSnapshot> {
    return structuredClone(this.inboxRulesSnapshot);
  }
  async setInboxRules(
    rules: UiInboxRule[],
    expectedRevision?: number,
  ): Promise<UiInboxRulesSnapshot> {
    this.setInboxRulesCalls.push({ rules: structuredClone(rules), expectedRevision });
    if (this.setInboxRulesHook) return this.setInboxRulesHook(rules, expectedRevision);
    if (expectedRevision !== undefined && expectedRevision !== this.inboxRulesSnapshot.revision) {
      throw new BridgeError({
        code: 'conflict',
        reason: 'rules_conflict',
        message: '收件箱规则已在别处更新，请刷新后重试。',
      });
    }
    this.inboxRulesSnapshot = {
      revision: this.inboxRulesSnapshot.revision + 1,
      rules: structuredClone(rules),
      persisted: this.inboxRulesSnapshot.persisted,
    };
    return structuredClone(this.inboxRulesSnapshot);
  }
  async previewInboxRuleBackfill(rule: UiInboxRule): Promise<UiBackfillPreview> {
    this.backfillPreviews.push(structuredClone(rule));
    if (this.backfillPreviewHook) return this.backfillPreviewHook(rule);
    return { matched: 0, cap: 500, truncated: false };
  }
  async applyInboxRuleBackfill(rule: UiInboxRule): Promise<UiBackfillResult> {
    this.backfillApplies.push(structuredClone(rule));
    if (this.backfillApplyHook) return this.backfillApplyHook(rule);
    return {
      matched: 0,
      queued: 0,
      unchanged: 0,
      remaining: 0,
      truncated: false,
      archive_unavailable: false,
    };
  }
}

/** 语言偏好通道的假实现：记录写入，按 daemon 的规则回应答，并可手动推送 `maild://locale`。 */
export class FakeLocale implements LocaleBridge {
  effective: string[] | null = null;
  preferenceValue: UiLocalePreference = { mode: 'system', languages: [], effective: ['zh-Hans-CN'], persisted: true };
  updates: UiLocaleUpdate[] = [];
  preferenceError: BridgeError | null = null;
  handlers = new Set<(locale: UiLocale) => void>();

  async current() {
    return { effective: this.effective };
  }
  async subscribe(handler: (locale: UiLocale) => void) {
    this.handlers.add(handler);
    return () => {
      this.handlers.delete(handler);
    };
  }
  async preference() {
    if (this.preferenceError) throw this.preferenceError;
    return this.preferenceValue;
  }
  async setPreference(update: UiLocaleUpdate) {
    this.updates.push(update);
    const effective = update.mode === 'system' ? ['zh-Hans-CN'] : update.languages;
    this.preferenceValue = { mode: update.mode, languages: update.mode === 'system' ? [] : update.languages, effective, persisted: true };
    return this.preferenceValue;
  }
  push(effective: string[] | null) {
    this.effective = effective;
    for (const handler of this.handlers) handler({ effective });
  }
}

export const offlineError = () => new BridgeError({ code: 'offline', message: '后台连接不可用，正在自动重试。' });
export const flush = () => new Promise((resolve) => setTimeout(resolve, 0));
