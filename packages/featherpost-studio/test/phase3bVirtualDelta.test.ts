// @vitest-environment jsdom
import { act, createElement as h } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Workspace } from "../src/Workspace";
import { ContextMenuHost } from "../src/ContextMenu";
import { StudioActionsContext } from "../src/studioActions";
import { Host } from "../src/host/host";
import { ComposeController } from "../src/compose/controller";
import { DocumentController } from "../src/mailbox/document";
import {
  MAX_WINDOW_ROWS,
  MailboxController,
  PAGE_SIZE,
  messageKey,
} from "../src/mailbox/controller";
import {
  DEFAULT_GROUP_HEIGHT,
  DEFAULT_ROW_HEIGHT,
  MAX_MOUNTED_ROWS,
} from "../src/mailbox/virtualList";
import { groupedBridge } from "../src/groupQuery";
import type { UiPage, UiSummary, UiSummaryCursor } from "../src/bridge/types";
import type { MailboxQuery } from "../src/mailbox/types";
import { FakeBridge, flush, folder, online, summary } from "./fakeBridge";

(globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;

const mountedRoots: Array<{ root: Root; el: HTMLElement }> = [];
const cleanups: Array<() => void> = [];

function mountWorkspace(
  host: Host,
  controller: MailboxController,
  documents: DocumentController,
  composer: ComposeController,
) {
  const el = document.createElement("div");
  document.body.appendChild(el);
  const root = createRoot(el);
  act(() => {
    root.render(
      h(
        StudioActionsContext.Provider,
        { value: { search: () => {}, copy: () => {} } },
        h(ContextMenuHost, {
          selection: () => [],
          children: h(
            "div",
            { className: "studio" },
            h(Workspace, {
              host,
              controller,
              documents,
              composer,
              setup: () => {},
            }),
          ),
        }),
      ),
    );
  });
  mountedRoots.push({ root, el });
  return { root, container: el };
}

/**
 * 100,000 封邮件的虚拟 keyset 后端桩（不预先分配 100k 个对象，按需 O(limit) 切片生成），
 * 完整支持 `before` / `after` `(sort_at, id)` 游标与 `offset` 随机跳转。
 */
function createKeysetMailboxBackend(totalCount: number) {
  const baseSortAt = 1_750_000_000;
  const rowAt = (globalIndex: number): UiSummary => {
    // 故意制造每 5 封相同的 sort_at，验证 (sort_at, id) 稳定排序。
    const bucket = Math.floor(globalIndex / 5);
    const sortAt = baseSortAt - bucket * 60;
    return {
      ...summary("INBOX", String(totalCount - globalIndex), `Subject #${globalIndex}`),
      sender: `sender${globalIndex}@example.test`,
      snippet: `Snippet #${globalIndex}`,
      sort_at: sortAt,
      received_at: sortAt,
      date_at: sortAt,
      seen: globalIndex % 3 !== 0,
      flagged: globalIndex % 10 === 0,
    };
  };
  const cursorOf = (globalIndex: number): UiSummaryCursor => ({
    sort_at: rowAt(globalIndex).sort_at,
    id: totalCount - globalIndex,
  });

  const queryCalls: Array<{ query: MailboxQuery; offset: number }> = [];

  const handleQuery = async (query: MailboxQuery, offset: number): Promise<UiPage> => {
    queryCalls.push({ query: structuredClone(query), offset });
    const limit = query.limit ?? PAGE_SIZE;
    let start: number;
    let end: number;
    if (query.before) {
      // before.id = totalCount - idx -> 下一个更老行是 idx + 1
      const idx = totalCount - query.before.id;
      start = Math.max(0, Math.min(totalCount, idx + 1));
      end = Math.min(totalCount, start + limit);
    } else if (query.after) {
      // after.id = totalCount - idx -> 更靠前的行是 [idx - limit .. idx)
      const idx = totalCount - query.after.id;
      end = Math.max(0, Math.min(totalCount, idx));
      start = Math.max(0, end - limit);
    } else {
      start = Math.max(0, Math.min(totalCount, offset));
      end = Math.min(totalCount, start + limit);
    }
    const messages: UiSummary[] = [];
    for (let i = start; i < end; i++) {
      messages.push(rowAt(i));
    }
    const has_more = query.after ? start > 0 : end < totalCount;
    return {
      messages,
      total: totalCount,
      prev_cursor: messages.length ? cursorOf(start) : null,
      next_cursor: messages.length ? cursorOf(end - 1) : null,
      has_more,
    };
  };

  return { rowAt, cursorOf, queryCalls, handleQuery };
}

afterEach(() => {
  while (mountedRoots.length) {
    const item = mountedRoots.pop()!;
    act(() => item.root.unmount());
    item.el.remove();
  }
  while (cleanups.length) cleanups.pop()!();
  vi.useRealTimers();
  document.body.innerHTML = "";
});

describe("Phase 3'B: Bounded Virtual DOM List, A11y, Focus Survival & Keyset Delta", () => {
  it("caps mounted .message-row DOM nodes <= 40 and in-memory rows <= 1,000 across a 100,000-message mailbox", async () => {
    const TOTAL = 100_000;
    const backend = createKeysetMailboxBackend(TOTAL);
    const bridge = new FakeBridge();
    bridge.mailbox.query = backend.handleQuery;
    bridge.folders = async (account) => [{ ...folder("INBOX", "inbox", 5000), account }];

    const host = new Host(bridge);
    const controller = new MailboxController(bridge);
    const documents = new DocumentController(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    cleanups.push(() => {
      controller.stop();
      documents.stop();
      host.stop();
    });

    controller.acceptSnapshot(online);
    await flush();

    const { container } = mountWorkspace(host, controller, documents, composer);
    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    expect(scrollEl).not.toBeNull();
    Object.defineProperty(scrollEl, "clientHeight", { value: 600, configurable: true });

    const assertInvariants = (label: string) => {
      const mountedRows = container.querySelectorAll(".message-row");
      expect(mountedRows.length, `${label}: mounted DOM <= ${MAX_MOUNTED_ROWS}`).toBeGreaterThan(0);
      expect(mountedRows.length, `${label}: mounted DOM <= ${MAX_MOUNTED_ROWS}`).toBeLessThanOrEqual(
        MAX_MOUNTED_ROWS,
      );
      expect(
        controller.state.rows.length,
        `${label}: JS rows <= ${MAX_WINDOW_ROWS}`,
      ).toBeLessThanOrEqual(MAX_WINDOW_ROWS);
    };

    assertInvariants("initial top");

    // 连续通过 keyset `before` 向下加载 25 页（1,250 封），验证超过 1,000 时从顶部淘汰且使用游标。
    for (let page = 0; page < 25; page++) {
      await act(async () => {
        await controller.loadMore();
      });
      assertInvariants(`after loadMore page ${page + 2}`);
    }
    expect(controller.state.rows.length).toBeLessThanOrEqual(MAX_WINDOW_ROWS);
    expect(controller.state.windowStart).toBeGreaterThan(0);
    expect(backend.queryCalls.some((c) => c.query.before !== undefined)).toBe(true);

    // 通过 keyset `after` 向上翻回前页，验证双向有界窗口与尾部淘汰。
    const startBeforePrepend = controller.state.windowStart;
    await act(async () => {
      await controller.loadPrevious();
    });
    expect(controller.state.windowStart).toBeLessThan(startBeforePrepend);
    expect(controller.state.rows.length).toBeLessThanOrEqual(MAX_WINDOW_ROWS);
    expect(backend.queryCalls.some((c) => c.query.after !== undefined)).toBe(true);

    // 拖动滚动条直接跳到第 50,000 封与第 99,950 封，验证端到端滚动 DOM 始终 ≤ 40 且内存有界。
    for (const targetIndex of [200, 1_100, 50_000, 99_950, 0]) {
      await act(async () => {
        scrollEl.scrollTop = targetIndex * DEFAULT_ROW_HEIGHT;
        scrollEl.dispatchEvent(new Event("scroll"));
        await flush();
      });
      assertInvariants(`scroll to index ${targetIndex}`);
    }

    // 即使在极端高的视口（4,000px）下，DOM 节点也严格受 MAX_MOUNTED_ROWS = 40 硬封顶。
    Object.defineProperty(scrollEl, "clientHeight", { value: 4_000, configurable: true });
    await act(async () => {
      scrollEl.scrollTop = 10 * DEFAULT_ROW_HEIGHT;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    expect(container.querySelectorAll(".message-row").length).toBeLessThanOrEqual(MAX_MOUNTED_ROWS);
  });

  it("preserves ARIA list semantics (aria-setsize/aria-posinset), roving tabIndex, and never drops focus to document.body when focused row scrolls off-screen", async () => {
    const TOTAL = 100_000;
    const backend = createKeysetMailboxBackend(TOTAL);
    const bridge = new FakeBridge();
    bridge.mailbox.query = backend.handleQuery;
    bridge.folders = async (account) => [{ ...folder("INBOX", "inbox"), account }];

    const host = new Host(bridge);
    const controller = new MailboxController(bridge);
    const documents = new DocumentController(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    cleanups.push(() => {
      controller.stop();
      documents.stop();
      host.stop();
    });

    controller.acceptSnapshot(online);
    await flush();
    // 预加载 6 页（300 行）方便在内存窗口内滚动卸载并滚回。
    for (let i = 0; i < 5; i++) await controller.loadMore();

    const { container } = mountWorkspace(host, controller, documents, composer);
    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    Object.defineProperty(scrollEl, "clientHeight", { value: 600, configurable: true });

    const list = container.querySelector('[role="list"]');
    expect(list).not.toBeNull();
    const firstRow = container.querySelector<HTMLElement>('article[role="listitem"][data-index="0"]');
    expect(firstRow).not.toBeNull();
    expect(firstRow!.getAttribute("aria-setsize")).toBe(String(TOTAL));
    expect(firstRow!.getAttribute("aria-posinset")).toBe("1");

    // Roving tabIndex：同一时刻仅有一行位于 Tab 顺序中。
    const openButtons = Array.from(container.querySelectorAll<HTMLButtonElement>(".message-open"));
    expect(openButtons.filter((b) => b.tabIndex === 0)).toHaveLength(1);
    expect(openButtons.filter((b) => b.tabIndex === -1)).toHaveLength(openButtons.length - 1);

    // 聚焦第 #5 行的 .message-open 按钮。
    const row5Btn = container.querySelector<HTMLButtonElement>('[data-index="5"] .message-open')!;
    expect(row5Btn).not.toBeNull();
    act(() => {
      row5Btn.focus();
    });
    expect(document.activeElement).toBe(row5Btn);
    expect(row5Btn.tabIndex).toBe(0);

    // 滚动到第 #200 行，使第 #5 行从虚拟 DOM 卸载。
    await act(async () => {
      scrollEl.scrollTop = 200 * DEFAULT_ROW_HEIGHT;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });

    // 第 #5 行已卸载，且焦点绝不能掉到 document.body！
    expect(container.querySelector('[data-index="5"]')).toBeNull();
    expect(document.activeElement).not.toBe(document.body);
    expect(document.activeElement).toBe(scrollEl);
    const row200 = container.querySelector<HTMLElement>('article[role="listitem"][data-index="200"]');
    expect(row200).not.toBeNull();
    expect(row200!.getAttribute("aria-setsize")).toBe(String(TOTAL));
    expect(row200!.getAttribute("aria-posinset")).toBe("201");

    // 滚回顶部让第 #5 行重新挂载，焦点自动平滑恢复至第 #5 行按钮。
    await act(async () => {
      scrollEl.scrollTop = 0;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    const restoredRow5Btn = container.querySelector<HTMLButtonElement>('[data-index="5"] .message-open')!;
    expect(restoredRow5Btn).not.toBeNull();
    expect(document.activeElement).toBe(restoredRow5Btn);
  });

  it("supports data-index j/k navigation to unmounted rows and Shift+click range selection across unmounted virtual rows (#5..#200)", async () => {
    const TOTAL = 400;
    const backend = createKeysetMailboxBackend(TOTAL);
    const bridge = new FakeBridge();
    bridge.mailbox.query = backend.handleQuery;
    bridge.folders = async (account) => [{ ...folder("INBOX", "inbox"), account }];

    const host = new Host(bridge);
    const controller = new MailboxController(bridge);
    const documents = new DocumentController(bridge);
    const composer = new ComposeController(bridge.compose, () => {}, () => {});
    cleanups.push(() => {
      controller.stop();
      documents.stop();
      host.stop();
    });

    controller.acceptSnapshot(online);
    await flush();
    for (let i = 0; i < 5; i++) await controller.loadMore();
    expect(controller.state.rows).toHaveLength(300);

    const { container } = mountWorkspace(host, controller, documents, composer);
    const scrollEl = container.querySelector<HTMLDivElement>(".message-scroll")!;
    Object.defineProperty(scrollEl, "clientHeight", { value: 600, configurable: true });
    Object.defineProperty(scrollEl, "scrollHeight", {
      value: 300 * DEFAULT_ROW_HEIGHT + DEFAULT_GROUP_HEIGHT,
      configurable: true,
    });

    // 1. Shift+click 跨未挂载虚拟行范围选择：选中第 #5 行 -> 滚到第 #200 行（#5 卸载）-> Shift+click #200。
    const check5 = container.querySelector<HTMLButtonElement>('[data-index="5"] .row-check')!;
    expect(check5).not.toBeNull();
    act(() => {
      check5.click();
    });
    expect(controller.state.checked).toHaveLength(1);
    expect(controller.state.checked[0]!.uid).toBe(controller.state.rows[5]!.uid);

    await act(async () => {
      scrollEl.scrollTop = 200 * DEFAULT_ROW_HEIGHT;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    // 确认第 #5 行已从 DOM 卸载，第 #200 行已挂载。
    expect(container.querySelector('[data-index="5"]')).toBeNull();
    const check200 = container.querySelector<HTMLButtonElement>('[data-index="200"] .row-check')!;
    expect(check200).not.toBeNull();

    act(() => {
      check200.dispatchEvent(
        new MouseEvent("click", { bubbles: true, cancelable: true, shiftKey: true }),
      );
    });
    // 精确覆盖 [5..=200] 共 196 封邮件！
    expect(controller.state.checked).toHaveLength(196);
    const checkedKeys = new Set(controller.state.checked.map(messageKey));
    for (let i = 5; i <= 200; i++) {
      expect(checkedKeys.has(messageKey(controller.state.rows[i]!))).toBe(true);
    }
    expect(checkedKeys.has(messageKey(controller.state.rows[4]!))).toBe(false);
    expect(checkedKeys.has(messageKey(controller.state.rows[201]!))).toBe(false);

    // 2. j / k 跨未挂载行按数据索引导航：打开第 #0 行 -> 滚动到 #200（#0 卸载）-> 按 `j` 跳到 #1 并滚回可见区。
    act(() => {
      controller.selectMessage(controller.state.rows[0]!);
    });
    await act(async () => {
      scrollEl.scrollTop = 200 * DEFAULT_ROW_HEIGHT;
      scrollEl.dispatchEvent(new Event("scroll"));
      await flush();
    });
    expect(container.querySelector('[data-index="0"]')).toBeNull();

    // 清除复选框焦点以便全局 `j` 快捷键生效。
    act(() => {
      scrollEl.focus();
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "j", bubbles: true }));
    });
    expect(controller.state.selected?.uid).toBe(controller.state.rows[1]!.uid);
    // 按数据索引计算的滚动目标应将列表滚回顶部附近（第 #1 行所在位置）；
    // 在较慢 CI 环境下若两次导航间隔超过连按即时阈值，平滑滚动会经 rAF 动画完成。
    await vi.waitFor(
      () => {
        expect(scrollEl.scrollTop).toBeLessThan(200);
      },
      { timeout: 1_000 },
    );
  });

  it("coalesces {scope, rev} invalidations & stream/lagged without 20-page OFFSET storms, and preserves durable-receipt smart-view self-healing", async () => {
    vi.useFakeTimers();
    const TOTAL = 1_500;
    const storeRows = Array.from({ length: TOTAL }, (_, i) => ({
      ...summary("INBOX", String(TOTAL - i), `Mail ${i}`),
      sort_at: 100_000 - i,
      seen: i >= 100, // 前 100 封未读
      flagged: i < 50, // 前 50 封星标
    }));

    const queryCalls: Array<{ query: MailboxQuery; offset: number }> = [];
    const bridge = new FakeBridge();
    bridge.folders = async (account) => [{ ...folder("INBOX", "inbox", 100), account }];
    bridge.mailbox.query = async (query, offset) => {
      queryCalls.push({ query: structuredClone(query), offset });
      const filtered = storeRows.filter(
        (r) =>
          (query.seen === undefined || r.seen === query.seen) &&
          (query.flagged === undefined || r.flagged === query.flagged) &&
          (!query.query || r.subject.toLowerCase().includes(query.query.toLowerCase())),
      );
      const start = query.before
        ? filtered.findIndex((r) => Number(r.uid) === query.before!.id) + 1
        : offset;
      const limit = query.limit ?? PAGE_SIZE;
      const slice = filtered.slice(start, start + limit);
      return {
        messages: slice,
        total: filtered.length,
        prev_cursor: slice.length ? { sort_at: slice[0]!.sort_at, id: Number(slice[0]!.uid) } : null,
        next_cursor: slice.length
          ? { sort_at: slice.at(-1)!.sort_at, id: Number(slice.at(-1)!.uid) }
          : null,
        has_more: start + slice.length < filtered.length,
      };
    };
    bridge.mailbox.writeHook = async (req) => {
      if (req.action === "mark" && req.flag && req.value !== undefined) {
        for (const r of storeRows) {
          if (req.uids.includes(r.uid)) r[req.flag] = req.value;
        }
      }
      return {
        queued: req.uids.length,
        queued_uids: [...req.uids],
        unchanged_uids: [],
        missing_uids: [],
        mode: null,
      };
    };

    const controller = new MailboxController(bridge);
    cleanups.push(() => controller.stop());
    controller.acceptSnapshot(online);
    await vi.advanceTimersByTimeAsync(0);

    // 加载满 20 页（1,000 行）后，连发 10 条 `{scope, rev}` 失效提示。
    for (let i = 0; i < 19; i++) {
      await controller.loadMore();
    }
    expect(controller.state.rows).toHaveLength(1000);

    const callsBeforeBurst = queryCalls.length;
    for (let rev = 1; rev <= 10; rev++) {
      controller.acceptInvalidation({
        scope: "folder",
        account: "demo",
        folder: "INBOX",
        rev,
        lagged: false,
      });
    }
    await vi.advanceTimersByTimeAsync(150);
    // 10 条突发失效被合并为单次可见窗口刷新，且最多只拉取 2 页（彻底根除 20 页 OFFSET 风暴）！
    const burstCalls = queryCalls.slice(callsBeforeBurst);
    expect(burstCalls.length).toBeGreaterThanOrEqual(1);
    expect(burstCalls.length).toBeLessThanOrEqual(2);

    // 重复或更旧的 rev 被忽略。
    const callsAfterBurst = queryCalls.length;
    controller.acceptInvalidation({
      scope: "folder",
      account: "demo",
      folder: "INBOX",
      rev: 5,
      lagged: false,
    });
    await vi.advanceTimersByTimeAsync(200);
    expect(queryCalls.length).toBe(callsAfterBurst);

    // `stream/lagged` 强制触发可见窗口与文件夹对账。
    controller.acceptInvalidation({
      scope: "all",
      rev: 0,
      lagged: true,
    });
    await vi.advanceTimersByTimeAsync(150);
    expect(queryCalls.length).toBeGreaterThan(callsAfterBurst);

    // 智能视图自愈：切到 Unread，通过持久化回执标记已读 + 收到失效提示，列表严格对齐 daemon 状态（不在 JS 手算）。
    controller.selectSmart("unread");
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.state.total).toBe(100);
    await controller.perform({ action: "mark", flag: "seen", value: true }, [
      controller.state.rows[0]!,
    ]);
    await vi.advanceTimersByTimeAsync(0);
    expect(controller.state.total).toBe(99);

    // 远端变化：daemon 新增一封未读并推送 `{scope, rev}` -> Unread 智能视图自愈刷新为 100。
    storeRows[100]!.seen = false;
    controller.acceptInvalidation({
      scope: "folder",
      account: "demo",
      folder: "INBOX",
      rev: 11,
      lagged: false,
    });
    await vi.advanceTimersByTimeAsync(150);
    expect(controller.state.total).toBe(100);
  });

  it("uses single daemon RPC when bridge supports native multi-account accounts[] query", async () => {
    const original = new FakeBridge();
    const calls: MailboxQuery[] = [];
    Object.defineProperty(original.mailbox, "supportsMultiAccountQuery", {
      value: true,
      configurable: true,
    });
    original.mailbox.query = async (query) => {
      calls.push(structuredClone(query));
      return {
        messages: [
          { ...summary("INBOX", "1"), account: "a", sort_at: 200 },
          { ...summary("INBOX", "2"), account: "b", sort_at: 100 },
        ],
        total: 2,
      };
    };

    const page = await groupedBridge(original).mailbox.query(
      { accounts: ["a", "b", "a"], role: "inbox" },
      0,
    );
    expect(calls).toHaveLength(1);
    expect(calls[0]).toEqual({ accounts: ["a", "b"], role: "inbox" });
    expect(page.total).toBe(2);
    expect(page.messages.map((m) => m.account)).toEqual(["a", "b"]);
  });
});
