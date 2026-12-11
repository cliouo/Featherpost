# ADR-0052: 收件箱自动整理、线程静音与一键退订安全边界

- **状态**：已接受（2026-12）
- **关联**：[ADR-0026](0026-folders-and-incremental-sync.md)、[ADR-0027](0027-mailbox-write-path-and-offline-queue.md)、[ADR-0029](0029-local-search-index-and-threading.md)、[ADR-0032](0032-attachment-byte-channel-and-remote-content-policy.md)、[ADR-0041](0041-low-footprint-background-receive.md)、[ADR-0043](0043-persistent-rules-and-smart-notifications.md)

## 背景

用户在收件箱中长期面对三类高频噪音：已被讨论淹没的冗长邮件线程、固定发件人/域名/主题的周期性通知，以及需要快速退订的营销列表邮件。v0.6 在严守 **ADR-0041 低常驻占用**与 **ADR-0027 写回队列自愈语义**的前提下，需要同时交付：

1. **线程静音（Mute Thread）**：静音后同线程后续新回复不再打扰用户，有归档文件夹时自动归档；即便经历 IMAP `UIDVALIDITY` 翻转重建，静音状态也不得丢失。
2. **极简扁平收件箱规则（Inbox Rules）**：支持按发件人、域名（含子域）或主题子串执行标记已读、归档、移动到指定文件夹或仅静默通知（First-Match-Wins），零正则、零 ReDoS、零热路径 SQLite 锁，并支持有界收件箱回填。
3. **安全的一键退订边界（RFC 2369 / 8058 / 6068）**：清晰划定 SSRF 防护、代理 DNS 委托与 v0.6 升级前存量邮件的诚实边界。
4. **统一的落库后事件与通知契约**：覆盖全部 3 条主收件箱投递路径（大邮件选择性抓取、常规 IMAP 抓取、外部 provider 投递），消除冷启动误触发、次级文件夹循环以及前端/菜单栏计数陈旧风险。

## 决策

### 1. 单表 `muted_thread_refs` 线程静音模型（Schema v12）

- 线程静音不单独引入第二张「线程主表」，而是直接在 SQLite Schema v12 中使用单表 `muted_thread_refs (account, ref_id, muted_at)`，以 `(account, ref_id)` 为主键，复用 ADR-0029 的 `Message-ID` / `In-Reply-To` / `References` 规范化引用图：
  - `Store::mute_thread` 在单个 IMMEDIATE 事务内确保目标消息已归并 `thread_id`，收集该线程的 `thread_refs` 与目标消息自身引用（单线程上限 `MAX_MUTED_REFS_PER_THREAD = 128`，超限时固定保留首条根引用与最新引用），写入 `muted_thread_refs` 并返回该线程当前仍位于收件箱（`role = 'inbox'`）的可见 `(folder, uid)` 列表。
  - `Store::insert_message_returning` 在入库同一事务内检查新消息引用集是否命中 `muted_thread_refs`，若命中则自动将新消息的 `ref_id` 传播写入 `muted_thread_refs`（同样受 128 上限约束），并通过 `InsertOutcome { inserted, row_id, folder_id, thread_id, thread_muted }` 返回权威结论。
  - **跨重建持久**：`rebuild_folder` 仅清理受影响文件夹的 `messages` / `attachments` 行，绝不清空 `muted_thread_refs`；因此 `UIDVALIDITY` 翻转后静音线程的新回复仍能准确识别。
  - **无归档文件夹的诚实降级**：当账户不存在 `present = 1 AND role = 'archive'` 的归档文件夹时，绝不静默删除邮件、也绝不伪造远端文件夹；`setThreadMuted` 返回 `archiveUnavailable = true`，实时到达则保留在收件箱并强制静默全部通知。

### 2. `inbox_rules.toml` 原子侧车与内存零锁匹配器

- 扁平规则属于 daemon 拥有的持久偏好，不进入邮箱 SQLite 库（理由同 ADR-0032：恢复旧邮件库备份不应静默覆盖用户当前整理规则），而是以 `inbox_rules.toml` 侧车文件存放于活动配置同目录：
  - **文件安全纪律**：完全复用 `plugin_state::{check_owned_file, publish_atomically}`——`0600` 权限、单硬链接、拒绝符号链接、64 KiB 体积上限、`#[serde(deny_unknown_fields)]`、临时文件 + `fsync` + 原子 `rename` + 父目录 `fsync`。
  - **Fail-Closed 不覆写**：文件损坏、权限过宽、符号链接或出现未知高版本 `format_version` 时，服务进入 `Unavailable` 停摆态：读返回空规则，写一律拒绝并返回 `-32001`，**绝不覆盖或清理磁盘文件**。
  - **乐观并发与热路径性能**：文件携带单调递增 `revision: u64`，`setInboxRules` 支持 `expectedRevision` 校验（不匹配返回 `-32011` + `data.reason = "conflict"`）。内存中通过 `RwLock<CompiledInboxRules>`（`< 16 KiB`）持有预编译小写模式，规则上限 `100` 条，匹配热路径零 SQLite 锁、零正则、First-Match-Wins。
  - **防伪造与防循环校验**：
    - `Sender` 与 `Domain` 维度一律通过 `mailparse::addrparse` 提取首个 `SingleInfo.addr` 并转小写进行匹配（禁止对原始 `From` 头做子串匹配，彻底阻断 `"boss@corp.com" <spam@evil.test>` 类显示名伪造）。
    - `Domain` 拒绝不含 `.` 的裸顶级域（如 `com` / `cn`），仅允许精确域名或 `.pattern` 子域匹配。
    - `MoveToFolder` 必须绑定具体 `account`，且禁止目标文件夹大小写不敏感地等于 `"INBOX"`（防止自移动循环）。
  - **安全收件箱回填**：`previewInboxRuleBackfill` 与 `applyInboxRuleBackfill` 严格只扫描 `folders.role = 'inbox' AND m.pending_removal = 0 AND m.deleted = 0`（`MarkRead` 额外要求 `m.seen = 0`；`MuteNotify` 固定 0 项），在 Rust 侧复用同一套 `matches_rule` 判定（绝不用 SQL `LIKE` 匹配原始发件人串），按 `sort_at DESC, id DESC` 实施单批硬上限 **`MAX_BACKFILL_BATCH = 500`**，通过既有 `queue_flag_receipt` / `queue_move_receipt` 入队写回。

### 3. 统一 3 路径落库后整理与 `MailFiltered` / `MailboxChanged` / `message/received` 契约

- 在 `crates/maild/src/declutter.rs` 提供唯一入口 `apply_post_store`，并由 `receive.rs` 的全部 3 条主收件箱投递路径（大邮件 `BODYSTRUCTURE` 选择性抓取、常规 IMAP `BODY.PEEK[]` 抓取、外部 provider 投递）通过同一函数 `commit_and_emit_primary` 在 `insert_message_returning` 之后、`MailFiltered` 广播之前调用。
- **实时到达守卫**：仅在 `is_live_arrival && outcome.inserted && !message.deleted` 时执行整理。`is_live_arrival` 在冷启动（无论 `<= 200` 还是 `> 200` 封截断窗口）、`UIDVALIDITY` 翻转重建（`rebuilt_this_sync == true`）、重复 UID 或任意次级文件夹同步（如 `Archive` 同步）上恒为 `false`，杜绝历史邮件误归档与次级文件夹同步死循环。
- **优先级与动作语义**：
  1. **静音线程优先**：`outcome.thread_muted == true` 短路全部扁平规则，且必置 `message.declutter_silent = true`；有可用归档文件夹时入队 `OpKind::Move`，唤醒写队列。
  2. **扁平规则（First-Match-Wins）**：仅在非静音线程时求值。`MarkRead` 仅对未读信入队 `Seen=true` 并回填 `message.seen = true`；`Archive` / `MoveToFolder` 在校验目标文件夹存在且 `present = 1` 后入队 `OpKind::Move`（目标文件夹缺失或已从服务器移除时记录有界诊断并安全跳过，绝不入队注定失败的 `pending_ops`）；全部命中的规则动作均置 `message.declutter_silent = true`。
- **对外事件与通知契约**：
  - **移出收件箱（`auto_moved == true`）**：包括静音自动归档、`Archive` 与 `MoveToFolder` 成功入队。`apply_post_store` **显式广播 `MailboxChanged(scope = "account")`** 并唤醒 IMAP 写队列，使 Studio 列表与 MenuCompanion 未读计数立即同步更新；随后调用方**跳过 `MailFiltered`**，因此：
    - Studio 收件箱界面不会短暂闪烁一封已被自动移走的邮件；
    - 外部 CLI / 插件的 `message/received` 推送不会收到已被收件箱自动移走的噪音邮件；
    - `mail_notify` 与 `OtpPlugin` 均不会触发通知。
  - **留在收件箱（`auto_moved == false`）**：包括 `MarkRead`、`MuteNotify`、无归档文件夹的静音线程回复或目标文件夹不可用的规则降级。调用方照常发出 `MailFiltered`（携带更新后的 `seen`、`thread_id`、`thread_muted` 与进程内旁路字段 `declutter_silent = true`，不改变外部 `MailMessage` 线协议 JSON）；`mail_notify` 与 `OtpPlugin` 均将 `declutter_silent` 传入 `NotifyRouteEvent`，`RulesPlugin` 与默认路由将其统一降级为 `channel = "silent"`，确保普适通知与验证码通知**双静默**。

### 4. RFC 8058 一键退订的 `addr_policy` 与代理 DNS 委托边界

- 直连出网路径复用 `maild_proxy::ssrf` 与 `ConnectOptions.addr_policy`，在 DNS 解析后、建立 TCP/TLS 连接前拒绝回环、私网、链路本地、CGNAT、未指定地址及多播等非公网 IP，并要求 `https` 且禁用不安全重定向绕过。
- **代理模式诚实边界**：当用户显式配置了 HTTP `CONNECT` 或 `SOCKS5h` 代理时，目标域名按代理协议规范委托给上游代理侧解析与建连（`ProxyPurpose::Unsubscribe`），本机无法观测上游代理实际连接的目标 IP。本机仍会在发送前严格校验 URL scheme（仅 `https`）、端口、语法与字面 IP 拒绝策略；代理侧出网隔离由用户所选代理自身承担。

### 5. v0.6 升级前历史邮件的退订元数据边界

- `List-Unsubscribe` / `List-Unsubscribe-Post` 头部仅在邮件 MIME 解析入库阶段（Schema v12 `message_unsubscribe` 表）提取并持久化。
- 为遵守 ADR-0041 后台资源与网络流量约束，升级至 v0.6 后**不对历史已入库邮件执行全量 IMAP 回拉重扫**；因此升级前已缓存的存量历史邮件不展示一键退订元数据，仅对升级后新到达、按需补拉（`fetchServerMessage`）或 `UIDVALIDITY` 重建后重新入库的邮件生效。

### 6. 5 条 Additive JSON-RPC 与权限归属

不提升 `PROTOCOL_VERSION`，全部复用既有 capability 词表、不新增授权词：

| 方法 | Capability | 核心契约 |
|---|---|---|
| `setThreadMuted` | `mailbox_write` | 参数 `{ account, folder, uid, muted, archiveExisting? }`（静音默认 `archiveExisting = true`）；静音时写入 `muted_thread_refs` 并按需归档同线程收件箱邮件，无归档文件夹返回 `archiveUnavailable: true`；广播 `MailboxChanged(scope="account")`。 |
| `getInboxRules` | `settings_read` | 返回 `{ revision, rules, persisted }`；文件停摆时返回空规则与 `persisted: false`。 |
| `setInboxRules` | `settings_write` | 参数 `{ rules, expectedRevision? }`；整包校验、`expectedRevision` 冲突返 `-32011`、停摆返 `-32001`、成功后原子发布 `inbox_rules.toml`。 |
| `previewInboxRuleBackfill` | `messages_read` | 参数 `{ rule }`；只读扫描收件箱并返回 `{ matched, cap: 500, truncated }`。 |
| `applyInboxRuleBackfill` | `mailbox_write` | 参数 `{ rule }`；按最新优先最多对 500 封收件箱邮件入队写回，返回 `{ matched, queued, unchanged, remaining, truncated, archiveUnavailable }` 并唤醒写队列与广播 `MailboxChanged`。 |

## 后果

- **收益**：在零正则依赖、零热路径 SQLite 锁与零新增授权词的前提下，实现跨重建持久的线程静音、防伪造的扁平收件箱规则、有界回填与 3 路径一致的通知双静默；显式 `MailboxChanged` 保证 Studio 与 MenuCompanion 在自动移出收件箱时状态零陈旧。
- **约束**：扁平规则刻意限制在单一条件与单动作（First-Match-Wins），不做多条件布尔组合或正则脚本；被 `auto_moved` 移出收件箱的新邮件不再触发 `MailFiltered` / `message/received` 推送，订阅该推送的外部插件仅接收留在收件箱的新邮件。
