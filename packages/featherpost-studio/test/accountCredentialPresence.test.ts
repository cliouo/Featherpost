// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { m } from "@featherpost/i18n/messages";
import { act, createElement as h, type ReactNode } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeAll, describe, expect, it } from "vitest";

import {
  AccountMore,
  Accounts,
  accountAlertText,
  accountState,
  incomingCredentialPresence,
  incomingCredentialStatusText,
  isUnverifiedCredentialState,
  needsRepair,
} from "../src/settings/Accounts";
import { SettingsController } from "../src/settings/controller";
import type { AccountProfile } from "../src/settings/types";
import { closeAllPopovers } from "../src/ui";
import { online } from "./fakeBridge";
import { FakeSettings, account } from "./fakeSettings";

(globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const CJK = /[㐀-鿿豈-﫿　-〿＀-￯]/;

beforeAll(() => {
  if (typeof globalThis.ResizeObserver === "undefined") {
    globalThis.ResizeObserver = class ResizeObserver {
      observe() {}
      unobserve() {}
      disconnect() {}
    };
  }
  if (typeof globalThis.PointerEvent === "undefined") {
    class PolyfillPointerEvent extends MouseEvent {
      readonly pointerId: number;
      readonly pointerType: string;
      constructor(type: string, params: PointerEventInit = {}) {
        super(type, params);
        this.pointerId = params.pointerId ?? 1;
        this.pointerType = params.pointerType ?? "mouse";
      }
    }
    globalThis.PointerEvent = PolyfillPointerEvent as unknown as typeof PointerEvent;
  }
  if (!Element.prototype.hasPointerCapture) {
    Element.prototype.hasPointerCapture = () => false;
  }
  if (!Element.prototype.setPointerCapture) {
    Element.prototype.setPointerCapture = () => {};
  }
  if (!Element.prototype.releasePointerCapture) {
    Element.prototype.releasePointerCapture = () => {};
  }
  if (!Element.prototype.scrollIntoView) {
    Element.prototype.scrollIntoView = () => {};
  }
});

const mountedRoots: Array<{ root: Root; container: HTMLElement }> = [];
const activeControllers: SettingsController[] = [];

function trackController(bridge = new FakeSettings()): {
  bridge: FakeSettings;
  controller: SettingsController;
} {
  const controller = new SettingsController(bridge);
  controller.connection(online);
  activeControllers.push(controller);
  return { bridge, controller };
}

function mount(node: ReactNode) {
  const container = document.createElement("div");
  document.body.appendChild(container);
  const root = createRoot(container);
  act(() => {
    root.render(node);
  });
  mountedRoots.push({ root, container });
  return {
    container,
    rerender(next: ReactNode) {
      act(() => {
        root.render(next);
      });
    },
  };
}

function flushTimers() {
  return act(async () => {
    await new Promise((resolve) => setTimeout(resolve, 0));
  });
}

function openAccountMore(container: HTMLElement) {
  const trigger = container.querySelector<HTMLButtonElement>(".account-more > button")!;
  expect(trigger).not.toBeNull();
  act(() => {
    trigger.dispatchEvent(
      new PointerEvent("pointerdown", {
        bubbles: true,
        cancelable: true,
        button: 0,
        pointerType: "mouse",
      }),
    );
  });
}

function oauthAccount(overrides?: Partial<AccountProfile>): AccountProfile {
  return {
    ...account(),
    id: "acct-oauth",
    display_name: "OAuth Mail",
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
    ...overrides,
  };
}

afterEach(() => {
  while (mountedRoots.length) {
    const entry = mountedRoots.pop()!;
    act(() => {
      entry.root.unmount();
    });
    entry.container.remove();
  }
  while (activeControllers.length) {
    activeControllers.pop()!.dispose();
  }
  closeAllPopovers();
  applyEffectiveLocales([]);
  document.body.innerHTML = "";
});

describe("tri-state credential presence (saved / missing / unknown)", () => {
  it.each(["zh-CN", "en"] as const)(
    "normalizes and renders saved, missing, and unknown distinctly in AccountMore (%s)",
    async (locale) => {
      applyEffectiveLocales([locale]);
      expect(incomingCredentialPresence("saved")).toBe("saved");
      expect(incomingCredentialPresence("missing")).toBe("missing");
      expect(incomingCredentialPresence("unknown")).toBe("unknown");
      expect(incomingCredentialPresence(undefined)).toBe("unknown");
      expect(incomingCredentialPresence("future_value")).toBe("unknown");

      const savedText = incomingCredentialStatusText("saved");
      const missingText = incomingCredentialStatusText("missing");
      const unknownText = incomingCredentialStatusText("unknown");
      expect(new Set([savedText, missingText, unknownText]).size).toBe(3);
      if (locale === "en") {
        expect(savedText).not.toMatch(CJK);
        expect(missingText).not.toMatch(CJK);
        expect(unknownText).not.toMatch(CJK);
      }

      const { controller } = trackController();
      for (const [presence, expected] of [
        ["saved", savedText],
        ["missing", missingText],
        ["unknown", unknownText],
      ] as const) {
        const profile: AccountProfile = {
          ...account(),
          credentials: { incoming: presence, outgoing: "shared" },
        };
        const view = mount(h(AccountMore, { profile, controller }));
        openAccountMore(view.container);
        await flushTimers();

        const panel = document.body.querySelector<HTMLElement>(".account-more-panel")!;
        expect(panel).not.toBeNull();
        const statusEl = panel.querySelector<HTMLElement>("[data-credential-presence]")!;
        expect(statusEl).not.toBeNull();
        expect(statusEl.getAttribute("data-credential-presence")).toBe(presence);
        expect(statusEl.textContent).toBe(expected);
        if (presence === "unknown") {
          expect(panel.textContent).not.toContain(missingText);
          expect(panel.textContent).not.toContain(savedText);
        }

        act(() => {
          closeAllPopovers();
        });
        await flushTimers();
      }
    },
  );

  it("renders unknown distinctly on the account row without missing-credential alert or update CTA", () => {
    applyEffectiveLocales(["en"]);
    const { controller } = trackController();
    const savedProfile: AccountProfile = {
      ...account(),
      id: "acct-saved",
      display_name: "Saved Mailbox",
      credentials: { incoming: "saved", outgoing: "shared" },
      runtime: { state: "online", detail: "" },
    };
    const unknownConnecting: AccountProfile = {
      ...account(),
      id: "acct-unknown-connecting",
      display_name: "Warming Mailbox",
      credentials: { incoming: "unknown", outgoing: "shared" },
      runtime: { state: "connecting", detail: "" },
    };
    const unknownUnverifiedNeedsCreds: AccountProfile = {
      ...account(),
      id: "acct-unknown-unverified",
      display_name: "Unverified Mailbox",
      credentials: { incoming: "unknown", outgoing: "shared" },
      runtime: { state: "needs_credentials", detail: "" },
    };
    const missingProfile: AccountProfile = {
      ...account(),
      id: "acct-missing",
      display_name: "Missing Mailbox",
      credentials: { incoming: "missing", outgoing: "shared" },
      runtime: { state: "needs_credentials", detail: "" },
    };

    expect(isUnverifiedCredentialState(unknownUnverifiedNeedsCreds)).toBe(true);
    expect(needsRepair(unknownUnverifiedNeedsCreds)).toBe(false);
    expect(accountState(unknownUnverifiedNeedsCreds)).toBe(m.studio_account_credentials_checking());
    expect(needsRepair(missingProfile)).toBe(true);
    expect(accountState(missingProfile)).toBe(m.studio_account_state_needs_credentials());

    controller.store.patch({
      profiles: [
        savedProfile,
        unknownConnecting,
        unknownUnverifiedNeedsCreds,
        missingProfile,
      ],
    });
    const { container } = mount(h(Accounts, { controller }));
    const rows = [...container.querySelectorAll<HTMLElement>("article.studio-account")];
    expect(rows).toHaveLength(4);

    // 1. Saved row: clean Connected state, no checking indicator, no alert.
    const [savedRow, warmingRow, unverifiedRow, missingRow] = rows;
    expect(savedRow.querySelector(".account-alert")).toBeNull();
    expect(savedRow.querySelector(".account-credential-status")).toBeNull();
    expect(savedRow.querySelector(".studio-account-state")?.textContent).toBe(
      m.studio_account_state_online(),
    );
    expect(savedRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_manage(),
    );

    // 2. Unknown + connecting: neutral checking indicator, NO missing alert or update CTA.
    const warmingIndicator = warmingRow.querySelector<HTMLElement>(".account-credential-status")!;
    expect(warmingIndicator).not.toBeNull();
    expect(warmingIndicator.getAttribute("data-credential-presence")).toBe("unknown");
    expect(warmingIndicator.getAttribute("role")).toBeNull();
    expect(warmingIndicator.textContent).toBe(m.studio_account_credentials_checking());
    expect(warmingRow.querySelector(".account-alert")).toBeNull();
    expect(warmingRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_manage(),
    );
    expect(warmingRow.textContent).not.toContain(m.studio_account_update_credentials());
    expect(warmingRow.textContent).not.toContain(m.studio_account_alert_credentials());

    // 3. Unknown + unverified needs_credentials: neutral muted dot & checking label, NO red alert/CTA.
    expect(unverifiedRow.querySelector(".account-alert")).toBeNull();
    expect(unverifiedRow.querySelector(".account-credential-status")).toBeNull();
    const unverifiedState = unverifiedRow.querySelector<HTMLElement>(".studio-account-state")!;
    expect(unverifiedState.getAttribute("data-credential-presence")).toBe("unknown");
    expect(unverifiedState.textContent).toBe(m.studio_account_credentials_checking());
    expect(unverifiedState.querySelector(".status-dot.muted")).not.toBeNull();
    expect(unverifiedState.querySelector(".status-dot.warn")).toBeNull();
    expect(unverifiedRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_manage(),
    );
    expect(unverifiedRow.textContent).not.toContain(m.studio_account_update_credentials());

    // 4. Missing + needs_credentials: red alert, warn dot, and Update credentials CTA intact.
    expect(missingRow.querySelector(".account-alert")?.textContent).toContain(
      m.studio_account_alert_credentials(),
    );
    expect(missingRow.querySelector(".account-credential-status")).toBeNull();
    expect(missingRow.querySelector(".studio-account-state .status-dot.warn")).not.toBeNull();
    expect(missingRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_update_credentials(),
    );
  });

  it("re-renders cleanly on live transitions from unknown -> saved and unknown -> missing", async () => {
    const bridge = new FakeSettings();
    bridge.profileRows = [
      {
        ...account(),
        id: "acct-live-saved",
        display_name: "Alpha",
        credentials: { incoming: "unknown", outgoing: "shared" },
        runtime: { state: "connecting", detail: "" },
      },
      {
        ...account(),
        id: "acct-live-missing",
        display_name: "Beta",
        credentials: { incoming: "unknown", outgoing: "shared" },
        runtime: { state: "needs_credentials", detail: "" },
      },
    ];
    const { controller } = trackController(bridge);
    await act(async () => {
      await controller.load();
    });

    const { container } = mount(h(Accounts, { controller }));

    // Initial unknown state on both rows.
    let [alphaRow, betaRow] = [
      ...container.querySelectorAll<HTMLElement>("article.studio-account"),
    ];
    expect(alphaRow.querySelector('[data-credential-presence="unknown"]')?.textContent).toBe(
      m.studio_account_credentials_checking(),
    );
    expect(alphaRow.querySelector(".account-alert")).toBeNull();
    expect(betaRow.querySelector(".account-alert")).toBeNull();
    expect(betaRow.querySelector(".studio-account-state .status-dot.muted")).not.toBeNull();
    expect(betaRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_manage(),
    );

    // Open Alpha's AccountMore menu while still unknown -> shows checking copy, not missing.
    openAccountMore(alphaRow);
    await flushTimers();
    let meta = document.body.querySelector<HTMLElement>(
      ".account-more-panel [data-credential-presence]",
    )!;
    expect(meta.getAttribute("data-credential-presence")).toBe("unknown");
    expect(meta.textContent).toBe(m.studio_account_credentials_unknown());
    expect(meta.textContent).not.toBe(m.studio_account_credentials_missing());

    // Live refresh resolves Alpha: unknown -> saved (online) and Beta: unknown -> missing (needs_credentials).
    bridge.profileRows = [
      {
        ...bridge.profileRows[0]!,
        credentials: { incoming: "saved", outgoing: "shared" },
        runtime: { state: "online", detail: "" },
      },
      {
        ...bridge.profileRows[1]!,
        credentials: { incoming: "missing", outgoing: "shared" },
        runtime: { state: "needs_credentials", detail: "" },
      },
    ];
    await act(async () => {
      await controller.load();
    });
    await flushTimers();

    // Open menu on Alpha updates live in place from unknown -> saved.
    meta = document.body.querySelector<HTMLElement>(
      ".account-more-panel [data-credential-presence]",
    )!;
    expect(meta.getAttribute("data-credential-presence")).toBe("saved");
    expect(meta.textContent).toBe(m.studio_account_credentials_saved());
    act(() => {
      closeAllPopovers();
    });
    await flushTimers();

    [alphaRow, betaRow] = [
      ...container.querySelectorAll<HTMLElement>("article.studio-account"),
    ];

    // Alpha is now saved + online with no checking indicator or warning.
    expect(alphaRow.querySelector(".account-credential-status")).toBeNull();
    expect(alphaRow.querySelector(".account-alert")).toBeNull();
    expect(alphaRow.querySelector(".studio-account-state")?.textContent).toBe(
      m.studio_account_state_online(),
    );
    expect(alphaRow.querySelector(".studio-account-state .status-dot.warn")).toBeNull();
    expect(alphaRow.querySelector(".studio-account-state .status-dot.muted")).toBeNull();

    // Beta is now missing + needs_credentials with warning banner and Update credentials CTA.
    expect(betaRow.querySelector(".account-alert")?.textContent).toContain(
      m.studio_account_alert_credentials(),
    );
    expect(betaRow.querySelector(".studio-account-state .status-dot.warn")).not.toBeNull();
    expect(betaRow.querySelector(".studio-account-manage")?.textContent).toContain(
      m.studio_account_update_credentials(),
    );

    // Open Beta's AccountMore menu -> shows missing copy.
    openAccountMore(betaRow);
    await flushTimers();
    meta = document.body.querySelector<HTMLElement>(
      ".account-more-panel [data-credential-presence]",
    )!;
    expect(meta.getAttribute("data-credential-presence")).toBe("missing");
    expect(meta.textContent).toBe(m.studio_account_credentials_missing());
  });

  it("updates SecretInput placeholder across unknown -> saved / missing and preserves shared outgoing prompt", () => {
    applyEffectiveLocales(["en"]);
    const { controller } = trackController();
    const separateAccount: AccountProfile = {
      ...account(),
      outgoing: { ...account().outgoing!, credential: "separate" },
      credentials: { incoming: "unknown", outgoing: "unknown" },
    };
    controller.store.patch({ profiles: [separateAccount] });
    controller.beginAccount(separateAccount);

    const { container } = mount(h(Accounts, { controller }));
    const passwordInputs = () =>
      [...container.querySelectorAll<HTMLInputElement>('input[type="password"]')];

    expect(passwordInputs()).toHaveLength(2);
    expect(passwordInputs()[0]!.placeholder).toBe(m.studio_account_secret_checking());
    expect(passwordInputs()[1]!.placeholder).toBe(m.studio_account_secret_checking());

    // Live update: incoming -> saved, outgoing -> missing.
    act(() => {
      controller.store.patch({
        profiles: [
          {
            ...separateAccount,
            credentials: { incoming: "saved", outgoing: "missing" },
          },
        ],
      });
    });
    expect(passwordInputs()[0]!.placeholder).toBe(m.studio_account_secret_keep());
    expect(passwordInputs()[1]!.placeholder).toBe(
      m.studio_account_secret_enter({ label: m.studio_account_outgoing_password() }),
    );

    // When an existing account originally shared outgoing credentials ("shared"),
    // switching outgoing to separate in the editor prompts to enter the outgoing password.
    act(() => {
      controller.store.patch({
        profiles: [
          {
            ...separateAccount,
            credentials: { incoming: "saved", outgoing: "shared" },
          },
        ],
      });
    });
    expect(passwordInputs()[1]!.placeholder).toBe(
      m.studio_account_secret_enter({ label: m.studio_account_outgoing_password() }),
    );
  });

  it.each(["zh-CN", "en"] as const)(
    "formats keychain locked / user-canceled / auth-denied (credential_locked) gracefully without false server/OAuth blame (%s)",
    (locale) => {
      applyEffectiveLocales([locale]);
      const { controller } = trackController();
      const lockedImap: AccountProfile = {
        ...account(),
        id: "acct-imap-locked",
        display_name: "IMAP Locked",
        credentials: { incoming: "saved", outgoing: "shared" },
        runtime: {
          state: "error",
          detail: "",
          detail_code: "credential_locked",
        },
      };
      const lockedOAuth = oauthAccount({
        id: "acct-oauth-locked",
        display_name: "OAuth Locked",
        credentials: { incoming: "unknown", outgoing: "shared" },
        runtime: {
          state: "needs_credentials",
          detail: "",
          detail_code: "credential_locked",
        },
      });
      const revokedOAuth = oauthAccount({
        id: "acct-oauth-revoked",
        display_name: "OAuth Revoked",
        credentials: { incoming: "saved", outgoing: "shared" },
        runtime: {
          state: "needs_credentials",
          detail: "",
          detail_code: "oauth_reauth_required",
        },
      });

      expect(accountAlertText(lockedImap, false)).toBe(m.studio_account_alert_keychain_access());
      expect(accountAlertText(lockedOAuth, true)).toBe(m.studio_account_alert_keychain_access());
      expect(accountAlertText(revokedOAuth, true)).toBe(m.studio_account_alert_oauth_reauth());

      controller.store.patch({ profiles: [lockedImap, lockedOAuth, revokedOAuth] });
      const { container } = mount(h(Accounts, { controller }));
      const [imapRow, oauthLockedRow, oauthRevokedRow] = [
        ...container.querySelectorAll<HTMLElement>("article.studio-account"),
      ];

      expect(imapRow.querySelector(".account-alert")?.textContent).toContain(
        m.studio_account_alert_keychain_access(),
      );
      expect(imapRow.querySelector(".account-alert")?.textContent).toContain(
        m.common_account_detail_credential_locked(),
      );
      expect(imapRow.textContent).not.toContain(m.studio_account_alert_error());

      expect(oauthLockedRow.querySelector(".account-alert")?.textContent).toContain(
        m.studio_account_alert_keychain_access(),
      );
      expect(oauthLockedRow.textContent).not.toContain(m.studio_account_alert_oauth_reauth());
      expect(oauthLockedRow.querySelector(".studio-account-reauth")).toBeNull();

      // Genuine OAuth revocation keeps its alert copy and 1-click re-authorize CTA intact.
      expect(oauthRevokedRow.querySelector(".account-alert")?.textContent).toContain(
        m.studio_account_alert_oauth_reauth(),
      );
      expect(oauthRevokedRow.querySelector(".studio-account-reauth")).not.toBeNull();

      if (locale === "en") {
        expect(container.textContent).not.toMatch(CJK);
      }
    },
  );
});
