import { afterEach, expect, it } from "vitest";
import { applyEffectiveLocales } from "@featherpost/i18n";
import { MailboxController, queryOf, scopeTitle } from "../src/mailbox/controller";
import {
  applySearchQuery,
  filterUnread,
  searchMail,
  scopeContext,
  folderTree,
  folderNavigationLabels,
  matchingFolderNames,
  selectedFolder,
} from "../src/navigation";
import { FakeBridge, online, folder, summary, flush } from "./fakeBridge";

const controllers: MailboxController[] = [];
it("identifies a unified message's real folder without changing its search/list scope", () => {
  const scope = { kind: "search" as const, query: { query: "Account 17" } };
  const row = { account: "qa17", folder: "QA Projects" };
  expect(selectedFolder(scope, "qa17", "QA Projects", row)).toBe(true);
  expect(selectedFolder(scope, "qa17", "INBOX", row)).toBe(false);
  expect(selectedFolder(scope, "other", "QA Projects", row)).toBe(false);
  expect(selectedFolder(scope, "qa17", "QA Projects")).toBe(false);
  expect(
    selectedFolder(scope, "qa17", "INBOX", { ...row, folder: "INBOX" }),
  ).toBe(true);
  expect(scope).toEqual({ kind: "search", query: { query: "Account 17" } });
});
afterEach(() => controllers.splice(0).forEach((c) => c.stop()));
async function ready(folders = [folder("INBOX", "inbox", 12), folder("Archive", "archive")]) {
  const bridge = new FakeBridge();
  const query = bridge.mailbox.query.bind(bridge.mailbox);
  bridge.mailbox.query = (q, offset) => {
    if (q.search && q.role !== undefined)
      throw new Error(
        "Native bridge: full-text search does not accept list role filters",
      );
    return query(q, offset);
  };
  const controller = new MailboxController(bridge);
  controllers.push(controller);
  controller.acceptSnapshot(online);
  bridge.folderRequests.forEach((r) =>
    r.d.resolve(folders),
  );
  bridge.mailbox.queries[0]!.d.resolve({
    messages: [summary("INBOX", "read")],
    total: 1,
  });
  await flush();
  return { bridge, controller };
}

it.each([
  {
    folders: [
      { ...folder("Nested/INBOX", "inbox"), is_primary: false },
      { ...folder("Posteingang", "inbox"), is_primary: true },
    ],
    expected: "Posteingang",
  },
  {
    folders: [
      { ...folder("INBOX", "inbox"), is_primary: false },
      { ...folder("Custom"), is_primary: true },
    ],
    expected: "Custom",
  },
  {
    folders: [folder("Nested/INBOX", "inbox"), folder("INBOX", "inbox")],
    expected: "INBOX",
  },
])("opens the preferred inbox: $expected", async ({ folders, expected }) => {
  const { bridge, controller } = await ready(folders);
  expect(controller.preferredInbox("demo")?.name).toBe(expected);
  controller.selectAccount("demo");
  expect(bridge.pageRequests.at(-1)?.folder.folder).toBe(expected);
});

it("asks the daemon for unread mail in the selected folder instead of filtering the loaded page", async () => {
  const { bridge, controller: c } = await ready();
  c.selectFolder(c.foldersOf("demo")[0]!);
  bridge.pageRequests
    .at(-1)!
    .d.resolve({ messages: [summary("INBOX", "read")], total: 1 });
  await flush();
  filterUnread(c, true);
  const request = bridge.mailbox.queries.at(-1)!;
  expect(request.query).toMatchObject({
    account: "demo",
    folder: "INBOX",
    seen: false,
  });
  expect(request.offset).toBe(0);
  expect(request.query.search).not.toBe(true);
  request.d.resolve({
    messages: [{ ...summary("INBOX", "older-unread"), seen: false }],
    total: 1,
  });
  await flush();
  expect(c.state.rows.map((r) => r.uid)).toEqual(["older-unread"]);
  filterUnread(c, false);
  expect(c.state.scope).toMatchObject({
    kind: "folder",
    account: "demo",
    folder: "INBOX",
  });
  expect(bridge.pageRequests.at(-1)!.folder).toEqual({
    account: "demo",
    folder: "INBOX",
  });
});

it("uses the supported full-text protocol and restores the folder's unread lens after search", async () => {
  const { bridge, controller: c } = await ready();
  c.selectFolder(c.foldersOf("demo")[1]!);
  filterUnread(c, true);
  const source = c.state.scope;
  searchMail(c, "roadmap", false, source);
  expect(bridge.mailbox.queries.at(-1)!.query).toMatchObject({
    account: "demo",
    folder: "Archive",
    query: "roadmap",
  });
  expect(bridge.mailbox.queries.at(-1)!.query.seen).toBeUndefined();
  expect(bridge.mailbox.queries.at(-1)!.query.search).toBe(true);
  // Search results do not advertise an unsupported combined unread/text filter.
  const requests = bridge.mailbox.queries.length;
  filterUnread(c, false);
  expect(bridge.mailbox.queries).toHaveLength(requests);
  searchMail(c, "");
  expect(bridge.mailbox.queries.at(-1)!.query).toMatchObject({
    account: "demo",
    folder: "Archive",
    seen: false,
  });
  expect(bridge.mailbox.queries.at(-1)!.query.query).toBeUndefined();
  expect(bridge.mailbox.queries.at(-1)!.query.search).not.toBe(true);
  filterUnread(c, false);
  expect(c.state.scope).toMatchObject({
    kind: "folder",
    account: "demo",
    folder: "Archive",
  });
});

it("can search all mail and return to the original folder scope without changing accounts", async () => {
  const { bridge, controller: c } = await ready();
  c.selectFolder(c.foldersOf("demo")[1]!);
  const source = c.state.scope;
  searchMail(c, "invoice", true, source);
  expect(bridge.mailbox.queries.at(-1)!.query.account).toBeUndefined();
  expect(bridge.mailbox.queries.at(-1)!.query.folder).toBeUndefined();
  searchMail(c, "invoice", false, source);
  expect(bridge.mailbox.queries.at(-1)!.query).toMatchObject({
    account: "demo",
    folder: "Archive",
    query: "invoice",
  });
});

it("keeps unified unread results limited to inbox folders", async () => {
  const { bridge, controller: c } = await ready();
  filterUnread(c, true);
  expect(bridge.mailbox.queries.at(-1)!.query).toMatchObject({
    role: "inbox",
    seen: false,
  });
  filterUnread(c, false);
  expect(c.state.scope).toEqual({ kind: "smart", name: "inbox" });
  searchMail(c, "invoice");
  expect(bridge.mailbox.queries.at(-1)!.query).toMatchObject({
    query: "invoice",
    search: true,
  });
  expect(bridge.mailbox.queries.at(-1)!.query.role).toBeUndefined();
});

it("keeps real nested and non-selectable folders without inventing or mixing account paths", () => {
  const folders = [
    folder("Projects/Featherpost/Reviews"),
    { ...folder("Projects"), present: false },
    folder("Projects/Featherpost"),
    folder("INBOX", "inbox"),
    { ...folder("Projects"), account: "other" },
    folder("Missing/Parent/Child"),
  ];
  const tree = folderTree(folders);
  expect(tree[0]!.folder.name).toBe("INBOX");
  const projects = tree.find(
    (n) => n.folder.name === "Projects" && n.folder.account === "demo",
  )!;
  expect(projects.folder.present).toBe(false);
  expect(projects.children[0]!.children[0]!.folder.name).toBe(
    "Projects/Featherpost/Reviews",
  );
  expect(tree.find((n) => n.folder.account === "other")!.children).toEqual([]);
  expect(tree.some((n) => n.folder.name === "Missing/Parent/Child")).toBe(true);
  expect(folders).toHaveLength(6);
  expect(
    selectedFolder(
      {
        kind: "search",
        query: { account: "demo", folder: "Projects/Featherpost", seen: false },
      },
      "demo",
      "Projects/Featherpost",
    ),
  ).toBe(true);
  expect(
    selectedFolder(
      {
        kind: "search",
        query: { account: "other", folder: "Projects/Featherpost" },
      },
      "demo",
      "Projects/Featherpost",
    ),
  ).toBe(false);
});

it("distinguishes localized sibling folder names without hiding either server folder", () => {
  const drafts = [folder("Draft", "drafts"), folder("Drafts", "drafts")];
  const before = structuredClone(drafts);
  applyEffectiveLocales(["zh-CN"]);
  try {
    const labels = folderNavigationLabels(drafts);
    expect(drafts.map((f) => labels.get(f))).toEqual([
      "草稿箱 · Draft",
      "草稿箱 · Drafts",
    ]);
    for (const f of drafts) {
      const scope = { kind: "folder" as const, account: f.account, folder: f.name, title: labels.get(f)! };
      expect(drafts.filter((other) => selectedFolder(scope, other.account, other.name))).toEqual([f]);
    }
    expect(drafts).toEqual(before);
    applyEffectiveLocales(["en"]);
    expect([...folderNavigationLabels(drafts).values()]).toEqual([
      "Drafts · Draft",
      "Drafts · Drafts",
    ]);
  } finally {
    applyEffectiveLocales([]);
  }
});

it("uses real paths for equal provider labels and leaves unique nested labels compact", () => {
  const sameNames = [
    { ...folder("Drafts"), display_name: "草稿" },
    { ...folder("&g0l6Pw-"), display_name: "草稿" },
  ];
  expect([...folderNavigationLabels(sameNames).values()]).toEqual([
    "草稿 · Drafts",
    "草稿 · &g0l6Pw-",
  ]);
  const child = folder("Projects/Reviews");
  expect(folderNavigationLabels([child], true).get(child)).toBe("Reviews");
  expect(folderNavigationLabels([child]).get(child)).toBe("Projects/Reviews");
  const custom = { ...folder("Projects/Archive", "archive"), display_name: "Private archive" };
  expect(folderNavigationLabels([custom], true).get(custom)).toBe("Private archive");
});

it("finds complete displayed folder labels, including collision qualifiers and nested leaves", () => {
  const folders = [
    folder("Draft", "drafts"),
    folder("Drafts", "drafts"),
    folder("Projects"),
    folder("Projects/Draft", "drafts"),
    folder("Projects/Drafts", "drafts"),
  ];
  expect([...matchingFolderNames(folders, "草稿箱 · Draft")]).toEqual([
    "Draft", "Drafts",
  ]);
  expect([...matchingFolderNames(folders, "草稿箱 · Drafts")]).toEqual([
    "Drafts",
  ]);
  expect([...matchingFolderNames(folders, "草稿箱 · Projects/Drafts")]).toEqual([
    "Projects/Drafts",
  ]);
  expect([...matchingFolderNames(folders, "projects/draft")]).toEqual([
    "Projects/Draft", "Projects/Drafts",
  ]);
});

it("ranks an exact displayed folder label before longer matches regardless of server order", () => {
  const folders = [folder("Drafts", "drafts"), folder("Draft", "drafts")];
  applyEffectiveLocales(["zh-CN"]);
  try {
    expect([...matchingFolderNames(folders, "草稿箱 · Draft")]).toEqual([
      "Draft", "Drafts",
    ]);
    expect([...matchingFolderNames(folders, "draft")]).toEqual([
      "Draft", "Drafts",
    ]);
    expect([...matchingFolderNames([
      { ...folder("Projects"), present: false },
      folder("Projects/Reviews"),
    ], "Projects")]).toEqual(["Projects/Reviews"]);
  } finally {
    applyEffectiveLocales([]);
  }
});

it("calls the system Drafts 草稿箱 while preserving a custom 草稿 folder and both identities", () => {
  const folders = [folder("Drafts", "drafts"), folder("草稿")];
  applyEffectiveLocales(["zh-CN"]);
  try {
    expect([...folderNavigationLabels(folders).values()]).toEqual(["草稿箱", "草稿"]);
    expect(folders.map((f) => f.name)).toEqual(["Drafts", "草稿"]);
    for (const f of folders) {
      const scope = { kind: "folder" as const, account: f.account, folder: f.name, title: f.display_name };
      expect(folders.filter((other) => selectedFolder(scope, other.account, other.name))).toEqual([f]);
    }
  } finally {
    applyEffectiveLocales([]);
  }
});

it("supports 3-tier search scopes (folder / account / all) and pure structured filter searches without keyword", async () => {
  const { bridge, controller: c } = await ready();
  c.selectFolder(c.foldersOf("demo")[1]!);
  const source = c.state.scope;

  searchMail(c, "invoice", "folder", source);
  expect(bridge.mailbox.queries.at(-1)!.query).toEqual({
    search: true,
    account: "demo",
    folder: "Archive",
    query: "invoice",
  });

  searchMail(c, "invoice", "account", source);
  expect(bridge.mailbox.queries.at(-1)!.query).toEqual({
    search: true,
    account: "demo",
    query: "invoice",
  });

  searchMail(c, "invoice", "all", source);
  expect(bridge.mailbox.queries.at(-1)!.query).toEqual({
    search: true,
    query: "invoice",
  });

  // Pure structured filter (seen: false, no keyword) stays in search scope and does not label flagged/attachments search as quick views.
  applySearchQuery(c, { account: "demo", seen: false, flagged: true });
  expect(c.state.scope).toEqual({
    kind: "search",
    query: { search: true, account: "demo", seen: false, flagged: true },
  });
  expect(scopeContext(c).name).not.toBe("已星标");

  applySearchQuery(c, { account: "demo", has_attachments: true });
  expect(c.state.scope).toEqual({
    kind: "search",
    query: { search: true, account: "demo", has_attachments: true },
  });
  expect(scopeContext(c).name).not.toBe("带附件");

  // Clearing all active search terms exits back to the previous folder scope.
  applySearchQuery(c, { account: "demo" });
  expect(c.state.scope).toMatchObject({ kind: "folder", account: "demo", folder: "Archive" });
});

it("resolves scopeContext, scopeTitle, and search exit cleanly for Starred and With Attachments quick views", async () => {
  const { bridge, controller: c } = await ready();
  c.selectSmart("starred");
  expect(scopeTitle(c.state.scope)).toBe("已星标");
  expect(scopeContext(c)).toMatchObject({
    name: "已星标",
    accounts: undefined,
    label: "全部账户 / 已星标",
  });
  expect(queryOf(c.state.scope, ["demo", "work"])).toEqual({
    flagged: true,
    exclude_trash_spam: true,
    accounts: ["demo", "work"],
  });

  c.selectSmart("attachments");
  expect(scopeTitle(c.state.scope)).toBe("带附件");
  expect(scopeContext(c)).toMatchObject({
    name: "带附件",
    accounts: undefined,
    label: "全部账户 / 带附件",
  });
  expect(queryOf(c.state.scope, ["demo", "work"])).toEqual({
    has_attachments: true,
    exclude_trash_spam: true,
    accounts: ["demo", "work"],
  });
  expect(bridge.mailbox.queries.at(-1)!.query).toEqual({
    has_attachments: true,
    exclude_trash_spam: true,
    accounts: ["demo"],
  });
  expect(bridge.mailbox.queries.at(-1)!.query.search).not.toBe(true);

  // Toggling Unread inside With Attachments keeps quick-view label and excludes trash/spam.
  filterUnread(c, true);
  expect(scopeTitle(c.state.scope)).toBe("带附件");
  expect(scopeContext(c).name).toBe("带附件");
  expect(bridge.mailbox.queries.at(-1)!.query).toEqual({
    has_attachments: true,
    exclude_trash_spam: true,
    accounts: ["demo"],
    seen: false,
  });

  // Searching from With Attachments never leaks exclude_trash_spam into full-text search.
  searchMail(c, "invoice");
  const searchReq = bridge.mailbox.queries.at(-1)!.query;
  expect(searchReq).toEqual({ search: true, query: "invoice" });
  expect(searchReq).not.toHaveProperty("exclude_trash_spam");

  // Exiting search restores With Attachments → Unread cleanly.
  searchMail(c, "");
  expect(c.state.scope).toEqual({
    kind: "unread",
    base: { kind: "smart", name: "attachments" },
  });
});
