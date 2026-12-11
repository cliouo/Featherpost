// @vitest-environment jsdom
import { applyEffectiveLocales } from "@featherpost/i18n";
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";

import { ContextMenuHost } from "../src/ContextMenu";
import { ReadingPane } from "../src/ReadingPane";
import { BridgeError } from "../src/bridge/errors";
import type { MessageIdentity, UiAttachment, UiMessage } from "../src/bridge/types";
import { ComposeController } from "../src/compose/controller";
import { Host } from "../src/host/host";
import { MailboxController } from "../src/mailbox/controller";
import { DocumentController } from "../src/mailbox/document";
import { AttachmentStrip } from "../src/mailbox/ReaderParts";
import { StudioActionsContext } from "../src/studioActions";
import { StudioTooltipProvider } from "../src/ui";
import { FakeBridge, flush, folder, message, online, summary } from "./fakeBridge";

(
  globalThis as unknown as { IS_REACT_ACT_ENVIRONMENT: boolean }
).IS_REACT_ACT_ENVIRONMENT = true;

const mounted: Array<{ root: Root; el: HTMLElement }> = [];
const originalPlatformDescriptor = Object.getOwnPropertyDescriptor(
  Navigator.prototype,
  "platform",
);
const originalUserAgentDataDescriptor = Object.getOwnPropertyDescriptor(
  Navigator.prototype,
  "userAgentData",
);

function setNavigatorPlatform(platform: string) {
  Object.defineProperty(navigator, "userAgentData", {
    configurable: true,
    value: undefined,
  });
  Object.defineProperty(navigator, "platform", {
    configurable: true,
    value: platform,
  });
}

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

function attachment(extra: Partial<UiAttachment> = {}): UiAttachment {
  return {
    part_index: 2,
    filename: "report.pdf",
    mime_type: "application/pdf",
    content_id: "",
    inline: false,
    size: 4096,
    stored: true,
    ...extra,
  };
}

afterEach(() => {
  while (mounted.length > 0) {
    const item = mounted.pop()!;
    act(() => {
      item.root.unmount();
    });
    item.el.remove();
  }
  if (originalPlatformDescriptor) {
    Object.defineProperty(Navigator.prototype, "platform", originalPlatformDescriptor);
  }
  if (originalUserAgentDataDescriptor) {
    Object.defineProperty(
      Navigator.prototype,
      "userAgentData",
      originalUserAgentDataDescriptor,
    );
  } else {
    delete (navigator as unknown as Record<string, unknown>).userAgentData;
  }
  delete (navigator as unknown as Record<string, unknown>).platform;
  applyEffectiveLocales([]);
  vi.restoreAllMocks();
});

describe("AttachmentStrip Quick Look preview (P1-PR4)", () => {
  it("shows preview button on macOS for stored attachments only and hides it on non-macOS", () => {
    setNavigatorPlatform("MacIntel");
    const bridge = new FakeBridge();
    bridge.previewAttachment = vi.fn().mockResolvedValue("opened");

    const detail: UiMessage = message("INBOX", "1", {
      attachments: [
        attachment({ part_index: 2, filename: "report.pdf", stored: true }),
        attachment({ part_index: 3, filename: "pending.pdf", stored: false }),
      ],
    });

    const macMount = mount(
      h(AttachmentStrip, { bridge, detail, notify: vi.fn() }),
    );
    const macButtons = macMount.el.querySelectorAll(".attachment-preview-button");
    expect(macButtons.length).toBe(1);

    const cards = macMount.el.querySelectorAll<HTMLElement>(".attachment");
    expect(cards.length).toBe(2);
    expect(cards[0]!.getAttribute("tabindex")).toBe("0");
    expect(cards[0]!.getAttribute("role")).toBe("group");
    expect(cards[0]!.getAttribute("aria-label")).toBe("report.pdf");

    // Non-macOS hides preview button completely
    setNavigatorPlatform("Win32");
    const winMount = mount(
      h(AttachmentStrip, { bridge, detail, notify: vi.fn() }),
    );
    expect(winMount.el.querySelectorAll(".attachment-preview-button").length).toBe(0);

    // macOS without bridge.previewAttachment also hides button
    setNavigatorPlatform("MacIntel");
    const noPreviewBridge = new FakeBridge();
    const noBridgeMount = mount(
      h(AttachmentStrip, { bridge: noPreviewBridge, detail, notify: vi.fn() }),
    );
    expect(noBridgeMount.el.querySelectorAll(".attachment-preview-button").length).toBe(0);
  });

  it("triggers preview on button click and reports localized BridgeError reasons", async () => {
    setNavigatorPlatform("MacIntel");
    applyEffectiveLocales(["en"]);
    const bridge = new FakeBridge();
    const previewMock = vi
      .fn<(id: MessageIdentity, part: number) => Promise<"opened" | "closed">>()
      .mockResolvedValueOnce("opened")
      .mockRejectedValueOnce(
        new BridgeError({
          code: "invalid",
          reason: "preview_unsupported_type",
          message: "fallback",
        }),
      );
    bridge.previewAttachment = previewMock;
    const notify = vi.fn();
    const detail = message("INBOX", "1", {
      attachments: [attachment({ part_index: 4, filename: "notes.pdf", stored: true })],
    });

    const { el } = mount(h(AttachmentStrip, { bridge, detail, notify }));
    const btn = el.querySelector<HTMLButtonElement>(".attachment-preview-button")!;

    await act(async () => {
      btn.click();
      await flush();
    });
    expect(previewMock).toHaveBeenCalledWith(
      { account: "demo", folder: "INBOX", uid: "1" },
      4,
    );
    expect(notify).not.toHaveBeenCalled();

    await act(async () => {
      btn.click();
      await flush();
    });
    expect(notify).toHaveBeenCalledWith(
      "For security reasons, this file type can't be previewed. Save it to open.",
    );
  });

  it("handles Space on focused .attachment with preventDefault while ignoring Save button, modifiers, IME, and non-macOS", async () => {
    setNavigatorPlatform("MacIntel");
    const bridge = new FakeBridge();
    const previewMock = vi.fn().mockResolvedValue("opened");
    bridge.previewAttachment = previewMock;
    const detail = message("INBOX", "1", {
      attachments: [attachment({ part_index: 5, filename: "photo.png", stored: true })],
    });

    const { el } = mount(h(AttachmentStrip, { bridge, detail, notify: vi.fn() }));
    const card = el.querySelector<HTMLElement>(".attachment")!;
    const saveBtn = el.querySelector<HTMLButtonElement>(".attachment .text-button")!;

    // 1. Plain Space on focused card triggers preview & calls preventDefault
    let plainSpace!: KeyboardEvent;
    await act(async () => {
      card.focus();
      plainSpace = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        bubbles: true,
        cancelable: true,
      });
      card.dispatchEvent(plainSpace);
      await flush();
    });
    expect(plainSpace.defaultPrevented).toBe(true);
    expect(previewMock).toHaveBeenCalledTimes(1);
    expect(previewMock).toHaveBeenCalledWith(
      { account: "demo", folder: "INBOX", uid: "1" },
      5,
    );

    // 2. Space with modifier (Cmd+Space) is ignored
    await act(async () => {
      const modSpace = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        metaKey: true,
        bubbles: true,
        cancelable: true,
      });
      card.dispatchEvent(modSpace);
      await flush();
      expect(modSpace.defaultPrevented).toBe(false);
    });
    expect(previewMock).toHaveBeenCalledTimes(1);

    // 3. Space during IME composition is ignored
    await act(async () => {
      const imeSpace = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        isComposing: true,
        bubbles: true,
        cancelable: true,
      });
      card.dispatchEvent(imeSpace);
      await flush();
      expect(imeSpace.defaultPrevented).toBe(false);
    });
    expect(previewMock).toHaveBeenCalledTimes(1);

    // 4. Space when focused on Save button does NOT trigger preview
    await act(async () => {
      saveBtn.focus();
      const saveSpace = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        bubbles: true,
        cancelable: true,
      });
      saveBtn.dispatchEvent(saveSpace);
      await flush();
      expect(saveSpace.defaultPrevented).toBe(false);
    });
    expect(previewMock).toHaveBeenCalledTimes(1);

    // 5. Space on non-macOS does NOT trigger preview or preventDefault
    setNavigatorPlatform("Linux x86_64");
    const winMount = mount(h(AttachmentStrip, { bridge, detail, notify: vi.fn() }));
    const winCard = winMount.el.querySelector<HTMLElement>(".attachment")!;
    await act(async () => {
      const space = new KeyboardEvent("keydown", {
        key: " ",
        code: "Space",
        bubbles: true,
        cancelable: true,
      });
      winCard.dispatchEvent(space);
      await flush();
      expect(space.defaultPrevented).toBe(false);
    });
    expect(previewMock).toHaveBeenCalledTimes(1);
  });
});

describe("ReadingPane closes attachment preview on message switch / unmount only when triggered", () => {
  async function setupReadingPane() {
    setNavigatorPlatform("MacIntel");
    const bridge = new FakeBridge();
    const previewMock = vi.fn().mockResolvedValue("opened");
    const closeMock = vi.fn().mockResolvedValue(undefined);
    bridge.previewAttachment = previewMock;
    bridge.closeAttachmentPreview = closeMock;

    const host = new Host(bridge);
    host.state.patch({ snapshot: online });

    const row1 = summary("INBOX", "1", "First");
    const row2 = summary("INBOX", "2", "Second");
    const detail1 = message("INBOX", "1", {
      subject: "First",
      attachments: [attachment({ part_index: 2, filename: "first.pdf", stored: true })],
    });
    const detail2 = message("INBOX", "2", {
      subject: "Second",
      attachments: [attachment({ part_index: 2, filename: "second.pdf", stored: true })],
    });

    const documents = new DocumentController(bridge);
    const controller = new MailboxController(bridge);
    const composer = new ComposeController(
      bridge.compose,
      () => {},
      () => {},
    );

    controller.store.patch({
      snapshot: online,
      profiles: [],
      folders: [folder("INBOX", "inbox", 0)],
      rows: [row1, row2],
      total: 2,
      selectedRow: row1,
      detail: detail1,
      loadingDetail: false,
    });

    const { root, el } = mount(
      h(
        StudioActionsContext.Provider,
        {
          value: {
            copy: vi.fn(),
            search: vi.fn(),
          },
        },
        h(
          ContextMenuHost,
          null,
          h("div", null, h(ReadingPane, { host, controller, documents, composer })),
        ),
      ),
    );

    return {
      root,
      el,
      host,
      controller,
      row1,
      row2,
      detail1,
      detail2,
      previewMock,
      closeMock,
    };
  }

  it("does not call closeAttachmentPreview on message switch when preview was never triggered", async () => {
    const ctx = await setupReadingPane();
    act(() => {
      ctx.controller.store.patch({ selectedRow: ctx.row2, detail: ctx.detail2 });
    });
    await flush();
    expect(ctx.closeMock).not.toHaveBeenCalled();
    ctx.host.stop();
  });

  it("calls closeAttachmentPreview on message switch and on unmount after preview was triggered", async () => {
    const ctx = await setupReadingPane();
    const previewBtn = ctx.el.querySelector<HTMLButtonElement>(".attachment-preview-button")!;

    // Trigger preview on message 1
    await act(async () => {
      previewBtn.click();
      await flush();
    });
    expect(ctx.previewMock).toHaveBeenCalledTimes(1);
    expect(ctx.closeMock).not.toHaveBeenCalled();

    // Switch to message 2 → closes active preview once
    act(() => {
      ctx.controller.store.patch({ selectedRow: ctx.row2, detail: ctx.detail2 });
    });
    await flush();
    expect(ctx.closeMock).toHaveBeenCalledTimes(1);

    // Switch back to message 1 without previewing on message 2 → does NOT call close again
    act(() => {
      ctx.controller.store.patch({ selectedRow: ctx.row1, detail: ctx.detail1 });
    });
    await flush();
    expect(ctx.closeMock).toHaveBeenCalledTimes(1);

    // Trigger preview again, then unmount → closes preview
    const previewBtnAgain = ctx.el.querySelector<HTMLButtonElement>(
      ".attachment-preview-button",
    )!;
    await act(async () => {
      previewBtnAgain.click();
      await flush();
    });
    expect(ctx.previewMock).toHaveBeenCalledTimes(2);

    const idx = mounted.findIndex((m) => m.root === ctx.root);
    if (idx >= 0) mounted.splice(idx, 1);
    act(() => {
      ctx.root.unmount();
    });
    ctx.el.remove();
    await flush();
    expect(ctx.closeMock).toHaveBeenCalledTimes(2);

    ctx.host.stop();
  });
});
