import { applyEffectiveLocales } from "@featherpost/i18n";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it } from "vitest";

import { BridgeError } from "../src/bridge/errors";
import { Accounts } from "../src/settings/Accounts";
import { SettingsController } from "../src/settings/controller";
import {
  QUICK_PROVIDERS,
  isValidUuid,
  providerById,
} from "../src/settings/providers";
import type { AccountProfile } from "../src/settings/types";
import { online } from "./fakeBridge";
import { FakeSettings, account } from "./fakeSettings";

const wait = (ms = 15) => new Promise((resolve) => setTimeout(resolve, ms));

const setup = () => {
  const bridge = new FakeSettings();
  const c = new SettingsController(bridge);
  c.oauthPollIntervalMs = 5;
  c.connection(online);
  return { bridge, c };
};

const oauthProfile = (overrides?: Partial<AccountProfile>): AccountProfile => ({
  ...account(),
  id: "acct_outlook_1",
  revision: 4,
  display_name: "Alice Work",
  address: "alice@contoso.com",
  incoming: {
    kind: "imap",
    server: "outlook.office365.com",
    port: 993,
    security: "implicit",
    username: "alice@contoso.com",
    mailbox: "INBOX",
    idle: true,
    poll_secs: 60,
    auth: "oauth2",
  },
  outgoing: {
    kind: "smtp",
    server: "smtp.office365.com",
    port: 587,
    security: "starttls",
    username: "alice@contoso.com",
    credential: "incoming",
    auth: "oauth2",
  },
  oauth: {
    provider: "microsoft",
    client_id: "305437cf-d1e2-42da-bb81-ac6eb5c4aa87",
    issuer: "https://login.microsoftonline.com/tenant-1/v2.0",
  },
  credentials: { incoming: "saved", outgoing: "shared" },
  runtime: { state: "online", detail: "" },
  ...overrides,
});

afterEach(() => {
  applyEffectiveLocales([]);
});

describe("Outlook & Microsoft 365 OAuth2 presets and quick pills", () => {
  it("exposes both Outlook and Microsoft 365 in QUICK_PROVIDERS with distinct SMTP hosts and OAuth2 auth", () => {
    expect(QUICK_PROVIDERS).toContain("outlook");
    expect(QUICK_PROVIDERS).toContain("microsoft_365");

    const { c } = setup();
    c.beginAccount(undefined, "outlook");
    expect(c.store.getSnapshot().editor?.draft.incoming).toMatchObject({
      server: "outlook.office365.com",
      port: 993,
      security: "implicit",
      auth: "oauth2",
    });
    expect(c.store.getSnapshot().editor?.draft.outgoing).toMatchObject({
      server: "smtp-mail.outlook.com",
      port: 587,
      security: "starttls",
      credential: "incoming",
      auth: "oauth2",
    });
    expect(providerById("outlook")?.caveat).toBeUndefined();

    // Switching to Microsoft 365 sets M365 SMTP host and preserves custom work domain
    c.chooseProvider("microsoft_365");
    c.setAddress("alice@contoso.com");
    expect(c.store.getSnapshot().wizard.provider).toBe("microsoft_365");
    expect(c.store.getSnapshot().editor?.draft.incoming).toMatchObject({
      server: "outlook.office365.com",
      port: 993,
      security: "implicit",
      auth: "oauth2",
      username: "alice@contoso.com",
    });
    expect(c.store.getSnapshot().editor?.draft.outgoing).toMatchObject({
      server: "smtp.office365.com",
      port: 587,
      security: "starttls",
      auth: "oauth2",
      username: "alice@contoso.com",
    });

    // Switching from OAuth2 to a password preset clears auth: "oauth2"
    c.chooseProvider("gmail");
    expect(c.store.getSnapshot().editor?.draft.incoming.auth).toBeUndefined();
    expect(c.store.getSnapshot().editor?.draft.outgoing?.auth).toBeUndefined();
    c.dispose();
  });

  it("hides password inputs and renders Sign in with Microsoft for OAuth2 presets in both zh-CN and en", () => {
    const { c } = setup();
    c.beginAccount(undefined, "outlook");
    const zhHtml = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(zhHtml).toContain("使用 Microsoft 登录");
    expect(zhHtml).toContain("高级：自定义 Client ID");
    expect(zhHtml).not.toContain('type="password"');
    expect(zhHtml).not.toContain("重新探测连接需要输入密码");

    applyEffectiveLocales(["en"]);
    const enHtml = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(enHtml).toContain("Sign in with Microsoft");
    expect(enHtml).toContain("Advanced: Custom Client ID");
    expect(enHtml).not.toContain('type="password"');
    expect(enHtml).not.toMatch(/[\u4e00-\u9fff]/);
    c.dispose();
  });
});

describe("OAuth2 wizard state machine: Sign in → poll → probe → save", () => {
  it("completes personal Outlook sign-in with omitted email hint, auto-probes borrowing grant, and consumes grant on save", async () => {
    const { bridge, c } = setup();
    bridge.oauthStatusQueue = [
      { status: "pending", flow_id: "oauth_flow_1", expires_at: 1_900_000_000 },
      { status: "exchanging", flow_id: "oauth_flow_1", expires_at: 1_900_000_000 },
      {
        status: "authorized",
        flow_id: "oauth_flow_1",
        oauth_grant_id: "oauth_grant_personal_1",
        provider: "microsoft",
        email: "alice@outlook.com",
        account_kind: "personal",
        recommended_imap: {
          server: "outlook.office365.com",
          port: 993,
          security: "implicit",
        },
        recommended_smtp: {
          server: "smtp-mail.outlook.com",
          port: 587,
          security: "starttls",
        },
        expires_at: 1_900_000_600,
      },
    ];

    c.beginAccount(undefined, "outlook");
    // Cannot probe or save before signing in
    await c.probe();
    expect(bridge.probes).toHaveLength(0);
    expect(c.store.getSnapshot().error).toContain("Microsoft");

    await c.startOAuth();
    expect(bridge.oauthStarts).toEqual([{ provider: "microsoft" }]);
    expect(c.store.getSnapshot().wizard.oauth.phase).toBe("pending");

    await wait(60);
    const snap = c.store.getSnapshot();
    expect(snap.wizard.oauth.phase).toBe("authorized");
    expect(snap.wizard.oauth.emailResolvedNotice).toBe("filled");
    expect(snap.editor?.draft.address).toBe("alice@outlook.com");
    expect(snap.editor?.draft.display_name).toBe("alice@outlook.com");
    expect(snap.editor?.oauth_grant_id).toBe("oauth_grant_personal_1");
    // Auto-probed borrowing the grant
    expect(bridge.probes).toHaveLength(1);
    expect(bridge.probes[0].oauth_grant_id).toBe("oauth_grant_personal_1");
    expect(bridge.probes[0].secrets).toEqual({});
    expect(snap.probe?.incoming.ok).toBe(true);
    expect(snap.probe?.outgoing?.ok).toBe(true);

    // Save consumes the grant
    await c.saveAccount();
    expect(bridge.accountWrites).toHaveLength(1);
    expect(bridge.accountWrites[0].oauth_grant_id).toBe("oauth_grant_personal_1");
    expect(bridge.accountWrites[0].draft.incoming.auth).toBe("oauth2");
    expect(bridge.accountWrites[0].draft.outgoing?.auth).toBe("oauth2");
    expect(c.store.getSnapshot().editor).toBeNull();
    c.dispose();
  });

  it("handles resolved email differing from typed hint and missing email from ID token", async () => {
    const { bridge, c } = setup();
    bridge.oauthStatusQueue = [
      {
        status: "authorized",
        flow_id: "oauth_flow_1",
        oauth_grant_id: "grant_diff",
        provider: "microsoft",
        email: "real.upn@contoso.com",
        account_kind: "work_or_school",
        recommended_imap: {
          server: "outlook.office365.com",
          port: 993,
          security: "implicit",
        },
        recommended_smtp: {
          server: "smtp.office365.com",
          port: 587,
          security: "starttls",
        },
        expires_at: 1_900_000_600,
      },
    ];
    c.beginAccount(undefined, "outlook");
    c.setAddress("alias@contoso.com");
    await c.startOAuth();
    await wait(30);
    expect(c.store.getSnapshot().wizard.oauth.emailResolvedNotice).toBe("updated");
    expect(c.store.getSnapshot().editor?.draft.address).toBe("real.upn@contoso.com");
    expect(c.store.getSnapshot().wizard.provider).toBe("microsoft_365");
    expect(c.store.getSnapshot().editor?.draft.outgoing?.server).toBe("smtp.office365.com");

    // Missing email in ID token and empty typed address: does NOT auto-probe until user enters address
    bridge.probes = [];
    bridge.oauthStatusQueue = [
      {
        status: "authorized",
        flow_id: "oauth_flow_1",
        oauth_grant_id: "grant_no_email",
        provider: "microsoft",
        email: null,
        account_kind: "work_or_school",
        expires_at: 1_900_000_600,
      },
    ];
    c.beginAccount(undefined, "microsoft_365");
    await c.startOAuth();
    await wait(30);
    expect(c.store.getSnapshot().wizard.oauth.emailResolvedNotice).toBe("missing");
    expect(bridge.probes).toHaveLength(0);
    const html = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(html).toContain("Microsoft 未返回邮箱地址");
    c.dispose();
  });

  it("supports Receive-Only fallback when M365 organization disables SMTP AUTH", async () => {
    const { bridge, c } = setup();
    bridge.probeResult = {
      incoming: { ok: true, stage: "ready" },
      outgoing: {
        ok: false,
        stage: "auth",
        detail: "组织或邮箱策略禁用了 SMTP AUTH 发信",
        detail_code: "oauth_smtp_disabled",
      },
    };
    bridge.oauthStatusQueue = [
      {
        status: "authorized",
        flow_id: "oauth_flow_1",
        oauth_grant_id: "grant_m365_ro",
        provider: "microsoft",
        email: "alice@contoso.com",
        account_kind: "work_or_school",
        recommended_imap: {
          server: "outlook.office365.com",
          port: 993,
          security: "implicit",
        },
        recommended_smtp: {
          server: "smtp.office365.com",
          port: 587,
          security: "starttls",
        },
        expires_at: 1_900_000_600,
      },
    ];

    c.beginAccount(undefined, "microsoft_365");
    await c.startOAuth();
    await wait(30);

    // Normal save is blocked because outgoing is enabled and failed
    await c.saveAccount();
    expect(bridge.accountWrites).toHaveLength(0);

    const html = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(html).toContain("保存为仅收信");
    expect(html).toContain("SMTP AUTH");

    // 1-click Save as Receive-Only drops outgoing and saves with the same oauth_grant_id
    await c.saveReceiveOnly();
    expect(bridge.accountWrites).toHaveLength(1);
    expect(bridge.accountWrites[0].draft.outgoing).toBeNull();
    expect(bridge.accountWrites[0].oauth_grant_id).toBe("grant_m365_ro");
    expect(c.store.getSnapshot().editor).toBeNull();
    c.dispose();
  });
});

describe("OAuth2 cancel, expiry, errors, custom Client ID validation, and cleanup", () => {
  it("validates custom Client ID UUID before calling oauthStart and passes valid UUID through", async () => {
    expect(isValidUuid("305437cf-d1e2-42da-bb81-ac6eb5c4aa87")).toBe(true);
    expect(isValidUuid("not-a-uuid")).toBe(false);

    const { bridge, c } = setup();
    c.beginAccount(undefined, "outlook");
    c.setOAuthClientIdOverride("bad-client-id");
    expect(c.store.getSnapshot().wizard.oauth.clientIdError).toBeTruthy();

    await c.startOAuth();
    expect(bridge.oauthStarts).toHaveLength(0);

    c.setOAuthClientIdOverride("11111111-2222-3333-4444-555555555555");
    expect(c.store.getSnapshot().wizard.oauth.clientIdError).toBeNull();

    await c.startOAuth();
    expect(bridge.oauthStarts).toEqual([
      {
        provider: "microsoft",
        client_id_override: "11111111-2222-3333-4444-555555555555",
      },
    ]);
    c.dispose();
  });

  it("handles cancel, expiry, daemon error codes, and old-daemon unsupported cleanly", async () => {
    const { bridge, c } = setup();
    c.beginAccount(undefined, "outlook");

    // Cancel while pending
    await c.startOAuth();
    expect(c.store.getSnapshot().wizard.oauth.phase).toBe("pending");
    c.cancelOAuth();
    expect(bridge.oauthCancels).toEqual(["oauth_flow_1"]);
    expect(c.store.getSnapshot().wizard.oauth.phase).toBe("cancelled");

    // Expiry
    bridge.oauthStatusQueue = [{ status: "expired", flow_id: "oauth_flow_1" }];
    await c.startOAuth();
    await wait(30);
    expect(c.store.getSnapshot().wizard.oauth.phase).toBe("expired");

    // Provider error code (access_denied)
    bridge.oauthStatusQueue = [
      { status: "failed", flow_id: "oauth_flow_1", code: "access_denied" },
    ];
    await c.startOAuth();
    await wait(30);
    expect(c.store.getSnapshot().wizard.oauth).toMatchObject({
      phase: "failed",
      errorCode: "access_denied",
    });
    const deniedHtml = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(deniedHtml).toContain("拒绝或取消");

    // Old daemon unsupported error
    bridge.oauthStartError = new BridgeError({
      code: "failed",
      reason: "oauth_unsupported",
      message: "后台版本不支持 OAuth2 登录，请更新后台后重试。",
    });
    await c.startOAuth();
    expect(c.store.getSnapshot().wizard.oauth.phase).toBe("failed");
    expect(c.store.getSnapshot().wizard.oauth.errorMessage).toContain("OAuth2");
    c.dispose();
  });

  it("cancels active OAuth flow on provider switch, editor close, and dispose", async () => {
    const { bridge, c } = setup();
    c.beginAccount(undefined, "outlook");
    await c.startOAuth();
    c.chooseProvider("gmail");
    expect(bridge.oauthCancels).toEqual(["oauth_flow_1"]);

    c.chooseProvider("outlook");
    bridge.oauthStartResult = {
      flow_id: "oauth_flow_2",
      state: "pending",
      expires_at: 1_900_000_000,
    };
    await c.startOAuth();
    c.closeEditor();
    expect(bridge.oauthCancels).toEqual(["oauth_flow_1", "oauth_flow_2"]);

    c.beginAccount(undefined, "microsoft_365");
    bridge.oauthStartResult = {
      flow_id: "oauth_flow_3",
      state: "pending",
      expires_at: 1_900_000_000,
    };
    await c.startOAuth();
    c.dispose();
    expect(bridge.oauthCancels).toEqual([
      "oauth_flow_1",
      "oauth_flow_2",
      "oauth_flow_3",
    ]);
  });
});

describe("Existing OAuth2 account re-authorization", () => {
  it("renders 1-click Re-authorize with Microsoft on needs_credentials row, binds account_id + revision, handles mismatch, and updates without password", async () => {
    const { bridge, c } = setup();
    const expiredAccount = oauthProfile({
      runtime: {
        state: "needs_credentials",
        detail: "",
        detail_code: "oauth_reauth_required",
      },
    });
    c.store.patch({ profiles: [expiredAccount] });

    const rowHtml = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(rowHtml).toContain("使用 Microsoft 重新授权");
    expect(rowHtml).toContain("Microsoft 授权已过期或被撤销");

    // 1. Account mismatch during re-auth
    bridge.oauthStatusQueue = [
      { status: "failed", flow_id: "oauth_flow_1", code: "account_mismatch" },
    ];
    c.beginReauth(expiredAccount);
    await wait(30);
    expect(bridge.oauthStarts[0]).toEqual({
      provider: "microsoft",
      account_id: "acct_outlook_1",
      expected_revision: 4,
      email_hint: "alice@contoso.com",
    });
    expect(c.store.getSnapshot().wizard.oauth).toMatchObject({
      phase: "failed",
      errorCode: "account_mismatch",
    });
    const mismatchHtml = renderToStaticMarkup(createElement(Accounts, { controller: c }));
    expect(mismatchHtml).toContain("原绑定主体不一致");
    expect(mismatchHtml).not.toContain('type="password"');

    // 2. Successful re-auth + save updates credentials via oauth_grant_id
    bridge.oauthStatusQueue = [
      {
        status: "authorized",
        flow_id: "oauth_flow_1",
        oauth_grant_id: "grant_reauth_ok",
        provider: "microsoft",
        email: "alice@contoso.com",
        account_kind: "work_or_school",
        expires_at: 1_900_000_600,
      },
    ];
    await c.startOAuth();
    await wait(30);
    expect(c.store.getSnapshot().editor?.oauth_grant_id).toBe("grant_reauth_ok");
    expect(bridge.probes).toHaveLength(1);
    expect(bridge.probes[0]).toMatchObject({
      id: "acct_outlook_1",
      revision: 4,
      oauth_grant_id: "grant_reauth_ok",
    });

    await c.saveAccount();
    expect(bridge.accountWrites).toHaveLength(1);
    expect(bridge.accountWrites[0]).toMatchObject({
      id: "acct_outlook_1",
      revision: 4,
      oauth_grant_id: "grant_reauth_ok",
      secrets: {},
    });
    c.dispose();
  });
});
