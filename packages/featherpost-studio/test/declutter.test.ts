// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ContextMenuHost } from "../src/ContextMenu";
import { ReadingPane } from "../src/ReadingPane";
import { Workspace } from "../src/Workspace";
import { BridgeError } from "../src/bridge/errors";
import type { UiInboxRule, UiMessage } from "../src/bridge/types";
import { ComposeController } from "../src/compose/controller";
import { Host } from "../src/host/host";
import { MailboxController } from "../src/mailbox/controller";
import { DocumentController } from "../src/mailbox/document";
import {
  MutedThreadBanner,
  UnsubscribeBanner,
  UnsubscribeSheet,
} from "../src/mailbox/ReaderParts";
import { addressMenu, messageMenu } from "../src/menus";
import { SettingsController } from "../src/settings/controller";
import { Declutter } from "../src/settings/Declutter";
import { RuleEditorDialog } from "../src/settings/RuleEditorDialog";
import { StudioActionsContext } from "../src/studioActions";
import { StudioTooltipProvider } from "../src/ui";
import {
  FakeBridge,
  flush,
  folder,
  message,
  online,
  summary,
} from "./fakeBridge";

(
  globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; el: HTMLElement }> = [];

function mount(node: React.ReactElement) {
  const el = document.createElement("div");
  document.body.appendChild(el);
  const root = createRoot(el);
  act(() => {
    root.render(h(StudioTooltipProvider, null, node));
  });
  mounted.push({ root, el });
  return { root, el };
}

async function wait(ms = 30) {
  await act(async () => {
    await new Promise((r) => setTimeout(r, ms));
  });
}

function findButton(root: ParentNode, text: string): HTMLButtonElement | undefined {
  return [...root.querySelectorAll<HTMLButtonElement>("button")].find((btn) =>
    btn.textContent?.includes(text),
  );
}

afterEach(() => {
  while (mounted.length > 0) {
    const item = mounted.pop()!;
    act(() => {
      item.root.unmount();
    });
    item.el.remove();
  }
  applyEffectiveLocales([]);
  vi.restoreAllMocks();
});

describe("One-Click Unsubscribe UX (v0.6 P3-PR6)", () => {
  it("hides UnsubscribeBanner when detail.unsubscribe is absent, and shows host + sender hint when present", () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const onOpenSheet = vi.fn();

    const empty = mount(
      h(UnsubscribeBanner, {
        host,
        detail: message("INBOX", "1", { unsubscribe: null }),
        writable: true,
        onOpenSheet,
      }),
    );
    expect(empty.el.querySelector(".unsubscribe-banner")).toBeNull();

    const detail = message("INBOX", "2", {
      sender: "Weekly <news@lists.example.com>",
      unsubscribe: {
        kind: "one_click",
        target_host: "lists.example.com",
        url: "https://lists.example.com/unsub?id=42",
        unsubscribed_at: null,
        sender_unsubscribed_at: 1_760_000_000,
      },
    });
    const shown = mount(
      h(UnsubscribeBanner, {
        host,
        detail,
        writable: true,
        onOpenSheet,
      }),
    );
    const banner = shown.el.querySelector(".unsubscribe-banner");
    expect(banner?.textContent).toContain("lists.example.com");
    expect(banner?.textContent).toContain("曾于");
    const btn = findButton(shown.el, "退订");
    expect(btn).toBeDefined();
    expect(btn!.disabled).toBe(false);
    act(() => {
      btn!.click();
    });
    expect(onOpenSheet).toHaveBeenCalledTimes(1);
  });

  it("shows unsubscribed date and archives older mail from sender after preview confirmation", async () => {
    const bridge = new FakeBridge();
    bridge.backfillPreviewHook = async () => ({
      matched: 12,
      cap: 500,
      truncated: false,
    });
    bridge.backfillApplyHook = async () => ({
      matched: 12,
      queued: 12,
      unchanged: 0,
      remaining: 0,
      truncated: false,
      archive_unavailable: false,
    });
    const host = new Host(bridge);
    const onArchived = vi.fn();
    const detail = message("INBOX", "3", {
      sender: "Digest <digest@news.test>",
      unsubscribe: {
        kind: "one_click",
        target_host: "news.test",
        url: "https://news.test/unsub",
        unsubscribed_at: 1_760_000_000,
        sender_unsubscribed_at: 1_760_000_000,
      },
    });

    const view = mount(
      h(UnsubscribeBanner, {
        host,
        detail,
        writable: true,
        onOpenSheet: vi.fn(),
        onArchived,
      }),
    );
    expect(view.el.textContent).toContain("已于");
    expect(view.el.textContent).toContain("提交退订");

    const archiveOldBtn = findButton(view.el, "归档此发件人旧信")!;
    expect(archiveOldBtn).toBeDefined();
    await act(async () => {
      archiveOldBtn.click();
      await flush();
    });

    expect(bridge.backfillPreviews).toHaveLength(1);
    expect(bridge.backfillPreviews[0]).toMatchObject({
      account: "demo",
      match_kind: "sender",
      pattern: "digest@news.test",
      action: { type: "archive" },
    });
    expect(document.body.textContent).toContain("12");

    const confirmBtn = findButton(document.body, "归档")!;
    // Find the primary confirm button inside the sheet
    const sheetConfirm = [
      ...document.body.querySelectorAll<HTMLButtonElement>(".sheet .primary-button"),
    ][0]!;
    expect(confirmBtn).toBeDefined();
    await act(async () => {
      sheetConfirm.click();
      await flush();
    });

    expect(bridge.backfillApplies).toHaveLength(1);
    expect(onArchived).toHaveBeenCalledTimes(1);
  });

  it("handles one_click success, Cancel initial focus, and redirect_requires_browser inline fallback", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, vi.fn(), vi.fn());
    const detail: UiMessage = message("INBOX", "10", {
      unsubscribe: {
        kind: "one_click",
        target_host: "lists.example.com",
        url: "https://lists.example.com/u/10",
        unsubscribed_at: null,
        sender_unsubscribed_at: null,
      },
    });

    // 1. Default Cancel focus + success path
    const onUnsubscribed = vi.fn();
    const onClose = vi.fn();
    mount(
      h(UnsubscribeSheet, {
        host,
        detail,
        info: detail.unsubscribe!,
        composer,
        onUnsubscribed,
        onClose,
      }),
    );
    await wait(20);

    const cancelBtn = findButton(document.body, "取消")!;
    expect(document.activeElement).toBe(cancelBtn);

    const confirmBtn = findButton(document.body, "确认一键退订")!;
    await act(async () => {
      confirmBtn.click();
      await flush();
    });
    expect(bridge.unsubscribeCalls).toEqual([
      { identity: { account: "demo", folder: "INBOX", uid: "10" }, opts: undefined },
    ]);
    expect(onUnsubscribed).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    // Unmount first sheet before testing the fallback sheet
    while (mounted.length > 0) {
      const item = mounted.pop()!;
      act(() => item.root.unmount());
      item.el.remove();
    }

    // 2. redirect_requires_browser fallback to browser button
    bridge.unsubscribeCalls = [];
    bridge.unsubscribeHook = async (_id, opts) => {
      if (opts?.recordManual) {
        return {
          ok: true,
          mode: "manual",
          unsubscribed_at: 1_760_000_111,
          target_host: "lists.example.com",
        };
      }
      return {
        ok: false,
        mode: "one_click",
        reason: "redirect_requires_browser",
        target_host: "lists.example.com",
      };
    };

    const onUnsubFallback = vi.fn();
    const onCloseFallback = vi.fn();
    mount(
      h(UnsubscribeSheet, {
        host,
        detail,
        info: detail.unsubscribe!,
        composer,
        onUnsubscribed: onUnsubFallback,
        onClose: onCloseFallback,
      }),
    );
    await wait(20);

    await act(async () => {
      findButton(document.body, "确认一键退订")!.click();
      await flush();
    });

    expect(onCloseFallback).not.toHaveBeenCalled();
    expect(document.body.textContent).toContain("重定向");
    const browserFallbackBtn = findButton(document.body, "在浏览器中打开退订页面")!;
    expect(browserFallbackBtn).toBeDefined();

    await act(async () => {
      browserFallbackBtn.click();
      await flush();
    });

    expect(bridge.openedExternalUrls).toEqual(["https://lists.example.com/u/10"]);
    expect(bridge.unsubscribeCalls.at(-1)).toEqual({
      identity: { account: "demo", folder: "INBOX", uid: "10" },
      opts: { recordManual: true },
    });
    expect(onUnsubFallback).toHaveBeenCalledTimes(1);
    expect(onCloseFallback).toHaveBeenCalledTimes(1);
  });

  it("handles https mode by opening external browser and recording manual unsubscribe", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const composer = new ComposeController(bridge.compose, vi.fn(), vi.fn());
    const detail = message("INBOX", "11", {
      unsubscribe: {
        kind: "https",
        target_host: "promo.example.com",
        url: "https://promo.example.com/unsubscribe",
        unsubscribed_at: null,
        sender_unsubscribed_at: null,
      },
    });
    const onUnsubscribed = vi.fn();
    const onClose = vi.fn();

    mount(
      h(UnsubscribeSheet, {
        host,
        detail,
        info: detail.unsubscribe!,
        composer,
        onUnsubscribed,
        onClose,
      }),
    );
    await wait(20);

    await act(async () => {
      findButton(document.body, "在浏览器中打开退订页面")!.click();
      await flush();
    });

    expect(bridge.openedExternalUrls).toEqual(["https://promo.example.com/unsubscribe"]);
    expect(bridge.unsubscribeCalls).toEqual([
      {
        identity: { account: "demo", folder: "INBOX", uid: "11" },
        opts: { recordManual: true },
      },
    ]);
    expect(onUnsubscribed).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("handles mailto mode for send-capable account (prefilled draft) and receive-only account (copy + switch account)", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const navigated: string[] = [];
    const composer = new ComposeController(
      bridge.compose,
      (id) => navigated.push(id),
      (msg) => host.notify(msg),
    );
    composer.store.patch({
      online: true,
      senders: [
        {
          account: "demo",
          address: "me@example.test",
          label: "Demo",
          available: true,
          simple: false,
        },
      ],
    });

    const detail = message("INBOX", "12", {
      unsubscribe: {
        kind: "mailto",
        target_host: "lists.example.com",
        mailto: {
          to: "leave@lists.example.com",
          subject: "Unsubscribe",
          body: "Please remove me",
        },
        unsubscribed_at: null,
        sender_unsubscribed_at: null,
      },
    });

    // 1. Send-capable account creates prefilled draft cleanly
    const onUnsub1 = vi.fn();
    const onClose1 = vi.fn();
    mount(
      h(UnsubscribeSheet, {
        host,
        detail,
        info: detail.unsubscribe!,
        composer,
        onUnsubscribed: onUnsub1,
        onClose: onClose1,
      }),
    );
    await wait(20);

    await act(async () => {
      findButton(document.body, "创建退订草稿")!.click();
      await flush();
    });

    expect(navigated).toEqual(["maild.compose.workspace"]);
    const draft = composer.store.getSnapshot().draft!;
    expect(draft.account).toBe("demo");
    expect(draft.to).toEqual(["leave@lists.example.com"]);
    expect(draft.subject).toBe("Unsubscribe");
    expect(draft.body).toBe("Please remove me");
    expect(bridge.unsubscribeCalls.at(-1)?.opts).toEqual({ recordManual: true });
    expect(onUnsub1).toHaveBeenCalledTimes(1);

    // 2. Receive-only account degrades gracefully to Copy + Draft with another account
    while (mounted.length > 0) {
      const item = mounted.pop()!;
      act(() => item.root.unmount());
      item.el.remove();
    }
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });
    const composer2 = new ComposeController(
      bridge.compose,
      (id) => navigated.push(id),
      (msg) => host.notify(msg),
    );
    composer2.store.patch({
      online: true,
      senders: [
        {
          account: "other-acct",
          address: "other@example.test",
          label: "Other",
          available: true,
          simple: false,
        },
      ],
    });
    const receiveOnlyDetail = message("INBOX", "13", {
      account: "recv-only",
      unsubscribe: detail.unsubscribe,
    });
    const onUnsub2 = vi.fn();
    const onClose2 = vi.fn();
    mount(
      h(UnsubscribeSheet, {
        host,
        detail: receiveOnlyDetail,
        info: detail.unsubscribe!,
        composer: composer2,
        onUnsubscribed: onUnsub2,
        onClose: onClose2,
      }),
    );
    await wait(20);

    expect(document.body.textContent).toContain("当前收件账户未配置发信服务器");
    const copyBtn = findButton(document.body, "复制退订邮箱与主题")!;
    expect(copyBtn).toBeDefined();
    await act(async () => {
      copyBtn.click();
      await flush();
    });
    expect(writeText).toHaveBeenCalledWith(expect.stringContaining("leave@lists.example.com"));
    expect(writeText).toHaveBeenCalledWith(expect.stringContaining("Unsubscribe"));

    const switchBtn = findButton(document.body, "改用其他账户起草")!;
    expect(switchBtn).toBeDefined();
    await act(async () => {
      switchBtn.click();
      await flush();
    });
    expect(composer2.store.getSnapshot().draft?.account).toBe("other-acct");
    expect(onUnsub2).toHaveBeenCalledTimes(1);
    expect(onClose2).toHaveBeenCalledTimes(1);
  });
});

describe("Gmail-Style Mute Thread UX (v0.6 P3-PR6)", () => {
  it("renders MutedThreadBanner when thread_muted is true and unmutes on click", () => {
    const onUnmute = vi.fn();
    const unmutedView = mount(
      h(MutedThreadBanner, {
        detail: message("INBOX", "1", { thread_muted: false }),
        writable: true,
        onUnmute,
      }),
    );
    expect(unmutedView.el.querySelector(".muted-thread-banner")).toBeNull();

    const mutedView = mount(
      h(MutedThreadBanner, {
        detail: message("INBOX", "2", { thread_muted: true }),
        writable: true,
        onUnmute,
      }),
    );
    expect(mutedView.el.textContent).toContain("此会话已静音");
    const btn = findButton(mutedView.el, "取消静音")!;
    act(() => {
      btn.click();
    });
    expect(onUnmute).toHaveBeenCalledTimes(1);
  });

  it("renders row muted badge, toggles mute in messageMenu, and shows archive_unavailable toast", async () => {
    const bridge = new FakeBridge();
    bridge.muteHook = async (_id, muted) => ({
      ok: true,
      muted,
      thread_id: 77,
      muted_ref_count: muted ? 1 : 0,
      changed: true,
      archived: 0,
      archive_unavailable: muted,
    });
    const host = new Host(bridge);
    const controller = new MailboxController(bridge);
    const documents = new DocumentController(bridge);
    const composer = new ComposeController(bridge.compose, vi.fn(), vi.fn());

    const mutedRow = {
      ...summary("INBOX", "1", "Noisy thread"),
      thread_id: 77,
      thread_muted: true,
    };
    const normalRow = {
      ...summary("INBOX", "2", "Active thread"),
      thread_id: 88,
      thread_muted: false,
    };
    controller.store.patch({
      snapshot: online,
      rows: [mutedRow, normalRow],
      total: 2,
      selected: normalRow,
      selectedRow: normalRow,
      detail: message("INBOX", "2", { thread_id: 88, thread_muted: false }),
    });

    const workspace = mount(
      h(
        StudioActionsContext.Provider,
        { value: { search: vi.fn(), copy: vi.fn() } },
        h(
          ContextMenuHost,
          null,
          h(
            "div",
            null,
            h(Workspace, {
              host,
              controller,
              documents,
              composer,
              setup: vi.fn(),
            }),
          ),
        ),
      ),
    );
    await wait(20);

    // Row 1 shows muted badge, Row 2 does not
    const badges = workspace.el.querySelectorAll(".row-muted-badge");
    expect(badges.length).toBe(1);
    expect(badges[0]!.getAttribute("aria-label")).toBe("会话已静音");

    // messageMenu toggles Mute vs Unmute and includes Auto-declutter sender
    const toggleMuteSpy = vi.fn();
    const declutterSpy = vi.fn();
    const unmutedMenu = messageMenu(normalRow, {
      controller,
      reply: vi.fn(),
      copy: vi.fn(),
      findSender: vi.fn(),
      toggleMute: toggleMuteSpy,
      autoDeclutterSender: declutterSpy,
    });
    expect(unmutedMenu.some((e) => e.kind === "item" && e.label === "静音此会话")).toBe(true);
    expect(unmutedMenu.some((e) => e.kind === "item" && e.label === "自动整理此发件人…")).toBe(true);

    const mutedMenu = messageMenu(mutedRow, {
      controller,
      reply: vi.fn(),
      copy: vi.fn(),
      findSender: vi.fn(),
      toggleMute: toggleMuteSpy,
      autoDeclutterSender: declutterSpy,
    });
    expect(mutedMenu.some((e) => e.kind === "item" && e.label === "取消静音此会话")).toBe(true);

    // addressMenu includes Always archive this sender
    const addrEntries = addressMenu(
      "News <news@example.com>",
      {
        compose: vi.fn(),
        copy: vi.fn(),
        findSender: vi.fn(),
        autoArchiveSender: vi.fn(),
      },
      true,
    );
    expect(addrEntries.some((e) => e.kind === "item" && e.label === "以后自动归档此发件人…")).toBe(true);

    // Trigger mute through ReadingPane's More menu or controller + verify archive_unavailable toast
    const notifications: string[] = [];
    const unsubHost = host.state.subscribe(() => {
      const note = host.state.getSnapshot().toast;
      if (note) notifications.push(note);
    });
    try {
      const result = await controller.setThreadMuted(normalRow, true);
      expect(result?.archive_unavailable).toBe(true);
      expect(controller.state.detail?.thread_muted).toBe(true);

      // Re-run via ReadingPane's MutedThreadBanner Unmute button and verify toast
      await wait(10);
      expect(workspace.el.querySelector(".muted-thread-banner")).not.toBeNull();
      const unmuteBtn = findButton(workspace.el.querySelector(".muted-thread-banner")!, "取消静音")!;
      await act(async () => {
        unmuteBtn.click();
        await flush();
      });
      expect(controller.state.detail?.thread_muted).toBe(false);
      expect(notifications.some((n) => n.includes("已取消静音"))).toBe(true);

      // Now mute again via toggleThreadMute to assert archive_unavailable toast text
      const { toggleThreadMute } = await import("../src/declutter");
      await act(async () => {
        await toggleThreadMute(host, controller, normalRow, true);
      });
      expect(notifications.some((n) => n.includes("未配置归档文件夹"))).toBe(true);
    } finally {
      unsubHost();
      controller.stop();
      documents.stop();
    }
  });
});

describe("RuleEditorDialog & In-Place Quick Rules (v0.6 P3-PR6)", () => {
  it("defaults backfill checkbox to unchecked, shows live preview count, and only calls applyInboxRuleBackfill when checked", async () => {
    const bridge = new FakeBridge();
    bridge.backfillPreviewHook = async () => ({
      matched: 620,
      cap: 500,
      truncated: true,
    });
    bridge.backfillApplyHook = async () => ({
      matched: 620,
      queued: 500,
      unchanged: 0,
      remaining: 120,
      truncated: true,
      archive_unavailable: false,
    });
    const host = new Host(bridge);
    const onSaved = vi.fn();
    const onClose = vi.fn();

    mount(
      h(RuleEditorDialog, {
        host,
        accounts: [{ id: "demo", label: "Demo" }],
        preset: {
          account: "demo",
          match_kind: "sender",
          pattern: "news@example.com",
          action: { type: "archive" },
          preferArchive: true,
        },
        foldersByAccount: {
          demo: [folder("INBOX", "inbox"), folder("Archive", "archive"), folder("Receipts", "")],
        },
        onSaved,
        onClose,
      }),
    );

    // Wait for debounced preview (180ms)
    await wait(240);

    const checkbox = document.body.querySelector<HTMLButtonElement>(
      '[role="checkbox"]',
    )!;
    expect(checkbox).not.toBeNull();
    // MUST default to unchecked!
    expect(checkbox.getAttribute("aria-checked")).toBe("false");
    expect(document.body.textContent).toContain("620");
    expect(document.body.textContent).toContain("500");

    // Save WITHOUT checking backfill -> setInboxRules called, applyInboxRuleBackfill NOT called
    await act(async () => {
      findButton(document.body, "保存规则")!.click();
      await flush();
    });
    expect(bridge.setInboxRulesCalls).toHaveLength(1);
    expect(bridge.backfillApplies).toHaveLength(0);
    expect(onSaved).toHaveBeenCalledTimes(1);
    expect(onClose).toHaveBeenCalledTimes(1);

    // Mount again, check backfill, and save -> both setInboxRules and applyInboxRuleBackfill called
    while (mounted.length > 0) {
      const item = mounted.pop()!;
      act(() => item.root.unmount());
      item.el.remove();
    }
    bridge.setInboxRulesCalls = [];
    bridge.backfillApplies = [];
    const onSaved2 = vi.fn();
    mount(
      h(RuleEditorDialog, {
        host,
        accounts: [{ id: "demo", label: "Demo" }],
        preset: {
          account: "demo",
          match_kind: "sender",
          pattern: "promo@example.com",
          action: { type: "archive" },
          preferArchive: true,
        },
        foldersByAccount: {
          demo: [folder("INBOX", "inbox"), folder("Archive", "archive")],
        },
        onSaved: onSaved2,
        onClose: vi.fn(),
      }),
    );
    await wait(240);

    const checkbox2 = document.body.querySelector<HTMLButtonElement>(
      '[role="checkbox"]',
    )!;
    expect(checkbox2.getAttribute("aria-checked")).toBe("false");
    await act(async () => {
      checkbox2.click();
    });
    expect(checkbox2.getAttribute("aria-checked")).toBe("true");

    await act(async () => {
      findButton(document.body, "保存规则")!.click();
      await flush();
    });

    expect(bridge.setInboxRulesCalls).toHaveLength(1);
    expect(bridge.backfillApplies).toHaveLength(1);
    expect(bridge.backfillApplies[0]).toMatchObject({
      account: "demo",
      match_kind: "sender",
      pattern: "promo@example.com",
      action: { type: "archive" },
    });
  });

  it("falls back from Archive to MarkRead when account has no Archive folder and enforces single-account MoveToFolder", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);

    // 1. Account without Archive folder falls back to mark_read with subtle note
    mount(
      h(RuleEditorDialog, {
        host,
        accounts: [{ id: "demo", label: "Demo" }],
        preset: {
          account: "demo",
          match_kind: "sender",
          pattern: "alerts@example.com",
          action: { type: "archive" },
          preferArchive: true,
        },
        foldersByAccount: {
          demo: [folder("INBOX", "inbox"), folder("Receipts", "")],
        },
        onClose: vi.fn(),
      }),
    );
    await wait(30);
    expect(document.body.textContent).toContain("已默认改为「标为已读」");

    // 2. MoveToFolder with no accounts shows single-account requirement and refuses save
    while (mounted.length > 0) {
      const item = mounted.pop()!;
      act(() => item.root.unmount());
      item.el.remove();
    }
    mount(
      h(RuleEditorDialog, {
        host,
        accounts: [],
        preset: {
          account: "",
          match_kind: "domain",
          pattern: "shop.example.com",
          action: { type: "move_to_folder", folder: "" },
        },
        onClose: vi.fn(),
      }),
    );
    await wait(30);
    expect(document.body.textContent).toContain("必须选择单个账户");
    await act(async () => {
      findButton(document.body, "保存规则")!.click();
      await flush();
    });
    expect(bridge.setInboxRulesCalls).toHaveLength(0);
    expect(document.body.querySelector('[role="alert"]')?.textContent).toContain("必须选择单个账户");
  });
});

describe("Zero-Bloat Settings › Auto-Declutter (v0.6 P3-PR6)", () => {
  const seedRules: UiInboxRule[] = [
    {
      id: "r1",
      enabled: true,
      account: "demo",
      match_kind: "sender",
      pattern: "news@example.com",
      action: { type: "archive" },
    },
    {
      id: "r2",
      enabled: true,
      account: null,
      match_kind: "subject_contains",
      pattern: "invoice",
      action: { type: "mark_read" },
    },
  ];

  it("supports flat rules CRUD (toggle, reorder, edit, add, delete) with instant atomic saves and NO muted-threads section", async () => {
    const bridge = new FakeBridge();
    bridge.inboxRulesSnapshot = {
      revision: 3,
      rules: structuredClone(seedRules),
      persisted: true,
    };
    const host = new Host(bridge);
    host.state.patch({ snapshot: online });
    const settingsController = new SettingsController(bridge.settings);
    settingsController.store.patch({ online: true });

    const view = mount(
      h(Declutter, { host, controller: settingsController }),
    );
    await wait(30);
    // Resolve folder fetch for demo (no Archive folder -> inline warning!)
    if (bridge.folderRequests.length > 0) {
      await act(async () => {
        bridge.folderRequests[0]!.d.resolve([folder("INBOX", "inbox")]);
        await flush();
      });
    }

    // Verify zero-bloat: NO muted-threads list section, only ONE flat inbox-rules section
    expect(view.el.textContent).toContain("收件箱自动规则");
    expect(view.el.textContent).toContain("2 / 100");
    expect(view.el.textContent).not.toContain("已静音会话");
    expect(view.el.querySelectorAll(".declutter-rule-row").length).toBe(2);
    expect(view.el.textContent).toContain("此账户无归档文件夹");

    // 1. Toggle switch -> atomic setInboxRules with expectedRevision = 3
    const firstSwitch = view.el.querySelectorAll<HTMLButtonElement>('[role="switch"]')[0]!;
    await act(async () => {
      firstSwitch.click();
      await flush();
    });
    expect(bridge.setInboxRulesCalls).toHaveLength(1);
    expect(bridge.setInboxRulesCalls[0]!.expectedRevision).toBe(3);
    expect(bridge.setInboxRulesCalls[0]!.rules[0]!.enabled).toBe(false);

    // 2. Reorder down -> r2 becomes first, r1 becomes second, expectedRevision = 4
    const moveDownBtn = findButton(view.el.querySelectorAll(".declutter-rule-row")[0]!, "下移")!;
    await act(async () => {
      moveDownBtn.click();
      await flush();
    });
    expect(bridge.setInboxRulesCalls).toHaveLength(2);
    expect(bridge.setInboxRulesCalls[1]!.expectedRevision).toBe(4);
    expect(bridge.setInboxRulesCalls[1]!.rules.map((r) => r.id)).toEqual(["r2", "r1"]);

    // 3. Delete first row (r2) -> only r1 remains, expectedRevision = 5
    const deleteBtn = findButton(view.el.querySelectorAll(".declutter-rule-row")[0]!, "删除")!;
    await act(async () => {
      deleteBtn.click();
      await flush();
    });
    expect(bridge.setInboxRulesCalls).toHaveLength(3);
    expect(bridge.setInboxRulesCalls[2]!.expectedRevision).toBe(5);
    expect(bridge.setInboxRulesCalls[2]!.rules.map((r) => r.id)).toEqual(["r1"]);
    expect(view.el.querySelectorAll(".declutter-rule-row").length).toBe(1);

    // 4. Add rule via dialog -> appends and updates list
    await act(async () => {
      findButton(view.el, "添加规则")!.click();
      await flush();
    });
    const input = document.body.querySelector<HTMLInputElement>(".declutter-input")!;
    await act(async () => {
      const setter = Object.getOwnPropertyDescriptor(
        HTMLInputElement.prototype,
        "value",
      )!.set!;
      setter.call(input, "digest@blog.test");
      input.dispatchEvent(new Event("input", { bubbles: true }));
    });
    await act(async () => {
      findButton(document.body, "保存规则")!.click();
      await flush();
    });
    expect(view.el.querySelectorAll(".declutter-rule-row").length).toBe(2);
    expect(view.el.textContent).toContain("digest@blog.test");

    settingsController.dispose();
  });

  it("reloads latest rules and notifies cleanly on rules_conflict", async () => {
    const bridge = new FakeBridge();
    bridge.inboxRulesSnapshot = {
      revision: 1,
      rules: structuredClone(seedRules),
      persisted: true,
    };
    const host = new Host(bridge);
    host.state.patch({ snapshot: online });
    const settingsController = new SettingsController(bridge.settings);
    settingsController.store.patch({ online: true });

    const view = mount(
      h(Declutter, { host, controller: settingsController }),
    );
    await wait(30);

    // Simulate external edit bumping revision from 1 -> 5 before our write
    bridge.inboxRulesSnapshot = {
      revision: 5,
      rules: [
        ...structuredClone(seedRules),
        {
          id: "r3",
          enabled: true,
          account: null,
          match_kind: "domain",
          pattern: "external.test",
          action: { type: "mute_notify" },
        },
      ],
      persisted: true,
    };

    const deleteBtn = findButton(view.el.querySelectorAll(".declutter-rule-row")[0]!, "删除")!;
    await act(async () => {
      deleteBtn.click();
      await flush();
    });

    expect(view.el.textContent).toContain("规则已在别处更新");
    expect(view.el.querySelectorAll(".declutter-rule-row").length).toBe(3);
    expect(view.el.textContent).toContain("external.test");

    // Verify bridge error reason mapping works in English too
    expect(
      new BridgeError({
        code: "conflict",
        reason: "rules_conflict",
        message: "x",
      }).message,
    ).toBeTruthy();

    settingsController.dispose();
  });
});

describe("ReadingPane declutter integration (v0.6 P3-PR6)", () => {
  it("renders MutedThreadBanner and UnsubscribeBanner together in ReadingPane and opens UnsubscribeSheet", async () => {
    const bridge = new FakeBridge();
    const host = new Host(bridge);
    const controller = new MailboxController(bridge);
    const documents = new DocumentController(bridge);
    const composer = new ComposeController(bridge.compose, vi.fn(), vi.fn());

    const row = {
      ...summary("INBOX", "9", "Newsletter"),
      sender: "News <news@lists.example.com>",
      thread_id: 9,
      thread_muted: true,
    };
    const detail: UiMessage = message("INBOX", "9", {
      sender: "News <news@lists.example.com>",
      thread_id: 9,
      thread_muted: true,
      unsubscribe: {
        kind: "one_click",
        target_host: "lists.example.com",
        url: "https://lists.example.com/u/9",
        unsubscribed_at: null,
        sender_unsubscribed_at: null,
      },
    });
    controller.store.patch({
      snapshot: online,
      rows: [row],
      total: 1,
      selected: row,
      selectedRow: row,
      detail,
    });

    const view = mount(
      h(
        StudioActionsContext.Provider,
        { value: { search: vi.fn(), copy: vi.fn() } },
        h(
          ContextMenuHost,
          null,
          h(
            "div",
            null,
            h(ReadingPane, {
              host,
              controller,
              documents,
              composer,
            }),
          ),
        ),
      ),
    );
    await wait(20);

    expect(view.el.querySelector(".muted-thread-banner")).not.toBeNull();
    expect(view.el.querySelector(".unsubscribe-banner")).not.toBeNull();

    await act(async () => {
      findButton(view.el.querySelector(".unsubscribe-banner")!, "退订")!.click();
      await flush();
    });

    expect(document.body.textContent).toContain("确认退订");
    expect(document.body.textContent).toContain("https://lists.example.com/u/9");

    controller.stop();
    documents.stop();
  });
});
