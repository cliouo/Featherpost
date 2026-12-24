import { m } from '@featherpost/i18n/messages';
import { invoke, isTauri } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';

import { BridgeError, errorCode } from './errors';
import { followDaemonLocale, startupLocale } from './locale';
import {
  TRANSLATION_PROGRESS_EVENT,
  TRANSLATION_PROVIDERS_EVENT,
  type TranslationBridge,
  type TranslationCacheClearReport,
  type TranslationCacheStats,
  type TranslationPreferenceView,
  type TranslationProbeResult,
  type UiHtmlTranslationResult,
  type UiLanguageDetection,
  type UiPlainTranslationResult,
  type UiTranslationProgress,
  type UiTranslationProvidersResponse,
} from './translation';
import type {
  LocaleBridge,
  MailBridge,
  OpenIntent,
  ProxyBridge,
  ProxyConfigResult,
  ProxyPreferenceEvent,
  TestProxyResult,
  UiBackfillPreview,
  UiBackfillResult,
  UiBootstrapSnapshot,
  UiContactSuggestion,
  UiError,
  UiInboxRule,
  UiInboxRulesSnapshot,
  UiLink,
  UiLocale,
  UiLocalePreference,
  UiMailboxInvalidation,
  UiSetThreadMutedResult,
  UiSnapshot,
  UiUnsubscribeResult,
} from './types';
import { isUiError } from './types';
import { BRAND } from '../brand';

const STATE_EVENT = 'maild://state';
export const INTENT_AVAILABLE_EVENT = 'maild://intent-available';
const LINK_EVENT = 'maild://link';
const LOCALE_EVENT = 'maild://locale';
const PROXY_EVENT = 'maild://proxy';
const MAILBOX_CHANGED_EVENT = 'maild://mailbox-changed';
export const MAX_INTENTS_PER_DRAIN = 16;

let claimIntentTail: Promise<unknown> = Promise.resolve();

function claimIntentSerialized(): Promise<OpenIntent | null> {
  const run = () => call<OpenIntent | null>('ui_claim_intent');
  const next = claimIntentTail.then(run, run);
  claimIntentTail = next.catch(() => {});
  return next;
}

/**
 * 串行化且有界地排空后端一次性导航意图队列：
 * - 单轮最多领取 `maxPerDrain`（默认 16）条，遇到 `null` 或错误即停；
 * - 排空进行中再次收到唤醒信号时，只记录重跑标记而不并发重入，确保 FIFO 顺序与零丢唤醒。
 */
export function createIntentDrainer(
  claim: () => Promise<OpenIntent | null>,
  deliver: (intent: OpenIntent) => void,
  isActive: () => boolean = () => true,
  maxPerDrain = MAX_INTENTS_PER_DRAIN,
): () => Promise<void> {
  let inFlight: Promise<void> | null = null;
  let rerun = false;

  const run = async () => {
    try {
      let delivered = 0;
      do {
        rerun = false;
        while (delivered < maxPerDrain) {
          if (!isActive()) return;
          let intent: OpenIntent | null;
          try {
            intent = await claim();
          } catch {
            return;
          }
          if (!isActive()) return;
          if (!intent) break;
          delivered++;
          deliver(intent);
        }
      } while (rerun && delivered < maxPerDrain && isActive());
    } finally {
      inFlight = null;
    }
  };

  return () => {
    if (!isActive()) return Promise.resolve();
    if (inFlight) {
      rerun = true;
      return inFlight;
    }
    inFlight = run();
    return inFlight;
  };
}

// 每次调用时成文，跟随当前界面语言。
const notInTauri = (): UiError => ({
  code: 'offline',
  message: m.common_bridge_error_not_in_tauri({ product: BRAND.productName }),
});

async function call<T>(command: string, args?: Record<string, unknown>): Promise<T> {
  if (!isTauri()) throw new BridgeError(notInTauri());
  try {
    return await invoke<T>(command, args);
  } catch (error) {
    // Rust 侧已把原因投影成四类固定文案；其他形状（IPC 本身失败）一律当离线。
    throw new BridgeError(isUiError(error) ? error : { code: 'failed', message: m.common_bridge_error_failed() });
  }
}

/** 服务商帮助页等固定 https 链接；邮件正文里的链接仍只走 ui_open_link 令牌通道。 */
function openExternalUrl(url: string): Promise<void> {
  if (!/^https:\/\/[^\s]+$/.test(url)) return Promise.reject(new BridgeError({ code: 'invalid', message: m.common_bridge_error_invalid_link() }));
  return call('ui_open_external_url', { url });
}

// ADR-0048：语言偏好由 daemon 拥有，壳转发；协商与切换在 @featherpost/i18n。
const tauriLocale: LocaleBridge = {
  current: () => call<UiLocale>('ui_locale'),
  subscribe: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<UiLocale>(LOCALE_EVENT, (event) => handler(event.payload));
  },
  preference: () => call<UiLocalePreference>('ui_locale_preference'),
  setPreference: (update) => call<UiLocalePreference>('ui_set_locale_preference', { update }),
};

const tauriProxy: ProxyBridge = {
  config: () => call<ProxyConfigResult>('ui_proxy_config'),
  setConfig: (update) => call<ProxyConfigResult>('ui_set_proxy_config', { update }),
  test: (request) => call<TestProxyResult>('ui_test_proxy', { request }),
  subscribe: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<ProxyPreferenceEvent>(PROXY_EVENT, (event) => handler(event.payload));
  },
};

const tauriTranslation: TranslationBridge = {
  getTranslationPreferences: () =>
    call<TranslationPreferenceView>('ui_translation_get_preference'),
  saveTranslationPreferences: (update) =>
    call<TranslationPreferenceView>('ui_translation_save_preference', { update }),
  listTranslationProviders: () =>
    call<UiTranslationProvidersResponse>('ui_translation_list_providers'),
  testTranslationProvider: (request) =>
    call<TranslationProbeResult>('ui_translation_test_provider', { request }),
  detectEmailLanguage: (request) =>
    call<UiLanguageDetection>('ui_translation_detect_language', { request }),
  translateHtmlDocument: (request) =>
    call<UiHtmlTranslationResult>('ui_translation_translate_html', { request }),
  translatePlainTextMessage: (request) =>
    call<UiPlainTranslationResult>('ui_translation_translate_plain', { request }),
  cancelTranslation: (jobId) =>
    call<boolean>('ui_translation_cancel', { job_id: jobId }),
  getTranslationCacheStats: () =>
    call<TranslationCacheStats>('ui_translation_cache_stats'),
  clearTranslationCache: () =>
    call<TranslationCacheClearReport>('ui_translation_clear_cache'),
  onProvidersChanged: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<UiTranslationProvidersResponse>(TRANSLATION_PROVIDERS_EVENT, (event) =>
      handler(event.payload),
    );
  },
  onProgress: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<UiTranslationProgress>(TRANSLATION_PROGRESS_EVENT, (event) =>
      handler(event.payload),
    );
  },
};

export const tauriBridge: MailBridge = {
  settings: {
    profiles:()=>call('ui_settings_profiles'),
    oauthStart:request=>call('ui_oauth_start',{request}),
    oauthStatus:flowId=>call('ui_oauth_status',{flow_id:flowId}),
    oauthCancel:flowId=>call('ui_oauth_cancel',{flow_id:flowId}),
    probe:request=>call('ui_settings_probe',{request}),
    saveAccount:request=>call('ui_settings_save_account',{request}),accountAction:request=>call('ui_settings_account_action',{request}),
    rules:()=>call('ui_settings_rules'),saveRules:patch=>call('ui_settings_rules',{patch}),
    notification:(request=false)=>call('ui_settings_notification',{request}),
    addresses:(account,offset)=>call('ui_settings_addresses',{account,offset}),addressAction:request=>call('ui_settings_address_action',{request}),
    packages:()=>call('ui_settings_packages'),packageAction:request=>call('ui_settings_package_action',{request}),
    pickPackage:kind=>call('ui_settings_pick_package',{kind}),cancelPackage:token=>call('ui_settings_cancel_package',{token}),
    installPackage:token=>call('ui_settings_install',{token}),rollbackPreview:(kind,id)=>call('ui_settings_rollback_preview',{kind,id}),
    rollback:preview=>call('ui_settings_rollback',{preview}),
    proxyConfig: () => tauriProxy.config(),
    setProxyConfig: (update) => tauriProxy.setConfig(update),
    testProxy: (request) => tauriProxy.test(request),
    onProxyChanged: (handler) => tauriProxy.subscribe(handler),
    // 后端发现未注册或失败时返回 null，界面按 imap.<domain> / smtp.<domain> 预填。
    discoverProvider:async address=>{ try { return await call('ui_settings_discover_provider',{address}); } catch { return null; } },
    openExternalUrl:url=>openExternalUrl(url),
    openRecovery:()=>call('ui_open_native_recovery'),
    translation: tauriTranslation,
  },
  mailbox: {
    supportsMultiAccountQuery: true,
    profiles:()=>call('ui_mailbox_profiles'), query:(query,offset)=>call('ui_mailbox_query',{query,offset}),
    onInvalidated: async (handler) => {
      if (!isTauri()) return () => {};
      return listen<UiMailboxInvalidation>(MAILBOX_CHANGED_EVENT, (event) => handler(event.payload));
    },
    thread:(identity,offset)=>call('ui_mailbox_thread',{...identity,offset}),locate:identity=>call('ui_mailbox_locate',{...identity}),
    index:()=>call('ui_mailbox_index'),write:request=>call('ui_mailbox_write',{request}),
    activity:(account,before)=>call('ui_mailbox_activity',{account:account??null,before_id:before??null}),
    resolve:(id,resolution)=>call('ui_mailbox_resolve',{id,resolution}),
    // —— T4 新增，可选能力：后台未注册命令时的降级见各自注释 ——
    syncNow:async(account)=>{
      try { await call<void>('ui_sync_mailbox',{account:account??null}); }
      catch (error) {
        // 未注册命令、旧后台都投影成 failed：静默降级，调用方随后照常刷新列表。
        // 离线与无授权如实上抛。
        const code = errorCode(error);
        if (code === 'offline' || code === 'denied') throw error;
      }
    },
    syncScope:(account,folder)=>call('ui_sync_mailbox_scope',{account,folder:folder??null}),
    syncStatus:(account,syncId)=>call('ui_mailbox_sync_status',{account,sync_id:syncId}),
    serverSearch:(account,folder,query,options)=>call('ui_server_search',{account,folder,query,since:options?.since??null,until:options?.until??null}),
    fetchServerMessage:(account,folder,uid)=>call('ui_fetch_server_message',{account,folder,uid}),
  },
  compose: {
    senders:()=>call('ui_senders'), drafts:(offset=0)=>call('ui_drafts',{offset}), draft:id=>call('ui_draft',{id}),
    create:(account,patch)=>call('ui_new_draft',{account,patch}), save:(id,version,patch)=>call('ui_save_draft',{id,version,patch}),
    reply:(identity,mode,locale)=>call('ui_reply_draft',{...identity,mode,locale:locale??null}), send:(id,version)=>call('ui_send_draft',{id,version}),
    resolve:(id,version)=>call('ui_resolve_send',{id,version}), discard:(id,version)=>call('ui_discard_draft',{id,version}),
    pick:()=>call('ui_pick_files'), upload:(draftId,token)=>call('ui_upload_file',{draft_id:draftId,token}),
    release:token=>call('ui_release_file',{token}), finish:(id,version)=>call('ui_finish_upload',{id,version}), cancel:id=>call('ui_cancel_upload',{id}),
    onProgress:async fn=>isTauri()?listen('maild://file-progress',e=>fn(e.payload as import('../compose/types').Progress)):()=>{},
    onPicked:async fn=>isTauri()?listen('maild://files-picked',e=>fn(e.payload as import('../compose/types').PickResult[])):()=>{},
    onClose:async fn=>isTauri()?listen('maild://close-request',()=>fn()):()=>{}, close:()=>call('ui_finish_close'), cancelClose:()=>call('ui_cancel_close'), ready:()=>call('ui_compose_ready'),
  },
  available: isTauri(),
  snapshot: () => call<UiSnapshot>('ui_snapshot'),
  bootstrap: () => call<UiBootstrapSnapshot>('ui_bootstrap'),
  subscribe: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<UiSnapshot>(STATE_EVENT, (event) => handler(event.payload));
  },
  claimIntent: () => claimIntentSerialized(),
  onIntent: async (handler) => {
    if (!isTauri()) return () => {};
    let active = true;
    const drain = createIntentDrainer(
      () => claimIntentSerialized(),
      (intent) => handler(intent),
      () => active,
    );
    const unlisten = await listen<void>(INTENT_AVAILABLE_EVENT, () => {
      void drain();
    });
    return () => {
      active = false;
      unlisten();
    };
  },
  folders: (account) => call('ui_list_folders', { account }),
  messages: ({ account, folder }, offset, limit) => call('ui_list_messages', { account, folder, offset, limit }),
  message: ({ account, folder, uid }) => call('ui_get_message', { account, folder, uid }),
  searchContacts: (account, query, limit) =>
    call<UiContactSuggestion[]>('ui_search_contacts', {
      account,
      query: query ?? null,
      limit: limit ?? null,
    }),
  refresh: () => call('ui_refresh'),
  frontendInfo: () => call('ui_frontend_info'),
  prepareHtml: ({ account, folder, uid }, allowRemote) =>
    call('ui_prepare_html', { account, folder, uid, allow_remote: allowRemote }),
  releaseHtml: (token) => call('ui_release_html', { token }),
  onLink: async (handler) => {
    if (!isTauri()) return () => {};
    return listen<UiLink>(LINK_EVENT, (event) => handler(event.payload));
  },
  openLink: (token, index) => call('ui_open_link', { token, index }),
  saveAttachment: ({ account, folder, uid }, partIndex) =>
    call('ui_save_attachment', { account, folder, uid, part_index: partIndex }),
  previewAttachment: ({ account, folder, uid }, partIndex) =>
    call<'opened' | 'closed'>('ui_preview_attachment', { account, folder, uid, part_index: partIndex }),
  closeAttachmentPreview: () => call<void>('ui_close_attachment_preview'),
  readingPolicy: () => call('ui_reading_policy'),
  setReadingPolicy: (patch) => call('ui_set_reading_policy', { patch }),
  openExternalUrl,
  locale: tauriLocale,
  proxy: tauriProxy,
  translation: tauriTranslation,
  unsubscribeMessage: ({ account, folder, uid }, opts) =>
    call<UiUnsubscribeResult>('ui_unsubscribe_message', {
      request: {
        account,
        folder,
        uid,
        record_manual: Boolean(opts?.recordManual),
      },
    }),
  setThreadMuted: ({ account, folder, uid }, muted, opts) =>
    call<UiSetThreadMutedResult>('ui_set_thread_muted', {
      request: {
        account,
        folder,
        uid,
        muted,
        ...(opts?.archiveExisting !== undefined
          ? { archive_existing: opts.archiveExisting }
          : {}),
      },
    }),
  getInboxRules: () => call<UiInboxRulesSnapshot>('ui_get_inbox_rules'),
  setInboxRules: (rules: UiInboxRule[], expectedRevision?: number) =>
    call<UiInboxRulesSnapshot>('ui_set_inbox_rules', {
      request: {
        rules,
        ...(expectedRevision !== undefined
          ? { expected_revision: expectedRevision }
          : {}),
      },
    }),
  previewInboxRuleBackfill: (rule: UiInboxRule) =>
    call<UiBackfillPreview>('ui_preview_inbox_rule_backfill', {
      request: { rule },
    }),
  applyInboxRuleBackfill: (rule: UiInboxRule) =>
    call<UiBackfillResult>('ui_apply_inbox_rule_backfill', {
      request: { rule },
    }),
};

// 默认前端与 Studio 都从这里取桥：导入即开始跟随 daemon 的语言偏好（启动值 + `maild://locale`）。
const daemonLocale = isTauri() ? followDaemonLocale(tauriLocale) : null;

/** 两个前端的 `main.tsx` 在首帧前等它：启动语言就绪或短暂超时后再渲染（ADR-0048 决策 8）。 */
export function startupLocaleReady(): Promise<void> {
  return startupLocale(daemonLocale);
}

export { BridgeError, errorCode } from './errors';
