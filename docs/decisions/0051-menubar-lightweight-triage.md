# ADR-0051: macOS 原生菜单栏轻量分诊与零轮询伴侣架构

- **状态**：已接受；已实现并合入（2026-12，v0.6 P2-PR1 `#84`、P2-PR2 `#85`、P2-PR3）
- **日期**：2026-12-11
- **关联**：[ADR-0011](0011-m3-5-macos-bundle-and-agent.md)、[ADR-0014](0014-m3-6-frontend-activation-and-plugin-lifecycle.md)、[ADR-0030](0030-frontend-authorization-closure.md)、[ADR-0041](0041-low-footprint-background-receive.md)、[ADR-0043](0043-persistent-rules-and-smart-notifications.md)、[ADR-0045](0045-tray-only-minimize-and-close.md)、[ADR-0046](0046-menubar-lifecycle-and-dock-quit.md)、[ADR-0048](0048-locale-preference-and-decoupled-i18n.md)

## 背景

Featherpost 的核心架构承诺是「零常驻 WebView 的极致低占用后台收信」（[ADR-0041](0041-low-footprint-background-receive.md)）：用户关闭主窗口后，Dock 零残留（[ADR-0045](0045-tray-only-minimize-and-close.md)），后台仅运行 `featherpost-agent`（收信守护）与原生 AppKit 伴侣进程 `featherpost-menu`（`Featherpost Menu.app`）。

在 v0.5 及之前，`featherpost-menu` 只提供静态入口（「打开收件箱」「立即同步」「退出」等）。用户每逢查一眼未读数量、复制刚到的短信/邮件验证码，或顺手把一封通知邮件标为已读/归档，都必须冷启动完整的 Tauri + WKWebView 前端（`Featherpost Studio`），带来不必要的内存与交互延迟。

v0.6 P2 的目标是在**严守零常驻 WebView、零后台轮询唤醒与 macOS 原生无障碍规范**的前提下，赋予原生菜单栏伴侣四项轻量分诊能力：

1. 状态栏图标旁实时呈现等宽数字未读角标（`1..=99` / `99+`，未读为 `0` 或断线时恢复纯净图标）；
2. 菜单顶部在 5 分钟新鲜度窗口内展示「复制最近验证码」一键入口；
3. 展示最多 8 封最近未读收件箱邮件，展开标准子菜单即可执行「打开邮件」「标为已读」「归档」「复制验证码」；
4. 全程复用既有离线队列与单一事实来源推送，绝不引入客户端乐观回滚状态机、定时器轮询或自定义绘制视图。

## 决策

### 1. 100% 纯标准 `NSMenuItem` + `submenu`（拒绝自定义 View / `NSPopover`）

- 菜单栏下拉界面全部使用 AppKit 标准 `NSMenu` / `NSMenuItem` / `submenu` 与等宽数字 `NSStatusBarButton`（`monospacedDigitSystemFontOfSize:12.0 weight:Medium`）构建；**明确否决**自定义 `MessageMenuItemView`（`NSMenuItem.view`）与 `NSPopover` 面板方案。
- **理由**：
  1. 原生兼容 macOS Liquid Glass 材质、系统高亮/焦点环、VoiceOver 朗读、全键盘方向键与回车导航、高对比度与「降低透明度」辅助功能，无需维护私有视觉样式或跟随系统大版本重写自绘布局；
  2. `Featherpost Menu.app` 仅链接 `AppKit`、`Foundation`、`CoreFoundation` 及系统基础库（零 `WebKit` / `JavaScriptCore` / `SwiftUI`），二进制体积维持 ~2.2 MB；
  3. 每封未读邮件对应一个带子菜单的 `NSMenuItem`，子菜单提供「打开邮件」「标为已读」「归档」（按账户存在 `role = 'archive' AND present = 1` 文件夹条件门控，绝不伪造归档按钮）与「复制验证码」（按 1 小时有效 OTP 指针条件门控）。
- 所有来自不可信邮件头的文本（发件人、主题、账户名）在服务端按字节预算截断并在客户端经 `sanitize_inline`（剥离控制字符、折叠空白、清除 Unicode Bidi 双向覆写字符 `U+061C` / `U+200E..200F` / `U+202A..202E` / `U+2066..2069`）清洗后再按 Unicode 标量截断。

### 2. 未读角标与列表口径：排除 `muted_accounts` 与停用/已移除账户

- 菜单栏的定位是**实时提醒面**（与系统通知一致），而非全量邮箱档案浏览器。
- `MenuSummaryHub` 计算 `unread_count`、最近未读列表（上限 `MENU_RECENT_LIMIT = 8`）与顶部 `recent_otp` 时，固定使用活跃账户集合：`enabled_account_ids(ctx) \ rules.muted_accounts`：
  - 已禁用或已移除但本地保留邮件的账户一律排除；
  - `rules.muted_accounts` 中的静音账户一律排除（静音意味着不打扰用户，不应在菜单栏角标与提醒列表里反复冒出）；
  - 仅统计 `folders.role = 'inbox' AND folders.present = 1` 且 `messages.pending_removal = 0 AND messages.seen = 0` 的邮件；
  - 当活跃账户集合为空时直接返回 `0` 与空列表，绝不退化为全库查询。
- 相对地，Featherpost Studio 侧边栏保留全部账户（含静音账户）的完整分账户计数，两者语义清晰分层。
- 守护进程侧通过 `Store::menu_inbox_unread_and_recent` 在**单个 SQLite 只读事务（WAL 快照）**内原子取得未读总数、top-8 未读行与各账户归档文件夹映射，其中 `COUNT(*)` 命中 schema v11 部分覆盖索引 `idx_messages_folder_sort`（零回表、零临时 B-Tree）。

### 3. 2-RPC + `SessionEventMode::MenuCompanion` 零轮询协议

保持 `PROTOCOL_VERSION = 1` 不变，仅新增两条 additive JSON-RPC 方法与一条专用推送：

| 入口 | 权限策略 | 契约与语义 |
|---|---|---|
| `menuSubscribe` | `MethodPolicy::Capability("messages_read")`（同 UID 流式 IPC） | 将当前长连接切换为 `SessionEventMode::MenuCompanion`，登记 `MenuSubscriberGuard`（断线自动减计数），并同步返回首份完整 `MenuSnapshot`（总帧严格 ≤ `3 KiB`）。 |
| `menu/snapshot`（服务端推送） | 仅投递给 `MenuCompanion` 连接 | 经 `ControlLane::push_menu_snapshot` 单槽覆写推送（O(1) 内存，慢连接自动覆盖旧快照，永不积压）。`MenuCompanion` 模式下抑制所有前端/CLI 噪声推送（`message/received`、`mailbox/changed`、`account/state`、`frontend/intent`、`proxy/changed`、`translation/providers`、`agent/stopping`、`draft/state`），仅保留 `menu/snapshot` 与 `preferences/locale`。 |
| `getMenuOtpCode` | `MethodPolicy::UserOnly`（同 UID 本地 IPC） | 传入 `{ account, folder, uid }`，按需经只读连接池读取邮件并用 `OtpConfig::detect` 现算验证码返回 `{ code, expires_at }`；仅在 1 小时指针有效且邮件未删除时返回明文。 |

- **零空转合并枢纽（`crates/maild/src/menu_summary.rs`）**：
  - 同步监听 `MailFiltered`（仅 `!seen && !deleted`）、`OtpDetected`、`MailboxChanged`、`RulesSettingsChanged`、`LocalePreferenceChanged`，热路径**零 SQLite I/O**，仅原子置 `dirty` 并在 `active_subscribers > 0` 时唤醒单个后台 `run_coalescer` 任务；
  - 无活跃 `MenuCompanion` 订阅者时零查询、零唤醒；
  - 收到首个信号立即重算并广播，随后进入 `50ms`（`COALESCE_COOLDOWN`）冷却窗口合并突发事件；除 `rev` 外内容完全相同时跳过推送。
- **服务端唯一事实来源（零乐观状态机）**：
  - 菜单栏「标为已读」与「归档」直接复用既有 `markMessages` / `moveMessages` RPC（并附带 `InflightGuard` 去重防双击重入）；
  - 客户端**不**维护乐观更新或失败回滚状态，一切角标与列表变更完全以守护进程随后推送的 `menu/snapshot` 为准。
- **旧版守护进程兼容**：若 `menuSubscribe` 返回 `-32601 METHOD_NOT_FOUND`，菜单栏永久降级至 `ConnectionMode::LegacyStatic`（v0.5 静态菜单 + 按需查询 `getLocalePreference`），绝不进入无限重连循环。

### 4. 指针式 `OtpCache`（堆内存零明文）与安全剪贴板写入

- **守护进程零明文驻留**：`OtpCache`（容量上限 `MAX_CACHED_OTPS = 64`，按 `detected_at` 升序维护）只保存定位指针 `{ account, folder, uid, detected_at }`，在收到 `OtpDetected` 时显式丢弃 `hit.code` 明文，且冷启动不做全库扫描。
  - 顶部「复制最近验证码」新鲜度窗口为 `RECENT_OTP_TTL_SECS = 5 min`；
  - 邮件子菜单 `has_otp` 与 `getMenuOtpCode` 有效期为 `OTP_POINTER_TTL_SECS = 1 hour`（对齐 `OTP_STALE_AFTER_SECS`）；
  - `MenuSnapshot` 载荷中绝不出现明文验证码，只包含 `MenuOtpPointerSummary` 与布尔标记 `has_otp`。
- **按需重算与即用即清**：
  - 用户点击「复制验证码」后，菜单栏后台调用 `getMenuOtpCode`；守护进程经只读连接池取正文并运行 `OtpConfig::detect` 现算验证码，返回后不留存；
  - 客户端用 `SecretCode` 封装临时明文（`Debug` 固定输出 `[REDACTED]`，`Drop` 时通过 `ptr::write_volatile` 清零 UTF-8 缓冲区），在主线程单次原子事务写入 `NSPasteboard`：同时附加 `NSPasteboardTypeString`、`org.nspasteboard.TransientType` 与 `org.nspasteboard.ConcealedType`（`crates/maild-menu/src/pasteboard.rs`），避免剪贴板历史管理器索引或持久化验证码，写入后立即 `drop(code)` 清零。

### 5. 诚实的威胁模型（防肩窥展示隐私 ≠ 跨进程安全边界）

- `featherpost-menu` 通过同 UID 本地 Unix Socket 以 `Principal::User` 连接守护进程，与同 UID 下的 `featherpostctl` 或调用 `getMessage` 处于同一本地信任域。
- 因此：
  - `getMenuOtpCode` 的 `MethodPolicy::UserOnly` 策略用于阻止受限外部插件/前端越权访问菜单栏快捷取码接口；
  - 当 `rules.show_sensitive == false` 时，服务端在构造 `MenuSnapshot` 阶段直接清空 `sender_label` 与 `subject`（仅保留 `account_label`），菜单项渲染为脱敏占位文案。
- **必须明确声明**：上述服务端脱敏与 `UserOnly` 提供的是**菜单栏防肩窥的展示隐私策略**（屏幕共享、演示或旁人扫视状态栏时不泄露发件人、主题与验证码），**而非**针对同 UID 本地恶意进程的跨进程安全边界（同 UID 进程本即可直读配置或调 `getMessage`）。

### 6. `dispatch2` 0ms 主线程渲染与零定时器唤醒

- **双应用线程极简拓扑**：`featherpost-menu` 仅启动两条应用线程——AppKit 主线程（`com.apple.main-thread`）与一条栈大小 `256 KiB` 的单线程 Tokio 运行时（`maild-menu-rpc`，`Builder::new_current_thread()`），零多线程工作池、零阻塞线程池。
- **0ms `menuNeedsUpdate:` 渲染**：
  - 后台 `run_subscriber` 在已连接稳态下仅 `select!` 等待 `reader.next_incoming()` 与 `cmd_rx.recv()`——**零 `NSTimer`、零 `tokio::time::interval`、零心跳 ping**；
  - 收到 `menu/snapshot`、`preferences/locale` 或断线通知后，经 `dispatch2::DispatchQueue::main().exec_async(...)` 投递至主线程更新 `MenuState` 并刷新 `NSStatusBarButton` 角标；
  - **严禁在菜单展开期间修改 `NSMenu`**：`menuWillOpen:` / `menuDidClose:` 维护 `menu_is_open` 标志，`apply_ui_update` 永不直接改动 `NSMenuItem`，所有动态菜单项仅在 `menuNeedsUpdate:` 回调内根据缓存快照以 0ms 重建（5 分钟 OTP 过期也在打开瞬间按 `now_unix_secs()` 现场判定，无需后台过期定时器）。
- **断线退避与休眠唤醒恢复**：
  - 断线立即推送 `UiUpdate::Disconnected` 清空角标并切换为 `Reconnecting`，随后按有界指数退避重连（`250ms → 500ms → 1s → 2s → 4s → 8s → 15s → 30s`，±10% 抖动）；
  - 注册 `NSWorkspaceDidWakeNotification`，系统唤醒时向后台发送 `SubscriberCmd::Wake`，立即打断长退避窗口或在已连接半开状态下干净重建订阅，避免休眠唤醒后卡在 30 秒等待或死 socket。

### 7. 冷启动 `OpenIntent::Message` 协同依赖（P0-PR2）

- 点击菜单栏中的某封未读邮件或「打开邮件」子菜单项时，`featherpost-menu` 规范化空文件夹为 `"INBOX"`，向守护进程发送 `openFrontend { intent: OpenIntent::Message { account, folder, uid } }`。
- 该交互的冷启动可靠性直接依赖 **v0.6 P0-PR2** 建立的单一消费者不变量：
  - 守护进程将一次性意图入队并广播 `frontend/intent`；
  - `crates/maild-ui` 收到唤醒后仅拉起/聚焦窗口并向 WebView 发送无载荷信号 `maild://intent-available`，**绝不在 Rust 侧代为消费一次性意图**；
  - `packages/featherpost-studio` 作为唯一消费者，在冷启动初始化完成及每次收到 `maild://intent-available` 时串行调用 `ui_claim_intent` 领取并导航至目标 `(account, folder, uid)`。
- 由此保证无论 Featherpost Studio 处于已打开、隐藏退回菜单栏还是完全关闭冷启动状态，从菜单栏点击单封邮件均能零丢失跳转至目标正文。

## 后果

- **收益**：
  - 用户无需唤醒 WebView 即可在菜单栏完成未读扫视、5 分钟内一键复制验证码、以及单封邮件的标为已读/归档/直达阅读；
  - 后台守护进程在无菜单栏订阅者时零查询、零唤醒；在活跃订阅下突发事件按 50ms 窗口合并（实测 30 次连续变更收敛为 3 帧快照）；
  - `Featherpost Menu.app` 纯原生 AppKit，零额外框架依赖、稳态 60 秒空闲 CPU ~`0.001%`、应用侧零定时唤醒、相对同机空壳 Objective-C `NSStatusItem` 增量内存仅 ~`+0.91 MiB`。
- **约束与取舍**：
  - 菜单栏不提供搜索、全文预览或自定义富文本排版（刻意保持纯标准 `NSMenuItem` 与极简交互，复杂阅读与处理交由 Studio）；
  - 未读角标与列表默认排除 `muted_accounts`，若用户希望在菜单栏看到某账户未读，需先在通知设置中取消该账户静音；
  - `OtpCache` 为纯内存指针缓存且不做冷启动扫库，守护进程重启后仅对重启后新到达的验证码邮件生成 `recent_otp` / `has_otp` 提示（既有邮件仍可通过 Studio 正常阅读并复制验证码）。

## 验证证据

完整的 macOS release bundle 校验（`build-bundle.sh` / `verify-bundle.sh` / `otool -L` / `sync-brand.sh --check`）、`featherpostd` `footprint_bench` 复测以及 4 场景 live release 资源与零唤醒实测记录见：[docs/testing/README.md](../testing/README.md#2026-12-11菜单栏轻量分诊资源与零唤醒实测adr-0051)。

---

## 2026-12-23 M2 增补：进程内纯 AppKit 菜单栏与 Apple M4 实测证明

### 背景与实测结论（STRONG GO）

macOS 27（Liquid Glass AppKit）上，单个加载 `AppKit` 的进程基础 `phys_footprint` 约为 `12 MiB`。由于 `featherpost-agent` 已在主线程运行 `NSApplication::sharedApplication`（`Accessory`）以承接 `UNUserNotificationCenter` 与系统事件，独立运行 `Featherpost Menu.app`（`featherpost-menu`）相当于为同一套常驻后台支付了两份 AppKit 进程基线、两套 Tokio 运行时与一条本机 UDS 回环订阅。

在 **Apple M4（arm64）/ macOS 27.2.1（26B131）** 上，对薄 LTO + strip 的 release 二进制执行隔离同负载配对基准（均排除真实用户配置与钥匙串，稳定 5s 后采样 60s 稳态空闲，`proc_pid_rusage(RUSAGE_INFO_V4)`）：

| 场景与指标 | 双进程基线（Agent + Menu） | M2 单进程（进程内 `NSMenu`） | 净变化 |
| --- | --- | --- | --- |
| **50k v13 库（263.6 MiB）稳态 `phys_footprint`** | 22.14 MiB | **14.25 MiB** | **-7.89 MiB（-35.6%）** |
| **3 账户实时 TLS IDLE（610 未读 / 10 OTP）稳态 `phys_footprint`** | 24.10 MiB | **16.08 MiB** | **-8.02 MiB（-33.3%）** |
| **稳态 RSS**（50k 库 / 3 账户 TLS） | 57.19 / 61.56 MiB | **18.64 / 23.02 MiB** | **-38.55 MiB** |
| **稳态 OS 线程数**（两场景一致） | 9 | **5** | **-4 线程** |
| **60s 空闲 CPU**（3 账户 TLS / 50k 库 15s 稳定后） | 0.0134% / 0.0201% | **0.0059% / 0.0138%** | **-56.3% / -31.5%**（`ps %cpu` 峰值 0.0%） |
| **60s 空闲唤醒**（3 账户 TLS `pkg_idle_wkups` / 总唤醒） | 0 / 11 | **0 / 7** | **0 包空闲唤醒 / -36.4%** |
| **冷启动 → `NSStatusItem` 可见**（50k 库冷启首轮 / 热启 N=5） | 197.09 / 95.96 ms | **72.76 / 73.75 ms** | **2.71× / -23.1%**（首帧快照 +0.10 ms） |
| **分诊动作延迟 P95**（N=10：`MarkRead` / `Archive` / `CopyOtp`） | — | **1.57 / 1.57 / 2.82 ms**（E2E 3.31 / 3.34 ms） | **P95 -44% / -48% / -41%** |
| **40× 连续展开/填充/关闭 `NSMenu` 内存爬升** | — | 16.83 → 16.72 → **16.44 MiB** | **-0.39 MiB（零泄漏）** |
| **Release 二进制净体积 & 依赖** | Agent 12.16M + Menu 1.29M | Agent **12.30M**（+132.7 KiB），Menu 退役 | **-1.11 MiB**，**0 新外部 crate**，**10 dylibs 不变** |

结果大幅超过 ≥ 5.0 MiB 的 GO 门禁，因此正式将 M2 合入生产，并退役独立 crate `crates/maild-menu` 与 `Contents/Library/Helpers/Featherpost Menu.app`。

### 架构调整与完整保留的不变量

1. **进程内直连 `MenuSummaryHub`（`crates/maild/src/inprocess_menu/`）**：
   - 取消 `MenuSupervisor` 子进程拉起与 UDS 回环；`MenuPlugin::new(ctx.get::<GuiSessionGate>().is_some())` 仅在 `featherpost-agent` GUI 会话（`GuiSessionGate` + `GuiSessionReady`）中挂载进程内菜单栏；
   - 无头 `featherpostd` 配置 `[plugins.menu]` 时经显式守卫安全跳过（返回非致命 `PluginError`，零 AppKit 调用，不 panic、不泄漏状态项）；
   - 通过 `hub.subscribe_guard()` + `hub.snapshot_for_subscribe()` 与 Cordis `MenuSnapshotChanged` / `LocalePreferenceChanged` 监听器直接订阅 `MenuSummaryHub` 的不可变 `MenuSnapshot`，经 `dispatch2::DispatchQueue::main().exec_async` 送达主线程更新角标与缓存快照；
   - 动作分发（标为已读、归档、复制验证码、打开邮件/收件箱/前端、立即同步、退出）经 `mpsc::unbounded_channel()`（`UnboundedSender<InProcessMenuCmd>`）非阻塞送入既有后台 Tokio 任务执行，主线程 AppKit 回调永不阻塞，并保留 `InflightGuard` 去重。
2. **所有 ADR-0051 编译期与运行期不变量 100% 保持**：
   - **编译期零窗口/零定时器/零 WebView**：`crates/maild/Cargo.toml` 严格仅增开纯 `NSMenu` / `NSMenuItem` / `NSStatusBar` / `NSStatusItem` / `NSStatusBarButton` / `NSPasteboard` / `NSPasteboardItem` / `NSImage` / `NSFont` 等最小 feature（明确排除 `NSWindow`、`NSPopover`、`NSTimer`），`otool -L` 维持 10 个系统 dylib，零 `WebKit` / `JavaScriptCore` / `SwiftUI`；
   - **纯标准 `NSMenuItem` + VoiceOver + 模板矢量图标 + Bidi/控制字符清洗 + `show_sensitive` 脱敏**全部原样保留，0ms `menuNeedsUpdate:` 与 `menu_is_open` 展开期禁改守卫保持不变；
   - **指针式 `OtpCache` 零堆明文与安全剪贴板**：守护进程堆中仍只存 `{ account, folder, uid, detected_at }` 指针；点击「复制验证码」时按需只读查库现算，包装为 `SecretCode(Zeroizing<String>)`，在主线程单次原子 `NSPasteboardItem` 事务写入 `NSPasteboardTypeString` + `org.nspasteboard.TransientType` + `org.nspasteboard.ConcealedType` 后立即清零丢弃；
   - **干净卸载**：Cordis LIFO `effect_async` 卸载钩子在 `StopApplicationOnDrop` 停止 `NSApplication::run()` 之前同步于主线程调用 `NSStatusBar::systemStatusBar().removeStatusItem(&item)`。
3. **协议前向兼容（`PROTOCOL_VERSION = 1` 不变）**：
   - 服务端 JSON-RPC `menuSubscribe`、`menu/snapshot` 推送与 `getMenuOtpCode` 保持原样可用，供外部/第三方菜单栏订阅者与回归测试继续使用。
