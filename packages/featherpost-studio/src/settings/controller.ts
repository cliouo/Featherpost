import { m } from "@featherpost/i18n/messages";
import { BridgeError } from "../bridge/errors";
import { accountLabel } from "./accountLabel";

import type {
  TranslationCacheStats,
  TranslationPreferenceView,
  TranslationProbeResult,
  UiTranslationProviderEntry,
  UiTranslationProvidersResponse,
  UiSnapshot,
} from "../bridge/types";
import { Store } from "../host/store";
import {
  BUILTIN_OPENAI_PROVIDER_ID,
  applyOpenAiPreset,
  buildOpenAiUpdate,
  buildTranslationUpdate,
  draftFromTranslationPreference,
  resolveProbeTargetLang,
  serializeTranslationDraft,
  validateLanguageTag,
  validateOpenAiDraft,
  validateTranslationDraft,
  type OpenAiPresetId,
  type TranslationDraft,
} from "./translation";
import type {
  AccountDraft,
  AccountEdit,
  AccountProfile,
  Address,
  AddressPage,
  DiscoveredServers,
  Endpoint,
  NotificationStatus,
  OAuthStartRequest,
  OAuthStatusResult,
  PackageChoice,
  PackageKind,
  PackagePreview,
  Packages,
  Probe,
  ProxyConfigResult,
  ProxyPreferenceEvent,
  Rules,
  SettingsBridge,
  SystemProxySnapshot,
  TestProxyResult,
} from "./types";
import {
  buildProxyUpdate,
  buildTestProxyRequest,
  defaultImapTarget,
  draftFromProxyConfig,
  parseProxyUrl,
  serializeProxyDraft,
  validateProxyDraft,
  validateTestTarget,
  type ProxyDraft,
} from "./proxy";
import {
  CREDENTIAL_LABEL,
  CUSTOM_PROVIDER,
  SERVER_STAGES,
  applyServers,
  cleanSecret,
  domainOf,
  guessServers,
  isOAuthPreset,
  isValidUuid,
  matchProvider,
  portForSecurity,
  providerById,
  serversFor,
  type ServerPreset,
} from "./providers";

export const SETTINGS_VIEW = "maild.settings.page";
export const failure = (e: unknown) =>
  e instanceof Error ? e.message : m.settings_error_generic();
const copy = <T>(v: T): T => structuredClone(v);
export const newDraft = (): AccountDraft => ({
  display_name: "",
  address: "",
  incoming: {
    kind: "imap",
    server: "",
    port: 993,
    security: "implicit",
    username: "",
    mailbox: "INBOX",
    idle: true,
    poll_secs: 60,
  },
  outgoing: {
    kind: "smtp",
    server: "",
    port: 587,
    security: "starttls",
    username: "",
    credential: "incoming",
  },
});
export type OAuthWizardPhase =
  | "idle"
  | "starting"
  | "pending"
  | "exchanging"
  | "authorized"
  | "failed"
  | "cancelled"
  | "expired";

export interface OAuthWizardState {
  phase: OAuthWizardPhase;
  provider: string;
  flowId: string | null;
  expiresAt: number | null;
  authorizedEmail: string | null;
  accountKind: string | null;
  emailResolvedNotice: "filled" | "updated" | "missing" | null;
  errorCode: string | null;
  errorMessage: string | null;
  clientIdOverride: string;
  clientIdError: string | null;
}

export const blankOAuthState = (provider = "microsoft"): OAuthWizardState => ({
  phase: "idle",
  provider,
  flowId: null,
  expiresAt: null,
  authorizedEmail: null,
  accountKind: null,
  emailResolvedNotice: null,
  errorCode: null,
  errorMessage: null,
  clientIdOverride: "",
  clientIdError: null,
});

/** 添加账户向导的界面状态；不参与「未保存」判断，也不含任何秘密。 */
export interface AccountWizard {
  /** 已选或已匹配的预设 id；`custom` 表示自定义 IMAP；null 表示尚未识别。 */
  provider: string | null;
  /** 用户亲手改过服务器 / 端口 / 加密方式：之后不再按地址自动覆盖。 */
  manual: boolean;
  /** 「服务器连接参数」面板是否展开。 */
  expanded: boolean;
  /** 用户亲手改过显示名称：之后不再跟随地址。 */
  nameTouched: boolean;
  secretNotice: string | null;
  discovering: boolean;
  discovered: string | null;
  oauth: OAuthWizardState;
}
export const blankWizard = (): AccountWizard => ({
  provider: null,
  manual: false,
  expanded: false,
  nameTouched: false,
  secretNotice: null,
  discovering: false,
  discovered: null,
  oauth: blankOAuthState(),
});

export function isOAuthProfile(
  profile: Pick<AccountProfile, "oauth" | "incoming"> | null | undefined,
): boolean {
  return Boolean(profile && (profile.oauth || profile.incoming.auth === "oauth2"));
}

export function isOAuthEdit(
  editor: AccountEdit | null | undefined,
  wizard?: AccountWizard | null,
  saved?: AccountProfile | null,
): boolean {
  if (!editor || editor.draft.incoming.kind !== "imap") return false;
  if (editor.draft.incoming.auth === "oauth2") return true;
  if (isOAuthProfile(saved)) return true;
  return !editor.id && isOAuthPreset(providerById(wizard?.provider));
}

function stripOAuthGrant(editor: AccountEdit): AccountEdit {
  if (!editor.oauth_grant_id) return editor;
  const next = { ...editor };
  delete next.oauth_grant_id;
  return next;
}

function stripOAuthAuth(draft: AccountDraft): AccountDraft {
  const incoming: Endpoint = { ...draft.incoming };
  delete incoming.auth;
  const outgoing: Endpoint | null = draft.outgoing ? { ...draft.outgoing } : null;
  if (outgoing) delete outgoing.auth;
  return { ...draft, incoming, outgoing };
}
const SERVER_KEYS: readonly (keyof Endpoint)[] = ["server", "port", "security"];
export interface AddressForm {
  account: string;
  address: string;
  label: string;
  kind: "alias" | "disposable";
  days: string;
}
export interface SettingsState {
  section: string;
  online: boolean;
  loading: boolean;
  busy: boolean;
  closeLocked: boolean;
  error: string | null;
  notice: string | null;
  profiles: AccountProfile[] | null;
  packages: Packages | null;
  editor: AccountEdit | null;
  editorBaseline: string;
  probe: Probe | null;
  wizard: AccountWizard;
  rules: Rules | null;
  rulesBaseline: string;
  /** 最近一次读取 / 保存规则的持久化回执；null = 后台未说明。 */
  rulesPersisted: boolean | null;
  notification: NotificationStatus | null;
  addressAccount: string;
  addresses: AddressPage | null;
  addressOffset: number;
  addressForm: AddressForm | null;
  choice: PackageChoice | null;
  rollback: PackagePreview | null;
  proxyDraft: ProxyDraft | null;
  proxyBaseline: string;
  proxyHasPassword: boolean;
  proxySystem: SystemProxySnapshot | null;
  proxyPersisted: boolean | null;
  proxyUnsupported: boolean;
  proxyTestTarget: string;
  proxyTestResult: TestProxyResult | null;
  proxyTesting: boolean;
  proxyUrlNotice: string | null;
  translationPreference: TranslationPreferenceView | null;
  translationDraft: TranslationDraft | null;
  translationBaseline: string;
  translationProviders: UiTranslationProviderEntry[];
  translationExternalSupported: boolean;
  translationCatalogGeneration: number;
  translationProvidersLoaded: boolean;
  translationProvidersError: string | null;
  translationCacheStats: TranslationCacheStats | null;
  translationTestResult: TranslationProbeResult | null;
  translationTesting: boolean;
  translationAutoSwitchNotice: boolean;
  confirm: {
    title: string;
    body: string;
    label: string;
    danger: boolean;
  } | null;
}
export class SettingsController {
  readonly store = new Store<SettingsState>({
    section: "maild.settings.accounts",
    online: false,
    loading: false,
    busy: false,
    closeLocked: false,
    error: null,
    notice: null,
    profiles: null,
    packages: null,
    editor: null,
    editorBaseline: "",
    probe: null,
    wizard: blankWizard(),
    rules: null,
    rulesBaseline: "",
    rulesPersisted: null,
    notification: null,
    addressAccount: "",
    addresses: null,
    addressOffset: 0,
    addressForm: null,
    choice: null,
    rollback: null,
    proxyDraft: null,
    proxyBaseline: "",
    proxyHasPassword: false,
    proxySystem: null,
    proxyPersisted: null,
    proxyUnsupported: false,
    proxyTestTarget: "",
    proxyTestResult: null,
    proxyTesting: false,
    proxyUrlNotice: null,
    translationPreference: null,
    translationDraft: null,
    translationBaseline: "",
    translationProviders: [],
    translationExternalSupported: true,
    translationCatalogGeneration: 0,
    translationProvidersLoaded: false,
    translationProvidersError: null,
    translationCacheStats: null,
    translationTestResult: null,
    translationTesting: false,
    translationAutoSwitchNotice: false,
    confirm: null,
  });
  private epoch = -1;
  private generation = 0;
  private query = 0;
  private action = 0;
  private proxyEventGeneration = 0;
  private proxyTestSeq = 0;
  private stopProxy: (() => void) | null = null;
  private translationCatalogGen = 0;
  private translationCatalogSynced = false;
  private translationTestSeq = 0;
  private translationTestProviderId: string | null = null;
  private translationTestProviderGen = 0;
  private stopTranslationProviders: (() => void) | null = null;
  private oauthSeq = 0;
  private oauthPollTimer: ReturnType<typeof setTimeout> | null = null;
  /** OAuth2 状态轮询间隔（ms）；测试可调小以加速状态机验证。 */
  oauthPollIntervalMs = 1000;
  private disposed = false;
  private confirmation: (() => void) | null = null;
  private confirmationCancel: (() => void) | null = null;
  private confirmationIsClose = false;
  constructor(
    readonly bridge: SettingsBridge,
    private readonly changed: () => void = () => {},
  ) {
    if (bridge.onProxyChanged) {
      void bridge
        .onProxyChanged((event) => this.applyProxyEvent(event))
        .then((stop) => {
          if (this.disposed) stop();
          else this.stopProxy = stop;
        })
        .catch(() => {});
    }
    if (bridge.translation?.onProvidersChanged) {
      void bridge.translation
        .onProvidersChanged((event) =>
          this.applyTranslationProvidersEvent(event),
        )
        .then((stop) => {
          if (this.disposed) stop();
          else this.stopTranslationProviders = stop;
        })
        .catch(() => {});
    }
  }
  get proxyDirty() {
    const s = this.store.getSnapshot();
    return !!(
      s.proxyDraft &&
      serializeProxyDraft(s.proxyDraft) !== s.proxyBaseline
    );
  }
  get translationDirty() {
    const s = this.store.getSnapshot();
    return !!(
      s.translationDraft &&
      serializeTranslationDraft(s.translationDraft) !== s.translationBaseline
    );
  }
  get dirty() {
    const s = this.store.getSnapshot();
    return !!(
      (s.editor && JSON.stringify(s.editor) !== s.editorBaseline) ||
      (s.rules && JSON.stringify(s.rules) !== s.rulesBaseline) ||
      this.proxyDirty ||
      this.translationDirty ||
      s.addressForm ||
      s.choice ||
      s.rollback
    );
  }
  connection(snapshot: UiSnapshot) {
    const s = this.store.getSnapshot(),
      online = snapshot.phase === "online";
    if (this.epoch === snapshot.connection_epoch && s.online === online) return;
    const cameOnline = online && !s.online;
    this.epoch = snapshot.connection_epoch;
    this.generation++;
    this.query++;
    this.action++;
    this.proxyTestSeq++;
    this.translationTestSeq++;
    this.translationTestProviderId = null;
    this.translationCatalogGen = 0;
    this.translationCatalogSynced = false;
    this.stopOAuthFlow({ notifyDaemon: false, nextPhase: "idle", keepClientId: true });
    this.cancelConfirmation();
    this.store.patch({
      online,
      busy: false,
      loading: false,
      probe: null,
      choice: null,
      rollback: null,
      proxyTesting: false,
      proxyTestResult: null,
      proxyUrlNotice: null,
      translationTesting: false,
      translationTestResult: null,
      ...(s.editor ? { editor: stripOAuthGrant({ ...s.editor, secrets: {} }) } : {}),
      ...(s.proxyDraft && s.proxyDraft.password !== ""
        ? { proxyDraft: { ...s.proxyDraft, password: "" } }
        : {}),
      ...(s.translationDraft && s.translationDraft.openaiApiKey !== ""
        ? {
            translationDraft: {
              ...s.translationDraft,
              openaiApiKey: "",
            },
          }
        : {}),
      ...(s.busy
        ? {
            error: m.settings_error_connection_changed(),
          }
        : {}),
    });
    if (s.choice)
      void this.bridge.cancelPackage(s.choice.token).catch(() => {});
    if (cameOnline && s.section === "maild.settings.translation") {
      void this.refreshTranslationProviders();
    }
  }
  activate(section: string) {
    this.store.patch({ section, error: null, notice: null });
    void this.load();
  }
  /** 统一的「先获准离开，再执行一次」设置守卫入口，复用 requestLeave。 */
  runAfterLeave(next: () => void, onCancel: () => void = () => {}): boolean {
    let settled = false;
    const onceNext = () => {
      if (settled) return;
      settled = true;
      next();
    };
    const onceCancel = () => {
      if (settled) return;
      settled = true;
      onCancel();
    };
    if (this.requestLeave(onceNext, onceCancel)) {
      onceNext();
      return true;
    }
    return false;
  }
  /** 切换设置分区：选中当前已激活分区时为无副作用 no-op，否则先过离开守卫。 */
  selectSection(section: string): boolean {
    const s = this.store.getSnapshot();
    if (s.closeLocked) return false;
    if (s.section === section) return true;
    return this.runAfterLeave(() => this.activate(section));
  }
  async load() {
    const s = this.store.getSnapshot();
    if (s.busy || s.closeLocked) return;
    if (s.section === "maild.settings.translation") {
      await this.loadTranslation();
      return;
    }
    if (!s.online) return;
    const query = ++this.query,
      generation = this.generation,
      section = s.section;
    this.store.patch({ loading: true, error: null });
    try {
      if (section === "maild.settings.extensions") {
        const [packagesRes, profilesRes] = await Promise.allSettled([
          this.bridge.packages(),
          this.bridge.profiles(),
        ]);
        if (query !== this.query || generation !== this.generation) return;
        if (packagesRes.status === "rejected") throw packagesRes.reason;
        if (profilesRes.status === "fulfilled") {
          this.store.patch({
            packages: packagesRes.value,
            profiles: profilesRes.value,
          });
        } else {
          this.store.patch({
            packages: packagesRes.value,
            profiles: null,
            error: m.extensions_error_profiles_unavailable(),
          });
        }
      } else if (section === "maild.settings.accounts") {
        const [profiles, packages] = await Promise.all([
          this.bridge.profiles(),
          this.bridge.packages(),
        ]);
        if (query !== this.query || generation !== this.generation) return;
        this.store.patch({ profiles, packages });
      } else if (section === "maild.settings.addresses") {
        const speculativeAccount =
          s.addressAccount || s.profiles?.[0]?.id || "";
        const profilesPromise = this.bridge.profiles();
        const speculativeAddressesPromise = speculativeAccount
          ? this.bridge.addresses(speculativeAccount, 0).then(
              (value) => ({ ok: true as const, value }),
              (error: unknown) => ({ ok: false as const, error }),
            )
          : null;
        const profiles = await profilesPromise;
        if (query !== this.query || generation !== this.generation) return;
        this.store.patch({ profiles });
        const account = profiles.some((p) => p.id === s.addressAccount)
          ? s.addressAccount
          : (profiles[0]?.id ?? "");
        let addresses: AddressPage;
        if (!account) {
          addresses = { addresses: [], total: 0 };
        } else if (speculativeAddressesPromise && account === speculativeAccount) {
          const settled = await speculativeAddressesPromise;
          if (!settled.ok) throw settled.error;
          addresses = settled.value;
        } else {
          addresses = await this.bridge.addresses(account, 0);
        }
        if (query !== this.query || generation !== this.generation) return;
        const form = this.store.getSnapshot().addressForm;
        if (form && form.account !== account) {
          this.store.patch({
            error: m.settings_address_error_account_gone(),
          });
          return;
        }
        this.store.patch({
          addressAccount: account,
          addresses,
          addressOffset: 0,
        });
      } else if (section === "maild.settings.notifications") {
        const [rulesRes, notificationRes, profilesRes] =
          await Promise.allSettled([
            this.bridge.rules(),
            this.bridge.notification(),
            this.bridge.profiles(),
          ]);
        if (query !== this.query || generation !== this.generation) return;
        if (rulesRes.status === "rejected") throw rulesRes.reason;
        const r = rulesRes.value;
        if (!this.dirty)
          this.store.patch({
            rules: r.rules,
            rulesBaseline: JSON.stringify(r.rules),
            rulesPersisted: r.persisted,
          });
        if (notificationRes.status === "rejected") throw notificationRes.reason;
        this.store.patch({
          notification: notificationRes.value,
          // 「按账户静音」需要账户名单；读不到只影响这一块。
          ...(profilesRes.status === "fulfilled"
            ? { profiles: profilesRes.value }
            : {}),
        });
      } else if (section === "maild.settings.network") {
        const [configRes, profilesRes] = await Promise.allSettled([
          this.bridge.proxyConfig(),
          this.bridge.profiles(),
        ]);
        if (query !== this.query || generation !== this.generation) return;
        if (configRes.status === "rejected") {
          const e = configRes.reason;
          if (
            e instanceof BridgeError &&
            e.detail.reason === "proxy_unsupported"
          ) {
            this.store.patch({
              proxyUnsupported: true,
              proxyDraft: null,
              proxyBaseline: "",
              proxyTestResult: null,
              proxyUrlNotice: null,
              error: null,
            });
            return;
          }
          throw e;
        }
        this.applyProxySnapshot(configRes.value);
        if (profilesRes.status === "fulfilled") {
          this.store.patch({ profiles: profilesRes.value });
        }
      }
    } catch (e) {
      if (query === this.query && generation === this.generation)
        this.store.patch({ error: failure(e) });
    } finally {
      if (query === this.query && generation === this.generation)
        this.store.patch({ loading: false });
    }
  }
  beginAccount(p?: AccountProfile, providerId?: string) {
    if (
      this.store.getSnapshot().busy ||
      this.store.getSnapshot().closeLocked ||
      (p && !p.editable)
    )
      return;
    this.cancelOAuthIfActive();
    const preset = p ? null : providerById(providerId);
    const existingOAuth = isOAuthProfile(p);
    const existingProvider = p
      ? existingOAuth
        ? matchProvider(p.address)?.id === "outlook"
          ? "outlook"
          : "microsoft_365"
        : (matchProvider(p.address)?.id ?? null)
      : null;
    const editor: AccountEdit = p
      ? {
          id: p.id,
          revision: p.revision,
          draft: {
            display_name: p.display_name,
            address: p.address,
            incoming: {
              ...copy(p.incoming),
              ...(existingOAuth && p.incoming.kind === "imap"
                ? { auth: "oauth2" }
                : {}),
            },
            outgoing: p.outgoing
              ? {
                  ...copy(p.outgoing),
                  ...(existingOAuth && p.outgoing.kind === "smtp"
                    ? { auth: "oauth2", credential: "incoming" }
                    : {}),
                }
              : null,
          },
          secrets: {},
        }
      : {
          id: null,
          revision: null,
          draft: preset
            ? applyServers(newDraft(), serversFor(preset, null), {
                auth: preset.oauthProvider ? "oauth2" : null,
              })
            : newDraft(),
          secrets: {},
        };
    const wizard: AccountWizard = p
      ? {
          ...blankWizard(),
          provider: existingProvider,
          manual: true,
          expanded: !existingOAuth,
          nameTouched: true,
          oauth: blankOAuthState(p.oauth?.provider ?? "microsoft"),
        }
      : {
          ...blankWizard(),
          provider:
            preset?.id ??
            (providerId === CUSTOM_PROVIDER ? CUSTOM_PROVIDER : null),
          expanded: providerId === CUSTOM_PROVIDER,
          oauth: blankOAuthState(preset?.oauthProvider ?? "microsoft"),
        };
    this.store.patch({
      editor,
      editorBaseline: JSON.stringify(editor),
      probe: null,
      wizard,
      error: null,
      notice: null,
    });
  }
  /** 既有 OAuth2 账户一键重新授权：展开对应账户并直接发起绑定到 account_id + expected_revision 的授权。 */
  beginReauth(p: AccountProfile) {
    const s = this.store.getSnapshot();
    if (s.busy || s.closeLocked || !s.online || !p.editable || !isOAuthProfile(p))
      return;
    const start = () => {
      if (this.store.getSnapshot().editor?.id !== p.id) {
        this.beginAccount(p);
      }
      void this.startOAuth();
    };
    if (s.editor?.id === p.id) {
      start();
    } else {
      this.runAfterLeave(start);
    }
  }
  /** 关闭当前账户编辑器并清理进行中的 OAuth2 授权流程。 */
  closeEditor() {
    this.cancelOAuthIfActive();
    this.store.patch({
      editor: null,
      probe: null,
      wizard: blankWizard(),
      error: null,
    });
  }
  /** 从邮箱欢迎页 / 账户提醒进入：先过未保存设置守卫，再切到「账户」分区并打开添加向导。 */
  openSetup(providerId?: string): boolean {
    const s = this.store.getSnapshot();
    if (s.busy || s.closeLocked) return false;
    return this.runAfterLeave(() => {
      this.store.patch({
        section: "maild.settings.accounts",
        editor: null,
        error: null,
        notice: null,
      });
      this.beginAccount(undefined, providerId);
      void this.load();
    });
  }
  /** 账户异常的「修复」入口：已在账户分区时不打断编辑，跨分区切换前先过未保存守卫。 */
  openAccounts(): boolean {
    const s = this.store.getSnapshot();
    if (s.busy || s.closeLocked) return false;
    if (s.section === "maild.settings.accounts") {
      this.store.patch({ error: null });
      void this.load();
      return true;
    }
    return this.runAfterLeave(() => {
      this.store.patch({
        section: "maild.settings.accounts",
        error: null,
        notice: null,
      });
      void this.load();
    });
  }
  private setWizard(patch: Partial<AccountWizard>) {
    this.store.patch({
      wizard: { ...this.store.getSnapshot().wizard, ...patch },
    });
  }
  /** 当前识别到的服务商预设（自定义或未识别时为 null）。 */
  get preset() {
    return providerById(this.store.getSnapshot().wizard.provider);
  }
  /** 快捷胶囊：选定服务商并套用其服务器参数。 */
  chooseProvider(id: string) {
    const s = this.store.getSnapshot(),
      e = s.editor;
    if (!e || e.id || s.busy || e.draft.incoming.kind !== "imap") return;
    const preset = providerById(id);
    if (!preset && id !== CUSTOM_PROVIDER) return;
    const nextProviderId = preset?.id ?? CUSTOM_PROVIDER;
    if (s.wizard.provider !== nextProviderId) {
      this.cancelOAuthIfActive();
    }
    const domain = domainOf(e.draft.address);
    const servers = preset
      ? serversFor(
          preset,
          preset.domains.includes(domain ?? "") ? domain : null,
        )
      : null;
    const nextDraft = servers
      ? applyServers(e.draft, servers, {
          auth: preset?.oauthProvider ? "oauth2" : null,
        })
      : stripOAuthAuth(e.draft);
    const baseEditor =
      s.wizard.provider !== nextProviderId ? stripOAuthGrant(e) : e;
    this.editAccount({
      ...baseEditor,
      draft: nextDraft,
      secrets: preset?.oauthProvider ? {} : baseEditor.secrets,
    });
    this.setWizard({
      provider: nextProviderId,
      manual: false,
      expanded: !preset,
      discovered: null,
      ...(s.wizard.provider !== nextProviderId
        ? { oauth: blankOAuthState(preset?.oauthProvider ?? "microsoft") }
        : {}),
    });
  }
  setDisplayName(display_name: string) {
    const e = this.store.getSnapshot().editor;
    if (!e) return;
    this.editAccount({ ...e, draft: { ...e.draft, display_name } });
    this.setWizard({ nameTouched: true });
  }
  /** 输入邮箱地址：用户名跟随；未手改服务器时按 @domain 自动套用预设。 */
  setAddress(address: string) {
    const s = this.store.getSnapshot(),
      e = s.editor;
    if (!e) return;
    const imap = e.draft.incoming.kind === "imap";
    let draft = { ...e.draft, address };
    let wizard = s.wizard;
    let nextEditor = e;
    if (!e.id && imap) {
      draft = {
        ...draft,
        incoming: { ...draft.incoming, username: address },
        outgoing: draft.outgoing
          ? { ...draft.outgoing, username: address }
          : null,
      };
      if (!wizard.nameTouched) draft.display_name = address.trim();
      if (!wizard.manual) {
        const match = matchProvider(address);
        const preset = match ?? providerById(wizard.provider);
        if (match && match.id !== wizard.provider) {
          const prevOAuth = isOAuthPreset(providerById(wizard.provider));
          const nextOAuth = isOAuthPreset(match);
          if (prevOAuth !== nextOAuth) {
            this.cancelOAuthIfActive();
            nextEditor = stripOAuthGrant(nextEditor);
          }
          wizard = {
            ...wizard,
            provider: match.id,
            expanded: false,
            discovered: null,
            ...(prevOAuth !== nextOAuth
              ? { oauth: blankOAuthState(match.oauthProvider ?? "microsoft") }
              : {}),
          };
        }
        if (preset) {
          draft = applyServers(draft, serversFor(preset, domainOf(address)), {
            auth: preset.oauthProvider ? "oauth2" : null,
          });
        }
      }
      if (wizard.oauth.emailResolvedNotice === "missing" && address.trim()) {
        wizard = {
          ...wizard,
          oauth: { ...wizard.oauth, emailResolvedNotice: null },
        };
      }
    } else if (!e.id && !wizard.nameTouched)
      draft.display_name = address.trim();
    this.editAccount({
      ...nextEditor,
      draft,
      ...(draft.incoming.auth === "oauth2" ? { secrets: {} } : {}),
    });
    if (wizard !== s.wizard) this.store.patch({ wizard });
  }
  /**
   * 编辑收 / 发信参数。改服务器、端口或加密方式视为手工配置；
   * 切换 TLS ↔ STARTTLS 时，若端口仍是旧模式的标准端口则同步切换。
   */
  editEndpoint(side: "incoming" | "outgoing", patch: Partial<Endpoint>) {
    const e = this.store.getSnapshot().editor;
    const current = e?.draft[side];
    if (!e || !current) return;
    const next: Endpoint = { ...current, ...patch };
    if (
      patch.security !== undefined &&
      patch.security !== current.security &&
      patch.port === undefined &&
      (current.kind === "imap" || current.kind === "smtp")
    )
      next.port = portForSecurity(
        current.kind,
        current.port,
        current.security,
        patch.security,
      );
    this.editAccount({ ...e, draft: { ...e.draft, [side]: next } });
    if (SERVER_KEYS.some((key) => key in patch))
      this.setWizard({ manual: true });
  }
  /** 密码 / 授权码：对应用密码类服务商自动去掉分组空格并温和提示。 */
  setSecret(role: "incoming" | "outgoing", raw: string) {
    const e = this.store.getSnapshot().editor;
    if (!e) return;
    const preset = this.preset;
    const { value, changed } = cleanSecret(
      raw,
      preset?.stripSecretSpaces ?? false,
    );
    this.editAccount({ ...e, secrets: { ...e.secrets, [role]: value } });
    if (changed && preset)
      this.setWizard({
        secretNotice: m.settings_wizard_secret_spaces_removed({
          credential: CREDENTIAL_LABEL[preset.credential],
        }),
      });
  }
  toggleServers(open?: boolean) {
    const w = this.store.getSnapshot().wizard;
    this.setWizard({ expanded: open ?? !w.expanded });
  }
  /** 未知域名：优先后端发现，否则按 imap.<domain> / smtp.<domain> 预填并展开参数供核对。 */
  async discover() {
    const s = this.store.getSnapshot(),
      e = s.editor;
    if (
      !e ||
      s.busy ||
      s.wizard.discovering ||
      e.draft.incoming.kind !== "imap"
    )
      return;
    const address = e.draft.address.trim();
    const domain = domainOf(address);
    if (!domain) {
      this.store.patch({ error: m.settings_wizard_error_address_required() });
      return;
    }
    const known = matchProvider(address);
    if (known) {
      this.chooseProvider(known.id);
      return;
    }
    const generation = this.generation;
    this.setWizard({ discovering: true, discovered: null });
    let found: DiscoveredServers | null = null;
    if (this.bridge.discoverProvider && s.online)
      try {
        found = await this.bridge.discoverProvider(address);
      } catch {
        found = null;
      }
    const now = this.store.getSnapshot().editor;
    if (
      generation !== this.generation ||
      !now ||
      now.draft.address.trim() !== address
    ) {
      this.setWizard({ discovering: false });
      return;
    }
    const guess = guessServers(domain);
    const pick = (
      v: { server: string; port: number; security: string } | null | undefined,
      fallback: ServerPreset,
    ): ServerPreset =>
      v && v.server && Number.isInteger(v.port) && v.port > 0 && v.port <= 65535
        ? {
            server: v.server,
            port: v.port,
            security: v.security === "starttls" ? "starttls" : "implicit",
          }
        : fallback;
    const servers = found
      ? {
          incoming: pick(found.incoming, guess.incoming),
          outgoing: pick(found.outgoing, guess.outgoing),
        }
      : guess;
    this.editAccount({ ...now, draft: applyServers(now.draft, servers) });
    this.setWizard({
      provider: CUSTOM_PROVIDER,
      manual: true,
      expanded: true,
      discovering: false,
      discovered: found
        ? m.settings_wizard_discovered({
            server: servers.incoming.server,
            port: servers.incoming.port,
          })
        : m.settings_wizard_guessed({
            incoming: servers.incoming.server,
            outgoing: servers.outgoing.server,
          }),
    });
  }
  /** 打开服务商官方帮助页；宿主不支持时把链接复制给用户。 */
  async openHelp(url: string) {
    if (!/^https:\/\//.test(url)) return;
    try {
      if (!this.bridge.openExternalUrl) throw new Error("unsupported");
      await this.bridge.openExternalUrl(url);
    } catch {
      let copied = false;
      try {
        await globalThis.navigator?.clipboard?.writeText(url);
        copied = !!globalThis.navigator?.clipboard;
      } catch {
        copied = false;
      }
      this.store.patch({
        notice: copied
          ? m.settings_help_link_copied({ url })
          : m.settings_help_link_open_manually({ url }),
      });
    }
  }
  /** 提交前清理秘密，避免粘贴带出的空格让探测在「认证」阶段失败。 */
  private cleaned(e: AccountEdit): AccountEdit {
    const strip = this.preset?.stripSecretSpaces ?? false;
    const secrets: AccountEdit["secrets"] = {};
    if (e.secrets.incoming !== undefined)
      secrets.incoming = cleanSecret(e.secrets.incoming, strip).value;
    if (e.secrets.outgoing !== undefined)
      secrets.outgoing = cleanSecret(e.secrets.outgoing, strip).value;
    const next: AccountEdit = { ...e, secrets };
    if (!next.oauth_grant_id) delete next.oauth_grant_id;
    return next;
  }
  setOAuthClientIdOverride(value: string) {
    const s = this.store.getSnapshot();
    if (!s.editor || s.busy || s.closeLocked) return;
    const trimmed = value.trim();
    const clientIdError =
      trimmed !== "" && !isValidUuid(trimmed)
        ? m.settings_oauth_client_id_invalid()
        : null;
    this.setWizard({
      oauth: {
        ...s.wizard.oauth,
        clientIdOverride: value,
        clientIdError,
      },
    });
  }
  private clearOAuthPollTimer() {
    if (this.oauthPollTimer !== null) {
      clearTimeout(this.oauthPollTimer);
      this.oauthPollTimer = null;
    }
  }
  private stopOAuthFlow(options?: {
    notifyDaemon?: boolean;
    nextPhase?: OAuthWizardPhase;
    keepClientId?: boolean;
  }) {
    this.oauthSeq++;
    this.clearOAuthPollTimer();
    const s = this.store.getSnapshot();
    const flowId = s.wizard.oauth.flowId;
    if (options?.notifyDaemon !== false && flowId) {
      void this.bridge.oauthCancel?.(flowId).catch(() => {});
    }
    const base = blankOAuthState(s.wizard.oauth.provider);
    this.setWizard({
      oauth: {
        ...base,
        phase: options?.nextPhase ?? "idle",
        clientIdOverride: options?.keepClientId
          ? s.wizard.oauth.clientIdOverride
          : "",
        clientIdError: options?.keepClientId
          ? s.wizard.oauth.clientIdError
          : null,
      },
    });
  }
  cancelOAuth() {
    this.stopOAuthFlow({
      notifyDaemon: true,
      nextPhase: "cancelled",
      keepClientId: true,
    });
  }
  cancelOAuthIfActive() {
    const oauth = this.store.getSnapshot().wizard.oauth;
    if (
      oauth.flowId ||
      oauth.phase === "starting" ||
      oauth.phase === "pending" ||
      oauth.phase === "exchanging"
    ) {
      this.stopOAuthFlow({
        notifyDaemon: true,
        nextPhase: "idle",
        keepClientId: false,
      });
    } else {
      this.oauthSeq++;
      this.clearOAuthPollTimer();
    }
  }
  async startOAuth() {
    const s = this.store.getSnapshot();
    const e = s.editor;
    if (!e || !s.online || s.busy || s.closeLocked) return;
    const saved = s.profiles?.find((p) => p.id === e.id) ?? null;
    const preset = providerById(s.wizard.provider);
    const provider =
      saved?.oauth?.provider ?? preset?.oauthProvider ?? s.wizard.oauth.provider ?? "microsoft";
    const trimmedClientId = s.wizard.oauth.clientIdOverride.trim();
    if (trimmedClientId !== "" && !isValidUuid(trimmedClientId)) {
      this.setWizard({
        oauth: {
          ...s.wizard.oauth,
          clientIdError: m.settings_oauth_client_id_invalid(),
        },
      });
      return;
    }
    if (!this.bridge.oauthStart || !this.bridge.oauthStatus) {
      this.setWizard({
        oauth: {
          ...blankOAuthState(provider),
          phase: "failed",
          errorMessage: m.common_bridge_reason_oauth_unsupported(),
          clientIdOverride: s.wizard.oauth.clientIdOverride,
        },
      });
      return;
    }
    this.stopOAuthFlow({
      notifyDaemon: true,
      nextPhase: "starting",
      keepClientId: true,
    });
    const seq = ++this.oauthSeq;
    const generation = this.generation;
    const cleanedEditor = stripOAuthGrant({ ...e, secrets: {} });
    this.store.patch({
      editor: cleanedEditor,
      probe: null,
      error: null,
      notice: null,
      wizard: {
        ...this.store.getSnapshot().wizard,
        oauth: {
          ...blankOAuthState(provider),
          phase: "starting",
          clientIdOverride: s.wizard.oauth.clientIdOverride,
        },
      },
    });
    const request: OAuthStartRequest = {
      provider,
      ...(e.id ? { account_id: e.id, expected_revision: e.revision } : {}),
      ...(e.draft.address.trim() ? { email_hint: e.draft.address.trim() } : {}),
      ...(trimmedClientId ? { client_id_override: trimmedClientId } : {}),
    };
    try {
      const started = await this.bridge.oauthStart(request);
      if (this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
        void this.bridge.oauthCancel?.(started.flow_id).catch(() => {});
        return;
      }
      this.setWizard({
        oauth: {
          ...this.store.getSnapshot().wizard.oauth,
          phase: "pending",
          flowId: started.flow_id,
          expiresAt: started.expires_at,
          errorCode: null,
          errorMessage: null,
        },
      });
      this.scheduleOAuthPoll(seq, generation, started.flow_id);
    } catch (err) {
      if (this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
        return;
      }
      this.setWizard({
        oauth: {
          ...this.store.getSnapshot().wizard.oauth,
          phase: "failed",
          flowId: null,
          errorCode: null,
          errorMessage: failure(err),
        },
      });
    }
  }
  private scheduleOAuthPoll(seq: number, generation: number, flowId: string) {
    this.clearOAuthPollTimer();
    this.oauthPollTimer = setTimeout(() => {
      this.oauthPollTimer = null;
      void this.pollOAuthOnce(seq, generation, flowId);
    }, this.oauthPollIntervalMs);
  }
  private async pollOAuthOnce(seq: number, generation: number, flowId: string) {
    if (this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
      return;
    }
    if (!this.bridge.oauthStatus) return;
    try {
      const status = await this.bridge.oauthStatus(flowId);
      if (this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
        return;
      }
      if (status.status === "pending" || status.status === "exchanging") {
        this.setWizard({
          oauth: {
            ...this.store.getSnapshot().wizard.oauth,
            phase: status.status,
            flowId: status.flow_id,
            expiresAt: status.expires_at,
          },
        });
        this.scheduleOAuthPoll(seq, generation, flowId);
        return;
      }
      if (status.status === "cancelled") {
        this.setWizard({
          oauth: {
            ...this.store.getSnapshot().wizard.oauth,
            phase: "cancelled",
            flowId: null,
            errorCode: null,
            errorMessage: null,
          },
        });
        return;
      }
      if (status.status === "expired") {
        this.setWizard({
          oauth: {
            ...this.store.getSnapshot().wizard.oauth,
            phase: "expired",
            flowId: null,
            errorCode: null,
            errorMessage: null,
          },
        });
        return;
      }
      if (status.status === "failed") {
        this.setWizard({
          oauth: {
            ...this.store.getSnapshot().wizard.oauth,
            phase: "failed",
            flowId: null,
            errorCode: status.code,
            errorMessage: null,
          },
        });
        return;
      }
      await this.handleOAuthAuthorized(seq, generation, status);
    } catch (err) {
      if (this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
        return;
      }
      if (err instanceof BridgeError && err.detail.reason === "oauth_flow_not_found") {
        this.setWizard({
          oauth: {
            ...this.store.getSnapshot().wizard.oauth,
            phase: "expired",
            flowId: null,
            errorCode: null,
            errorMessage: null,
          },
        });
        return;
      }
      this.setWizard({
        oauth: {
          ...this.store.getSnapshot().wizard.oauth,
          phase: "failed",
          flowId: null,
          errorCode: null,
          errorMessage: failure(err),
        },
      });
    }
  }
  private async handleOAuthAuthorized(
    seq: number,
    generation: number,
    status: Extract<OAuthStatusResult, { status: "authorized" }>,
  ) {
    const s = this.store.getSnapshot();
    const e = s.editor;
    if (!e || this.disposed || seq !== this.oauthSeq || generation !== this.generation) {
      return;
    }
    const typedAddress = e.draft.address.trim();
    const resolvedEmail = status.email?.trim() || "";
    let nextDraft: AccountDraft = {
      ...e.draft,
      incoming: {
        ...e.draft.incoming,
        kind: "imap",
        auth: "oauth2",
        ...(!e.id && status.recommended_imap
          ? {
              server: status.recommended_imap.server,
              port: status.recommended_imap.port,
              security: status.recommended_imap.security,
            }
          : {}),
      },
      outgoing:
        e.draft.outgoing && e.draft.outgoing.kind === "smtp"
          ? {
              ...e.draft.outgoing,
              kind: "smtp",
              credential: "incoming",
              auth: "oauth2",
              ...(!e.id && status.recommended_smtp
                ? {
                    server: status.recommended_smtp.server,
                    port: status.recommended_smtp.port,
                    security: status.recommended_smtp.security,
                  }
                : {}),
            }
          : e.draft.outgoing,
    };
    let emailResolvedNotice: OAuthWizardState["emailResolvedNotice"] = null;
    if (!e.id) {
      if (resolvedEmail) {
        nextDraft = {
          ...nextDraft,
          address: resolvedEmail,
          display_name:
            !s.wizard.nameTouched || !nextDraft.display_name.trim()
              ? resolvedEmail
              : nextDraft.display_name,
          incoming: { ...nextDraft.incoming, username: resolvedEmail },
          outgoing: nextDraft.outgoing
            ? { ...nextDraft.outgoing, username: resolvedEmail }
            : null,
        };
        if (!typedAddress) {
          emailResolvedNotice = "filled";
        } else if (typedAddress.toLowerCase() !== resolvedEmail.toLowerCase()) {
          emailResolvedNotice = "updated";
        }
      } else if (!typedAddress) {
        emailResolvedNotice = "missing";
      }
    }
    const nextProvider =
      !e.id && !s.wizard.manual
        ? status.account_kind === "work_or_school"
          ? "microsoft_365"
          : status.account_kind === "personal"
            ? "outlook"
            : s.wizard.provider
        : s.wizard.provider;
    const nextEditor: AccountEdit = {
      ...e,
      draft: nextDraft,
      secrets: {},
      oauth_grant_id: status.oauth_grant_id,
    };
    this.store.patch({
      editor: nextEditor,
      probe: null,
      error: null,
      wizard: {
        ...s.wizard,
        provider: nextProvider,
        oauth: {
          ...s.wizard.oauth,
          phase: "authorized",
          provider: status.provider,
          flowId: null,
          expiresAt: status.expires_at,
          authorizedEmail: resolvedEmail || null,
          accountKind: status.account_kind,
          emailResolvedNotice,
          errorCode: null,
          errorMessage: null,
        },
      },
    });
    if (nextDraft.address.trim()) {
      await this.probe();
    }
  }
  editAccount(editor: AccountEdit) {
    const secrets: AccountEdit["secrets"] = {};
    if (
      editor.draft.incoming.kind === "imap" &&
      editor.draft.incoming.auth !== "oauth2" &&
      editor.secrets.incoming
    )
      secrets.incoming = editor.secrets.incoming;
    if (
      editor.draft.outgoing?.kind === "smtp" &&
      editor.draft.outgoing.auth !== "oauth2" &&
      editor.draft.outgoing.credential === "separate" &&
      editor.secrets.outgoing
    )
      secrets.outgoing = editor.secrets.outgoing;
    if (editor.draft.incoming.kind === "plugin") {
      this.cancelOAuthIfActive();
      editor = stripOAuthGrant(editor);
    }
    editor = { ...editor, secrets };
    if (!this.store.getSnapshot().busy && !this.store.getSnapshot().closeLocked)
      this.store.patch({ editor, probe: null, error: null });
  }
  setRules(rules: Rules) {
    if (!this.store.getSnapshot().busy && !this.store.getSnapshot().closeLocked)
      this.store.patch({ rules });
  }
  private applyProxySnapshot(result: ProxyConfigResult) {
    const nextDraft = draftFromProxyConfig(result);
    const nextBaseline = serializeProxyDraft(nextDraft);
    const keepDraft = this.proxyDirty;
    this.store.patch({
      proxySystem: result.effective_system,
      proxyPersisted: result.persisted,
      proxyHasPassword: result.has_password,
      proxyUnsupported: false,
      proxyBaseline: nextBaseline,
      ...(keepDraft ? {} : { proxyDraft: nextDraft, proxyUrlNotice: null }),
    });
  }
  applyProxyEvent(event: ProxyPreferenceEvent) {
    if (this.disposed) return;
    if (event.generation > 0 && event.generation < this.proxyEventGeneration) {
      return;
    }
    if (event.generation > this.proxyEventGeneration) {
      this.proxyEventGeneration = event.generation;
    }
    this.applyProxySnapshot(event);
  }
  editProxy(patch: Partial<ProxyDraft>) {
    const s = this.store.getSnapshot();
    if (
      !s.proxyDraft ||
      s.busy ||
      s.closeLocked ||
      s.proxyUnsupported ||
      s.proxyPersisted === false
    )
      return;
    const next: ProxyDraft = { ...s.proxyDraft, ...patch };
    if (patch.password !== undefined && patch.password.length > 0) {
      next.clearPassword = false;
    }
    this.store.patch({
      proxyDraft: next,
      proxyTestResult: null,
      proxyUrlNotice: null,
      error: null,
    });
  }
  setProxyHost(raw: string) {
    const s = this.store.getSnapshot();
    if (
      !s.proxyDraft ||
      s.busy ||
      s.closeLocked ||
      s.proxyUnsupported ||
      s.proxyPersisted === false
    )
      return;
    const parsed = parseProxyUrl(raw);
    if (parsed) {
      const next: ProxyDraft = {
        ...s.proxyDraft,
        protocol: parsed.protocol,
        host: parsed.host,
        port: parsed.port,
        ...(parsed.username !== null || parsed.password !== null
          ? {
              authEnabled: true,
              username: parsed.username ?? s.proxyDraft.username,
              password: parsed.password ?? s.proxyDraft.password,
              clearPassword: false,
            }
          : {}),
      };
      this.store.patch({
        proxyDraft: next,
        proxyTestResult: null,
        proxyUrlNotice: m.settings_proxy_url_parsed(),
        error: null,
      });
      return;
    }
    this.editProxy({ host: raw });
  }
  toggleProxyAuth(enabled: boolean) {
    if (enabled) {
      this.editProxy({ authEnabled: true });
    } else {
      this.editProxy({
        authEnabled: false,
        username: "",
        password: "",
        clearPassword: false,
      });
    }
  }
  clearSavedProxyPassword() {
    this.editProxy({ password: "", clearPassword: true });
  }
  undoClearSavedProxyPassword() {
    this.editProxy({ clearPassword: false });
  }
  setProxyTestTarget(target: string) {
    if (this.store.getSnapshot().closeLocked) return;
    this.store.patch({
      proxyTestTarget: target,
      proxyTestResult: null,
      error: null,
    });
  }
  async saveProxy() {
    const s = this.store.getSnapshot();
    const draft = s.proxyDraft;
    if (
      !draft ||
      !s.online ||
      s.busy ||
      s.closeLocked ||
      s.proxyUnsupported ||
      s.proxyPersisted === false
    )
      return;
    const validation = validateProxyDraft(draft);
    if (validation) {
      this.store.patch({ error: validation });
      return;
    }
    const update = buildProxyUpdate(draft, s.proxyHasPassword);
    const generation = this.generation;
    const action = ++this.action;
    this.query++;
    this.store.patch({ busy: true, loading: false, error: null, notice: null });
    try {
      const res = await this.bridge.setProxyConfig(update);
      if (generation !== this.generation || action !== this.action) return;
      const nextDraft = draftFromProxyConfig(res);
      this.store.patch({
        proxyDraft: nextDraft,
        proxyBaseline: serializeProxyDraft(nextDraft),
        proxyHasPassword: res.has_password,
        proxySystem: res.effective_system,
        proxyPersisted: res.persisted,
        proxyUnsupported: false,
        proxyTestResult: null,
        proxyUrlNotice: null,
        notice: m.settings_proxy_saved(),
      });
      this.changed();
    } catch (e) {
      if (generation !== this.generation || action !== this.action) return;
      const now = this.store.getSnapshot().proxyDraft;
      const clearMemoryPassword =
        now && now.password !== ""
          ? { proxyDraft: { ...now, password: "" } }
          : {};
      if (e instanceof BridgeError && e.detail.reason === "proxy_unsupported") {
        this.store.patch({
          ...clearMemoryPassword,
          proxyUnsupported: true,
          error: null,
        });
      } else {
        this.store.patch({
          ...clearMemoryPassword,
          error: failure(e),
        });
      }
    } finally {
      if (generation === this.generation && action === this.action)
        this.store.patch({ busy: false });
    }
  }
  async testProxy() {
    const s = this.store.getSnapshot();
    if (
      !s.online ||
      s.busy ||
      s.proxyTesting ||
      s.closeLocked ||
      s.proxyUnsupported
    )
      return;
    const dirty = this.proxyDirty;
    if (dirty && s.proxyDraft) {
      const validation = validateProxyDraft(s.proxyDraft);
      if (validation) {
        this.store.patch({ error: validation });
        return;
      }
    }
    const rawTarget = s.proxyTestTarget.trim();
    const fallbackTarget = defaultImapTarget(s.profiles);
    if (rawTarget) {
      const targetErr = validateTestTarget(rawTarget);
      if (targetErr) {
        this.store.patch({ error: targetErr });
        return;
      }
    } else if (!fallbackTarget) {
      this.store.patch({ error: m.settings_proxy_error_target_required() });
      return;
    }
    const request = buildTestProxyRequest(
      s.proxyDraft,
      dirty,
      s.proxyHasPassword,
      rawTarget || null,
    );
    const generation = this.generation;
    const seq = ++this.proxyTestSeq;
    this.store.patch({ proxyTesting: true, proxyTestResult: null, error: null });
    try {
      const result = await this.bridge.testProxy(request);
      if (generation !== this.generation || seq !== this.proxyTestSeq) return;
      this.store.patch({ proxyTestResult: result });
    } catch (e) {
      if (generation !== this.generation || seq !== this.proxyTestSeq) return;
      if (e instanceof BridgeError && e.detail.reason === "proxy_unsupported") {
        this.store.patch({ proxyUnsupported: true, error: null });
      } else {
        this.store.patch({ error: failure(e) });
      }
    } finally {
      if (generation === this.generation && seq === this.proxyTestSeq)
        this.store.patch({ proxyTesting: false });
    }
  }
  private async loadTranslation() {
    const tr = this.bridge.translation;
    if (!tr) return;
    const query = ++this.query;
    const generation = this.generation;
    const isCurrent = () =>
      !this.disposed && query === this.query && generation === this.generation;
    this.store.patch({ loading: true, error: null });
    try {
      // 独立落地三路结果：本地偏好（~1ms）优先填充表单，不被懒加载 SQLite 缓存统计或 daemon 扩展查询阻塞。
      const prefTask = tr.getTranslationPreferences().then(
        (pref) => {
          if (isCurrent()) this.applyTranslationPreferenceSnapshot(pref);
        },
        (reason) => {
          if (isCurrent()) this.store.patch({ error: failure(reason) });
        },
      );
      const cacheTask = tr.getTranslationCacheStats().then(
        (stats) => {
          if (isCurrent()) this.store.patch({ translationCacheStats: stats });
        },
        () => {},
      );
      const providersTask = tr.listTranslationProviders().then(
        (providers) => {
          if (isCurrent()) this.applyTranslationProvidersSnapshot(providers);
        },
        (reason) => {
          if (isCurrent()) {
            this.store.patch({
              translationProvidersLoaded: true,
              translationProvidersError: failure(reason),
            });
          }
        },
      );
      await Promise.all([prefTask, cacheTask, providersTask]);
    } finally {
      if (query === this.query && generation === this.generation) {
        this.store.patch({ loading: false });
      }
    }
  }
  async refreshTranslationProviders() {
    const tr = this.bridge.translation;
    if (!tr || this.disposed) return;
    const generation = this.generation;
    try {
      const response = await tr.listTranslationProviders();
      if (this.disposed || generation !== this.generation) return;
      this.applyTranslationProvidersSnapshot(response);
    } catch (e) {
      if (this.disposed || generation !== this.generation) return;
      this.store.patch({
        translationProvidersLoaded: true,
        translationProvidersError: failure(e),
      });
    }
  }
  private applyTranslationPreferenceSnapshot(pref: TranslationPreferenceView) {
    const nextDraft = draftFromTranslationPreference(pref);
    const nextBaseline = serializeTranslationDraft(nextDraft);
    const keepDraft = this.translationDirty;
    this.store.patch({
      translationPreference: pref,
      translationBaseline: nextBaseline,
      ...(keepDraft
        ? {}
        : {
            translationDraft: nextDraft,
            translationAutoSwitchNotice: false,
          }),
    });
  }
  private applyTranslationProvidersSnapshot(
    response: UiTranslationProvidersResponse,
  ) {
    if (
      this.translationCatalogSynced &&
      response.catalog_generation < this.translationCatalogGen
    ) {
      return;
    }
    this.translationCatalogGen = response.catalog_generation;
    this.translationCatalogSynced = true;

    const s = this.store.getSnapshot();
    let cancelStaleProbe = false;
    if (
      s.translationTesting &&
      this.translationTestProviderId &&
      this.translationTestProviderId !== BUILTIN_OPENAI_PROVIDER_ID
    ) {
      const active = response.providers.find(
        (p) => p.id === this.translationTestProviderId,
      );
      if (
        !response.external_supported ||
        !active ||
        !active.enabled ||
        !active.registered ||
        active.generation !== this.translationTestProviderGen
      ) {
        cancelStaleProbe = true;
        this.translationTestSeq++;
        this.translationTestProviderId = null;
      }
    }

    // NEVER overwrite unsaved form drafts on hot provider updates.
    this.store.patch({
      translationProviders: response.providers,
      translationExternalSupported: response.external_supported,
      translationCatalogGeneration: response.catalog_generation,
      translationProvidersLoaded: true,
      translationProvidersError: null,
      ...(cancelStaleProbe
        ? { translationTesting: false, translationTestResult: null }
        : {}),
    });
  }
  applyTranslationProvidersEvent(event: UiTranslationProvidersResponse) {
    if (this.disposed) return;
    this.applyTranslationProvidersSnapshot(event);
  }
  editTranslation(patch: Partial<TranslationDraft>) {
    const s = this.store.getSnapshot();
    if (
      !s.translationDraft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    const next: TranslationDraft = { ...s.translationDraft, ...patch };
    if (patch.openaiApiKey !== undefined && patch.openaiApiKey.length > 0) {
      next.openaiClearApiKey = false;
    }
    const providerChanged =
      patch.activeProviderId !== undefined &&
      patch.activeProviderId !== s.translationDraft.activeProviderId;
    if (providerChanged) {
      this.translationTestSeq++;
      this.translationTestProviderId = null;
    }
    this.store.patch({
      translationDraft: next,
      translationTestResult: null,
      ...(providerChanged ? { translationTesting: false } : {}),
      error: null,
    });
  }
  selectTranslationProvider(providerId: string) {
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !draft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    if (draft.activeProviderId === providerId) return;
    this.translationTestSeq++;
    this.translationTestProviderId = null;
    const hadAuto =
      draft.autoTranslate ||
      Boolean(
        s.translationPreference?.auto_translate &&
          s.translationPreference.auto_translate_provider_id &&
          s.translationPreference.auto_translate_provider_id !== providerId,
      );
    const next: TranslationDraft = {
      ...draft,
      activeProviderId: providerId,
      autoTranslate: false,
      autoTranslateProviderId: null,
    };
    this.store.patch({
      translationDraft: next,
      translationTesting: false,
      translationTestResult: null,
      translationAutoSwitchNotice: hadAuto && providerId !== "",
      error: null,
    });
  }
  applyTranslationPreset(presetId: OpenAiPresetId) {
    const s = this.store.getSnapshot();
    if (
      !s.translationDraft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    const next = applyOpenAiPreset(s.translationDraft, presetId);
    this.store.patch({
      translationDraft: next,
      translationTestResult: null,
      error: null,
    });
  }
  clearSavedTranslationApiKey() {
    this.editTranslation({ openaiApiKey: "", openaiClearApiKey: true });
  }
  undoClearSavedTranslationApiKey() {
    this.editTranslation({ openaiClearApiKey: false });
  }
  toggleTranslationAutoTranslate(enabled: boolean) {
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !draft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    const active = draft.activeProviderId.trim();
    const nextEnabled = enabled && active.length > 0;
    this.store.patch({
      translationDraft: {
        ...draft,
        autoTranslate: nextEnabled,
        autoTranslateProviderId: nextEnabled ? active : null,
      },
      translationAutoSwitchNotice: false,
      error: null,
    });
  }
  addIgnoredTranslationLanguage(rawTag: string): boolean {
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !draft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return false;
    }
    const tag = validateLanguageTag(rawTag);
    if (!tag || tag.toLowerCase() === "auto") {
      this.store.patch({ error: m.settings_translation_error_ignored_invalid() });
      return false;
    }
    if (
      draft.ignoredLanguages.some(
        (existing) => existing.toLowerCase() === tag.toLowerCase(),
      )
    ) {
      this.store.patch({ error: null });
      return true;
    }
    if (draft.ignoredLanguages.length >= 64) {
      this.store.patch({ error: m.settings_translation_error_ignored_too_many() });
      return false;
    }
    this.editTranslation({
      ignoredLanguages: [...draft.ignoredLanguages, tag],
    });
    return true;
  }
  removeIgnoredTranslationLanguage(tag: string) {
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !draft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    this.editTranslation({
      ignoredLanguages: draft.ignoredLanguages.filter((entry) => entry !== tag),
    });
  }
  async saveTranslation() {
    const tr = this.bridge.translation;
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !tr ||
      !draft ||
      s.busy ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    const validation = validateTranslationDraft(draft, s.translationPreference);
    if (validation) {
      this.store.patch({ error: validation });
      return;
    }
    const update = buildTranslationUpdate(draft, s.translationPreference);
    const generation = this.generation;
    const action = ++this.action;
    this.query++;
    this.store.patch({ busy: true, loading: false, error: null, notice: null });
    try {
      const saved = await tr.saveTranslationPreferences(update);
      if (generation !== this.generation || action !== this.action) return;
      const nextDraft = draftFromTranslationPreference(saved);
      this.store.patch({
        translationPreference: saved,
        translationDraft: nextDraft,
        translationBaseline: serializeTranslationDraft(nextDraft),
        translationTestResult: null,
        translationAutoSwitchNotice: false,
        notice: m.settings_translation_saved(),
      });
      this.changed();
      void this.refreshTranslationProviders();
    } catch (e) {
      if (generation !== this.generation || action !== this.action) return;
      const now = this.store.getSnapshot().translationDraft;
      const clearMemoryKey =
        now && now.openaiApiKey !== ""
          ? { translationDraft: { ...now, openaiApiKey: "" } }
          : {};
      this.store.patch({
        ...clearMemoryKey,
        error: failure(e),
      });
    } finally {
      if (generation === this.generation && action === this.action) {
        this.store.patch({ busy: false });
      }
    }
  }
  async testTranslationProvider() {
    const tr = this.bridge.translation;
    const s = this.store.getSnapshot();
    const draft = s.translationDraft;
    if (
      !tr ||
      !draft ||
      s.busy ||
      s.translationTesting ||
      s.closeLocked ||
      s.translationPreference?.state_healthy === false
    ) {
      return;
    }
    const providerId = draft.activeProviderId.trim();
    if (!providerId) {
      this.store.patch({
        error: m.common_bridge_reason_translation_provider_not_configured(),
      });
      return;
    }
    const targetLang = resolveProbeTargetLang(draft.targetLang);
    let draftOpenAi = null;
    let providerGeneration = 0;

    if (providerId === BUILTIN_OPENAI_PROVIDER_ID) {
      const validation = validateOpenAiDraft(draft, s.translationPreference);
      if (validation) {
        this.store.patch({ error: validation });
        return;
      }
      draftOpenAi = buildOpenAiUpdate(draft);
    } else {
      if (!s.online) {
        this.store.patch({ error: m.common_bridge_reason_offline() });
        return;
      }
      if (!s.translationExternalSupported) {
        this.store.patch({
          error: m.common_bridge_reason_translation_external_unsupported(),
        });
        return;
      }
      const entry = s.translationProviders.find((p) => p.id === providerId);
      if (!entry || !entry.enabled || !entry.registered) {
        this.store.patch({
          error: m.common_bridge_reason_translation_provider_unavailable(),
        });
        return;
      }
      providerGeneration = entry.generation;
    }

    const generation = this.generation;
    const seq = ++this.translationTestSeq;
    this.translationTestProviderId = providerId;
    this.translationTestProviderGen = providerGeneration;
    this.store.patch({
      translationTesting: true,
      translationTestResult: null,
      error: null,
    });
    try {
      const result = await tr.testTranslationProvider({
        provider_id: providerId,
        target_lang: targetLang,
        ...(draftOpenAi ? { draft_openai: draftOpenAi } : {}),
      });
      if (generation !== this.generation || seq !== this.translationTestSeq) {
        return;
      }
      this.store.patch({ translationTestResult: result });
    } catch (e) {
      if (generation !== this.generation || seq !== this.translationTestSeq) {
        return;
      }
      this.store.patch({ error: failure(e) });
    } finally {
      if (generation === this.generation && seq === this.translationTestSeq) {
        this.translationTestProviderId = null;
        this.store.patch({ translationTesting: false });
      }
    }
  }
  confirmClearTranslationCache() {
    const s = this.store.getSnapshot();
    if (!this.bridge.translation || s.busy || s.closeLocked) return;
    this.ask(
      m.settings_translation_cache_clear_confirm_title(),
      m.settings_translation_cache_clear_confirm_body(),
      m.settings_translation_cache_clear_action(),
      true,
      () => {
        void this.clearTranslationCache();
      },
    );
  }
  async clearTranslationCache() {
    const tr = this.bridge.translation;
    const s = this.store.getSnapshot();
    if (!tr || s.busy || s.closeLocked) return;
    const generation = this.generation;
    const action = ++this.action;
    this.query++;
    this.store.patch({ busy: true, loading: false, error: null, notice: null });
    try {
      const report = await tr.clearTranslationCache();
      if (generation !== this.generation || action !== this.action) return;
      this.store.patch({
        translationCacheStats: report.stats_after,
        notice: report.physical_reclaim_succeeded
          ? m.settings_translation_cache_cleared({
              count: report.cleared_entries,
            })
          : m.settings_translation_cache_cleared_deferred({
              count: report.cleared_entries,
            }),
      });
    } catch (e) {
      if (generation === this.generation && action === this.action) {
        this.store.patch({ error: failure(e) });
      }
    } finally {
      if (generation === this.generation && action === this.action) {
        this.store.patch({ busy: false });
      }
    }
  }
  private async write<T>(
    work: () => Promise<T>,
    success: (value: T) => void,
  ): Promise<boolean> {
    const s = this.store.getSnapshot();
    if (!s.online || s.busy || s.closeLocked) return false;
    const generation = this.generation,
      action = ++this.action;
    this.query++;
    this.store.patch({ busy: true, loading: false, error: null, notice: null });
    try {
      const r = await work();
      if (generation !== this.generation || action !== this.action)
        return false;
      success(r);
      return true;
    } catch (e) {
      if (generation === this.generation && action === this.action)
        this.store.patch({ error: failure(e) });
      return false;
    } finally {
      if (generation === this.generation && action === this.action)
        this.store.patch({ busy: false });
    }
  }
  async probe() {
    const s = this.store.getSnapshot();
    const e = s.editor;
    if (!e) return;
    const saved = s.profiles?.find((p) => p.id === e.id) ?? null;
    if (!e.id && isOAuthEdit(e, s.wizard, saved) && !e.oauth_grant_id) {
      this.store.patch({ error: m.settings_oauth_error_sign_in_required() });
      return;
    }
    await this.write(
      () => this.bridge.probe(copy(this.cleaned(e))),
      (probe) => {
        const serverFault = [probe.incoming, probe.outgoing].some(
          (p) => p && !p.ok && SERVER_STAGES.includes(p.stage),
        );
        this.store.patch({
          probe,
          ...(serverFault
            ? { wizard: { ...this.store.getSnapshot().wizard, expanded: true } }
            : {}),
        });
      },
    );
  }
  async saveAccount() {
    const s = this.store.getSnapshot(),
      e = s.editor;
    if (!e) return;
    const saved = s.profiles?.find((p) => p.id === e.id) ?? null;
    if (!e.id && isOAuthEdit(e, s.wizard, saved) && !e.oauth_grant_id) {
      this.store.patch({ error: m.settings_oauth_error_sign_in_required() });
      return;
    }
    if (
      !e.id &&
      (!s.probe?.incoming.ok || (e.draft.outgoing && !s.probe?.outgoing?.ok))
    ) {
      this.store.patch({ error: m.settings_account_error_probe_required() });
      return;
    }
    const ok = await this.write(
      () => this.bridge.saveAccount(copy(this.cleaned(e))),
      (p) => {
        // The mutation response is authoritative; a concurrent list read may still
        // contain the previous revision while the daemon refreshes its projection.
        this.cancelOAuthIfActive();
        const profiles = this.store.getSnapshot().profiles ?? [];
        this.store.patch({
          profiles: profiles.some((profile) => profile.id === p.id)
            ? profiles.map((profile) => (profile.id === p.id ? p : profile))
            : [...profiles, p],
          editor: null,
          probe: null,
          wizard: blankWizard(),
          notice: m.settings_account_saved({ name: accountLabel(p) }),
        });
        this.changed();
      },
    );
    if (!ok) {
      const now = this.store.getSnapshot().editor;
      if (now === e) {
        const hadGrant = Boolean(e.oauth_grant_id);
        this.store.patch({
          editor: stripOAuthGrant({ ...e, secrets: {} }),
          probe: null,
          ...(hadGrant
            ? {
                wizard: {
                  ...this.store.getSnapshot().wizard,
                  oauth: {
                    ...blankOAuthState(this.store.getSnapshot().wizard.oauth.provider),
                    clientIdOverride: this.store.getSnapshot().wizard.oauth.clientIdOverride,
                  },
                },
              }
            : {}),
        });
      }
    }
  }
  /** M365 组织禁用 SMTP AUTH 且收信已通过探测时，一键保存为仅收信。 */
  async saveReceiveOnly() {
    const s = this.store.getSnapshot();
    const e = s.editor;
    if (!e || !s.probe?.incoming.ok || !e.draft.outgoing) return;
    const nextEditor: AccountEdit = {
      ...e,
      draft: { ...e.draft, outgoing: null },
    };
    this.store.patch({
      editor: nextEditor,
      probe: { incoming: s.probe.incoming, outgoing: null },
      error: null,
    });
    await this.saveAccount();
  }
  confirmAccount(p: AccountProfile, remove: boolean) {
    this.ask(
      remove
        ? m.settings_account_confirm_remove_title({
            name: accountLabel(p),
          })
        : p.enabled
          ? m.settings_account_confirm_pause_title({
              name: accountLabel(p),
            })
          : m.settings_account_confirm_enable_title({
              name: accountLabel(p),
            }),
      `${p.address}\n${remove ? m.settings_account_confirm_remove_body() : m.settings_account_confirm_toggle_body()}`,
      remove
        ? m.settings_account_action_remove()
        : p.enabled
          ? m.settings_account_action_pause()
          : m.settings_account_action_enable(),
      remove,
      () => {
        void this.write(
          () =>
            this.bridge.accountAction(
              remove
                ? { action: "remove", id: p.id, revision: p.revision }
                : {
                    action: "enable",
                    id: p.id,
                    revision: p.revision,
                    enabled: !p.enabled,
                  },
            ),
          () => {
            this.store.patch({ notice: m.settings_account_updated() });
            this.changed();
          },
        ).then((ok) => {
          if (ok) void this.loadKeepingNotice();
        });
      },
    );
  }
  async saveRules() {
    const rules = this.store.getSnapshot().rules;
    if (!rules) return;
    const patch = {
      ...copy(rules),
      silent_keywords: rules.silent_keywords.filter((x) => x.length > 0),
    };
    await this.write(
      () => this.bridge.saveRules(patch),
      (r) =>
        this.store.patch({
          rules: r.rules,
          rulesBaseline: JSON.stringify(r.rules),
          rulesPersisted: r.persisted,
          notice: r.persisted
            ? m.settings_rules_saved()
            : m.settings_rules_applied_session(),
        }),
    );
  }
  async requestNotifications() {
    await this.write(
      () => this.bridge.notification(true),
      (notification) =>
        this.store.patch({
          notification,
          notice: m.settings_notifications_requested(),
        }),
    );
  }
  async selectAddressAccount(
    account: string,
    offset = 0,
    preserveForm = false,
  ) {
    const s = this.store.getSnapshot();
    if (s.busy || !s.online || s.closeLocked) return;
    const query = ++this.query,
      generation = this.generation;
    this.store.patch({
      loading: true,
      error: null,
      addressAccount: account,
      addressOffset: offset,
      addresses: null,
      addressForm:
        preserveForm && s.addressForm?.account === account
          ? s.addressForm
          : null,
    });
    try {
      const addresses = await this.bridge.addresses(account, offset);
      if (query === this.query && generation === this.generation)
        this.store.patch({ addresses });
    } catch (e) {
      if (query === this.query && generation === this.generation)
        this.store.patch({ error: failure(e) });
    } finally {
      if (query === this.query && generation === this.generation)
        this.store.patch({ loading: false });
    }
  }
  async createAddress() {
    const s = this.store.getSnapshot(),
      f = s.addressForm;
    if (!f) return;
    if (f.account !== s.addressAccount) {
      this.store.patch({ error: m.settings_address_error_account_changed() });
      return;
    }
    const p = s.profiles?.find((p) => p.id === f.account);
    if (p?.outgoing?.kind !== "smtp") {
      this.store.patch({ error: m.settings_address_error_primary_only() });
      return;
    }
    const days = f.days === "" ? null : Number(f.days);
    if (days !== null && (!Number.isInteger(days) || days < 1 || days > 365)) {
      this.store.patch({ error: m.settings_address_error_days() });
      return;
    }
    const ok = await this.write(
      () =>
        this.bridge.addressAction({
          action: "create",
          account: s.addressAccount,
          kind: f.kind,
          address: f.address.trim() || null,
          label: f.label,
          expires_secs:
            f.kind === "disposable" && days !== null ? days * 86400 : null,
        }),
      () => {
        this.store.patch({
          addressForm: null,
          notice: m.settings_address_registered(),
        });
        this.changed();
      },
    );
    if (ok) await this.selectAddressAccount(s.addressAccount);
  }
  confirmAddress(a: Address, remove: boolean) {
    this.ask(
      remove
        ? m.settings_address_confirm_remove_title()
        : a.state === "active"
          ? m.settings_address_confirm_disable_title()
          : m.settings_address_confirm_enable_title(),
      `${a.address}\n${m.settings_address_confirm_body()}`,
      remove
        ? m.settings_address_action_remove()
        : a.state === "active"
          ? m.settings_address_action_disable()
          : m.settings_address_action_enable(),
      remove,
      () => {
        void this.write(
          () =>
            this.bridge.addressAction(
              remove
                ? { action: "remove", id: a.id }
                : {
                    action: "update",
                    id: a.id,
                    state: a.state === "active" ? "disabled" : "active",
                  },
            ),
          () => this.changed(),
        ).then((ok) => {
          if (ok) void this.selectAddressAccount(a.account, 0, true);
        });
      },
    );
  }
  dependencies(id: string) {
    return (this.store.getSnapshot().profiles ?? [])
      .filter((p) => p.incoming.provider === id || p.outgoing?.provider === id)
      .map((p) => `${accountLabel(p)} (${p.address})`);
  }
  async pickPackage(kind: PackageKind) {
    let selected: PackageChoice | null = null;
    const accepted = await this.write(
      async () => {
        selected = await this.bridge.pickPackage(kind);
        return selected;
      },
      (choice) => this.store.patch({ choice }),
    );
    if (!accepted && selected)
      await this.bridge
        .cancelPackage((selected as PackageChoice).token)
        .catch(() => {});
  }
  async reconcilePackages() {
    const ok = await this.write(
      () => this.bridge.packageAction({ action: "refresh" }),
      () => this.store.patch({ notice: m.extensions_rescanned() }),
    );
    if (ok) await this.load();
  }
  async install() {
    const s = this.store.getSnapshot();
    if (!s.choice) return;
    const choice = s.choice;
    // The native token is consumed even if the transport fails. A second click must select again.
    const ok = await this.write(
      () => this.bridge.installPackage(choice.token),
      (r) =>
        this.store.patch({
          notice:
            r.action === "upgraded"
              ? m.extensions_upgraded({ id: r.id, version: r.version })
              : m.extensions_installed({ id: r.id, version: r.version }),
        }),
    );
    if (this.store.getSnapshot().choice === choice)
      this.store.patch({ choice: null });
    if (ok) {
      this.changed();
      await this.loadKeepingNotice();
    }
  }
  cancelPackage() {
    const c = this.store.getSnapshot().choice;
    this.store.patch({ choice: null, rollback: null });
    if (c) void this.bridge.cancelPackage(c.token).catch(() => {});
  }
  async previewRollback(kind: PackageKind, id: string) {
    await this.write(
      () => this.bridge.rollbackPreview(kind, id),
      (rollback) => this.store.patch({ rollback }),
    );
  }
  async rollback() {
    const p = this.store.getSnapshot().rollback;
    if (!p) return;
    const ok = await this.write(
      () => this.bridge.rollback(copy(p)),
      () =>
        this.store.patch({
          rollback: null,
          notice: m.extensions_rolled_back(),
        }),
    );
    if (ok) {
      this.changed();
      await this.loadKeepingNotice();
    }
  }
  confirmPackage(
    kind: PackageKind,
    id: string,
    action: "remove" | "enable" | "disable" | "default",
  ) {
    const dependencies = this.dependencies(id);
    const independent =
      kind === "plugin" &&
      this.store.getSnapshot().packages?.plugins.find((p) => p.id === id)
        ?.lifecycle === "independent";
    const effect =
      action === "remove"
        ? m.extensions_confirm_remove_body()
        : action === "default"
          ? m.extensions_confirm_default_body()
          : action === "disable"
            ? independent
              ? m.extensions_confirm_disable_independent_body()
              : m.extensions_confirm_disable_body()
            : independent
              ? m.extensions_confirm_enable_independent_body()
              : m.extensions_confirm_enable_body();
    const body = `${id}\n${this.store.getSnapshot().profiles === null ? `${m.extensions_confirm_profiles_unknown()}\n` : ""}${dependencies.length ? `${m.extensions_confirm_dependencies({ accounts: dependencies.join(m.extensions_list_separator()) })}\n` : ""}${effect}`;
    this.ask(
      action === "default"
        ? m.extensions_confirm_default_title()
        : action === "remove"
          ? m.extensions_confirm_remove_title()
          : action === "disable"
            ? m.extensions_confirm_disable_title()
            : m.extensions_confirm_enable_title(),
      body,
      action === "default"
        ? m.extensions_action_make_default()
        : action === "remove"
          ? m.extensions_action_remove()
          : action === "disable"
            ? m.extensions_action_disable()
            : m.extensions_action_enable(),
      action === "remove" || action === "disable",
      () => {
        void this.write(
          () =>
            this.bridge.packageAction(
              action === "remove"
                ? { action, kind, id }
                : action === "default"
                  ? { action, id }
                  : { action: "enable", id, enabled: action === "enable" },
            ),
          () => this.store.patch({ notice: m.extensions_settings_updated() }),
        ).then((ok) => {
          if (ok) {
            this.changed();
            void this.loadKeepingNotice();
          }
        });
      },
    );
  }
  async openProvider(id: string) {
    await this.write(
      () => this.bridge.packageAction({ action: "open", id }),
      () =>
        this.store.patch({ notice: m.extensions_provider_open_requested() }),
    );
  }
  ask(
    title: string,
    body: string,
    label: string,
    danger: boolean,
    run: () => void,
    onCancel: () => void = () => {},
    forClose = false,
  ) {
    if (this.store.getSnapshot().busy || this.store.getSnapshot().closeLocked) {
      onCancel();
      return;
    }
    this.cancelConfirmation();
    this.confirmation = run;
    this.confirmationCancel = onCancel;
    this.confirmationIsClose = forClose;
    this.store.patch({ confirm: { title, body, label, danger } });
  }
  confirm() {
    const run = this.confirmation;
    this.confirmation = null;
    this.confirmationCancel = null;
    this.confirmationIsClose = false;
    this.store.patch({ confirm: null });
    run?.();
  }
  cancelConfirmation() {
    const cancel = this.confirmationCancel;
    this.confirmation = null;
    this.confirmationCancel = null;
    this.confirmationIsClose = false;
    this.store.patch({ confirm: null });
    cancel?.();
  }
  requestLeave(
    next: () => void,
    onCancel: () => void = () => {},
    forClose = false,
  ) {
    if (this.confirmationIsClose && !forClose) {
      onCancel();
      return false;
    }
    if (this.store.getSnapshot().busy || this.store.getSnapshot().closeLocked) {
      this.store.patch({ error: m.settings_leave_error_busy() });
      onCancel();
      return false;
    }
    if (!this.dirty) {
      this.discard();
      if (forClose) this.store.patch({ closeLocked: true });
      return true;
    }
    this.ask(
      m.settings_leave_confirm_title(),
      m.settings_leave_confirm_body(),
      m.settings_leave_confirm_action(),
      true,
      () => {
        this.discard();
        if (forClose) this.store.patch({ closeLocked: true });
        next();
      },
      onCancel,
      forClose,
    );
    return false;
  }
  beforeClose(): Promise<boolean> {
    return new Promise((resolve) => {
      if (
        this.requestLeave(
          () => resolve(true),
          () => resolve(false),
          true,
        )
      )
        resolve(true);
    });
  }
  releaseClose() {
    if (this.store.getSnapshot().closeLocked)
      this.store.patch({ closeLocked: false });
  }
  discard() {
    this.cancelOAuthIfActive();
    this.cancelPackage();
    this.translationTestSeq++;
    this.translationTestProviderId = null;
    const s = this.store.getSnapshot();
    const restoredProxy = s.proxyBaseline
      ? {
          ...(JSON.parse(s.proxyBaseline) as ProxyDraft),
          password: "",
          clearPassword: false,
        }
      : s.proxyDraft
        ? { ...s.proxyDraft, password: "", clearPassword: false }
        : null;
    const restoredTranslation = s.translationBaseline
      ? {
          ...(JSON.parse(s.translationBaseline) as TranslationDraft),
          openaiApiKey: "",
          openaiClearApiKey: false,
        }
      : s.translationDraft
        ? {
            ...s.translationDraft,
            openaiApiKey: "",
            openaiClearApiKey: false,
          }
        : null;
    this.store.patch({
      editor: null,
      probe: null,
      wizard: blankWizard(),
      addressForm: null,
      ...(s.rulesBaseline
        ? { rules: JSON.parse(s.rulesBaseline) as Rules }
        : {}),
      ...(restoredProxy ? { proxyDraft: restoredProxy } : {}),
      ...(restoredTranslation
        ? { translationDraft: restoredTranslation }
        : {}),
      proxyTestResult: null,
      proxyUrlNotice: null,
      translationTesting: false,
      translationTestResult: null,
      translationAutoSwitchNotice: false,
      error: null,
    });
  }
  private async loadKeepingNotice() {
    await this.load();
  }
  dispose() {
    this.disposed = true;
    this.stopProxy?.();
    this.stopProxy = null;
    this.stopTranslationProviders?.();
    this.stopTranslationProviders = null;
    this.generation++;
    this.query++;
    this.proxyTestSeq++;
    this.translationTestSeq++;
    this.translationTestProviderId = null;
    this.translationCatalogGen = 0;
    this.translationCatalogSynced = false;
    this.cancelConfirmation();
    this.discard();
  }
}
