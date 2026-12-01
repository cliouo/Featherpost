import type { PackageL10nEntry } from "../i18n";

/** manifest `[l10n.<tag>]` 映射（键为 BCP 47 标签）。 */
export type PackageL10n = Record<string, PackageL10nEntry>;

export interface Endpoint {
  kind: string;
  server?: string;
  port?: number;
  security?: string;
  username?: string;
  mailbox?: string;
  idle?: boolean;
  poll_secs?: number;
  provider?: string;
  credential?: string;
  /** 认证方式：OAuth2 账户为 `"oauth2"`；密码账户省略。 */
  auth?: string;
}
export interface OAuthProfileView {
  provider: string;
  client_id: string;
  issuer: string;
}
export interface AccountProfile {
  id: string;
  revision: number;
  display_name: string;
  address: string;
  enabled: boolean;
  source: string;
  editable: boolean;
  incoming: Endpoint;
  outgoing?: Endpoint | null;
  oauth?: OAuthProfileView | null;
  credentials: { incoming: string; outgoing?: string | null };
  /** Tauri 桥不传中文整句 `detail`；离线原因按 `detail_code` 成文，`server_detail` 是服务器原文（ADR-0048 L6）。 */
  runtime: { state: string; detail: string; detail_code?: string | null; server_detail?: string };
}
export interface AccountDraft {
  display_name: string;
  address: string;
  incoming: Endpoint;
  outgoing: Endpoint | null;
}
export interface AccountEdit {
  id: string | null;
  revision: number | null;
  draft: AccountDraft;
  secrets: { incoming?: string; outgoing?: string };
  oauth_grant_id?: string | null;
}
export interface ProbeStage {
  ok: boolean;
  stage: string;
  /** 后端诊断原文（服务器回应摘要）。旧后端会清空或省略。 */
  detail?: string | null;
  /** 后端稳定机器码（如 `oauth_smtp_disabled`、`oauth_imap_disabled`、`oauth_reauth_required`）。 */
  detail_code?: string | null;
}
export interface OAuthStartRequest {
  provider: string;
  account_id?: string | null;
  expected_revision?: number | null;
  email_hint?: string | null;
  client_id_override?: string | null;
}
export interface OAuthStartResult {
  flow_id: string;
  state: string;
  expires_at: number;
}
export interface OAuthRecommendedEndpoint {
  server: string;
  port: number;
  security: string;
}
export type OAuthStatusResult =
  | { status: "pending"; flow_id: string; expires_at: number }
  | { status: "exchanging"; flow_id: string; expires_at: number }
  | {
      status: "authorized";
      flow_id: string;
      oauth_grant_id: string;
      provider: string;
      email?: string | null;
      account_kind: string;
      recommended_imap?: OAuthRecommendedEndpoint | null;
      recommended_smtp?: OAuthRecommendedEndpoint | null;
      expires_at: number;
    }
  | { status: "failed"; flow_id: string; code: string }
  | { status: "cancelled"; flow_id: string }
  | { status: "expired"; flow_id: string };
export interface OAuthCancelResult {
  flow_id: string;
  cancelled: boolean;
}
export interface Probe {
  incoming: ProbeStage;
  outgoing?: ProbeStage | null;
}
export interface Rules {
  show_sensitive: boolean;
  silent_keywords: string[];
  quiet_hours: { start: string; end: string }[];
  timezone_offset_minutes: number;
  /** 静默时段跟随系统本地时区与夏令时；旧后端不回传此键，界面据此判断是否支持。 */
  follow_system_timezone?: boolean;
  /** 收件箱新邮件系统通知；旧后端不回传此键，界面据此判断是否支持。 */
  notify_new_mail?: boolean;
  /** 不弹通知的账户 id。 */
  muted_accounts?: string[];
}
/** 与内核 RulesConfig 同名的别名，便于对照。 */
export type RulesConfig = Rules;
/** 后端服务器发现结果：未知域名点「自动检测服务器」时使用。 */
export interface DiscoveredServers {
  incoming: { server: string; port: number; security: string };
  outgoing?: { server: string; port: number; security: string } | null;
  /** 发现来源，如 autoconfig / srv / guess。 */
  source?: string;
}
export interface RulesResult {
  rules: Rules;
  persisted: boolean | null;
}
export interface NotificationStatus {
  provider: string;
  availability: string;
  authorization: string;
  request_in_flight: boolean;
  fresh: boolean;
}
export interface Address {
  id: string;
  account: string;
  address: string;
  kind: string;
  label: string;
  state: string;
  created_at: number;
  expires_at?: number | null;
}
export interface AddressPage {
  addresses: Address[];
  total: number;
}
export interface Frontend {
  id: string;
  name: string;
  /** ADR-0048 决策 5：manifest 兜底说明与 `l10n` 原样透传，渲染时经 `packageText` 协商。 */
  description?: string;
  l10n?: PackageL10n;
  version: string;
  lifecycle: string;
  capabilities: string[];
  permissions: string[];
  builtin: boolean;
  has_identity: boolean;
}
export interface Plugin {
  id: string;
  name: string;
  description?: string;
  l10n?: PackageL10n;
  version: string;
  lifecycle: string;
  capabilities: string[];
  enabled: boolean;
  state: string;
  provider_registered: boolean;
  has_ui: boolean;
}
export interface Packages {
  default: string;
  frontends: Frontend[];
  plugins: Plugin[];
}
export type PackageKind = "plugin" | "frontend";
export interface PackagePreview {
  kind: PackageKind;
  id: string;
  name: string;
  /** 原样回传给 commit（`expected_preview` 逐字段比较），只在渲染时本地化。 */
  description?: string;
  l10n?: PackageL10n;
  version: string;
  lifecycle: string;
  capabilities: string[];
  permissions: string[];
  has_ui: boolean;
}
export interface PackageChoice {
  token: string;
  source: string;
  preview: PackagePreview;
}
export type AccountAction =
  | { action: "enable"; id: string; revision: number; enabled: boolean }
  | { action: "remove"; id: string; revision: number };
export type AddressAction =
  | {
      action: "create";
      account: string;
      kind: string;
      address: string | null;
      label: string;
      expires_secs: number | null;
    }
  | { action: "update"; id: string; state?: string; label?: string }
  | { action: "remove"; id: string };
export type PackageAction =
  | { action: "enable"; id: string; enabled: boolean }
  | { action: "remove"; kind: PackageKind; id: string }
  | { action: "open" | "default"; id: string }
  | { action: "refresh" | "recovery" };
export type ProxyMode = "system" | "direct" | "custom";
export type ProxyProtocol = "socks5h" | "socks5" | "http" | "https";
export interface ProxyEndpointInfo {
  protocol: string;
  host: string;
  port: number;
  username?: string | null;
}
export interface CustomProxyConfig {
  protocol: ProxyProtocol | string;
  host: string;
  port: number;
  username?: string | null;
  bypass: string[];
}
export interface ProxyConfig {
  mode: ProxyMode | string;
  custom?: CustomProxyConfig | null;
}
export interface SystemProxySnapshot {
  http?: ProxyEndpointInfo | null;
  https?: ProxyEndpointInfo | null;
  socks5?: ProxyEndpointInfo | null;
  bypass: string[];
  exclude_simple_hostnames: boolean;
  pac_url?: string | null;
  source: string;
}
export interface ProxyConfigResult {
  config: ProxyConfig;
  has_password: boolean;
  effective_system: SystemProxySnapshot;
  persisted: boolean;
}
export interface ProxyPreferenceEvent extends ProxyConfigResult {
  generation: number;
}
export interface CustomProxyUpdate {
  protocol: ProxyProtocol;
  host: string;
  port: number;
  username?: string | null;
  password?: string | null;
  clear_password?: boolean;
  bypass: string[];
}
export interface ProxyConfigUpdate {
  mode: ProxyMode;
  custom?: CustomProxyUpdate | null;
  clear_password?: boolean;
}
export interface TestProxyRequest {
  config?: ProxyConfigUpdate | null;
  use_saved_password?: boolean;
  target?: string | null;
  scheme?: string | null;
}
export interface TestProxyResult {
  ok: boolean;
  route: string;
  stage: string;
  latency_ms: number;
  detail_code?: string | null;
  detail: string;
}
export interface SettingsBridge {
  profiles(): Promise<AccountProfile[]>;
  oauthStart?(request: OAuthStartRequest): Promise<OAuthStartResult>;
  oauthStatus?(flowId: string): Promise<OAuthStatusResult>;
  oauthCancel?(flowId: string): Promise<OAuthCancelResult>;
  probe(request: AccountEdit): Promise<Probe>;
  saveAccount(request: AccountEdit): Promise<AccountProfile>;
  accountAction(request: AccountAction): Promise<void>;
  rules(): Promise<RulesResult>;
  saveRules(patch: Rules): Promise<RulesResult>;
  notification(request?: boolean): Promise<NotificationStatus>;
  addresses(account: string, offset: number): Promise<AddressPage>;
  addressAction(request: AddressAction): Promise<void>;
  packages(): Promise<Packages>;
  packageAction(request: PackageAction): Promise<void>;
  pickPackage(kind: PackageKind): Promise<PackageChoice | null>;
  cancelPackage(token: string): Promise<void>;
  installPackage(
    token: string,
  ): Promise<{ id: string; version: string; action: string }>;
  rollbackPreview(kind: PackageKind, id: string): Promise<PackagePreview>;
  rollback(preview: PackagePreview): Promise<void>;
  proxyConfig(): Promise<ProxyConfigResult>;
  setProxyConfig(update: ProxyConfigUpdate): Promise<ProxyConfigResult>;
  testProxy(request: TestProxyRequest): Promise<TestProxyResult>;
  /** 订阅 `maild://proxy` 推送（不含密码）；可选以兼容不推送的测试桩。 */
  onProxyChanged?(handler: (event: ProxyPreferenceEvent) => void): Promise<() => void>;
  /** 可选：后端按域名发现收发服务器；未提供或失败时界面按惯例预填。 */
  discoverProvider?(address: string): Promise<DiscoveredServers | null>;
  /** 可选：经宿主安全打开服务商官方帮助页（仅 https）。 */
  openExternalUrl?(url: string): Promise<void>;
  /** 可选：不依赖后台直接打开原生修复与后台管理窗口（离线或独立前端兜底）。 */
  openRecovery?(): Promise<void>;
  /** 可选：受控邮件翻译桥（ADR-0050）。 */
  translation?: import("../bridge/translation").TranslationBridge;
}
