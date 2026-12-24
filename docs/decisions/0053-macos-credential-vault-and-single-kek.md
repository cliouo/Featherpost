# ADR-0053：macOS 单根密钥（KEK）与整文件 AEAD 凭据保险库（`credentials.vault`）

- **状态**：已接受（2026-12），修订 [ADR-0015](0015-m3-7-account-management-and-credentials.md) 第 5、6 节与「回滚」节（macOS 范围）
- **关联**：[ADR-0015](0015-m3-7-account-management-and-credentials.md)、[ADR-0041](0041-low-footprint-background-receive.md)、[ADR-0047](0047-decoupled-brand-and-open-source-readiness.md)、[ADR-0050](0050-email-translation-and-provider-plugins.md)
- **适用范围**：macOS 受管账户凭据存储（IMAP/SMTP 密码与 OAuth2 refresh token）；为后续 Windows `KekProvider` 提供跨平台存储底座

## 背景

[ADR-0015](0015-m3-7-account-management-and-credentials.md) 为每条受管账户凭据在 macOS Keychain 中写入独立的 generic password item（当前品牌服务名 `featherpost.account.credentials.v1`，账号属性 `<account-id>/<incoming|outgoing>/<revision>`，以及后续新增的 OAuth2 角色 `<account-id>/oauth_refresh/<credential_generation>`）。

在开源/免费分发的 **ad-hoc 预览版**场景下，macOS 真实登录钥匙串（`~/Library/Keychains/login.keychain-db`，`0x200` 分区格式）因缺少 Apple 签发证书的 Team ID，只能按二进制 `cdhash:` 写入分区 ACL（`partitionIdForProcess`）。PR #97 / #98 落地后，真实主机 `securityd` 日志证实同版本重启已实现 0 弹窗（3 条条目合计 15 ms 静默读取 + OAuth 静默刷新），但**每次升级到新的 ad-hoc 预览版**都会改变 `Featherpost Agent.app` 的 `cdhash`，导致系统为每条独立 Keychain 项各弹一次授权框——**O(N) 弹窗**（每账号 1–2 条凭据，20 个账号即 20–40 次弹窗，64 账号上限可达 64–128 次弹窗）。

> **战略前提**：一旦产品正式采用付费 **Apple Developer ID**（或本地 `Apple Development`）证书并保持稳定 Team ID 与 Designated Requirement，macOS 写入 `teamid:` 分区 ACL，现有结构也能在跨版本升级时获得 **0 弹窗**。本 ADR 的驱动力在于：① 开源/免费 ad-hoc 预览版需要长期维持良好升级体验（将 O(N) 降至 **1 次**）；② 为后续 Windows Credential Manager 凭据支持建立跨平台、可移植的加密底座。

### 备选方案的实证否决

在隔离临时 `HOME` 下的真实 macOS `0x200` 分区钥匙串（带 `partition_id` ACL）实测（实验 E1–E12）与源码核算否决了其余两类方案：

#### 1. 否决方案 1（单条 Keychain Bundle 存放全部凭据）

- **跨构建无读权却静默覆写（实测 E4 / E5，阻断）**：在 `0x200` 分区钥匙串上，新 ad-hoc 构建 `v2` 虽无权读取 `v1` 创建的条目（`-25293`），但调用 `SecItemUpdate` 却**无弹窗返回 `0` 并静默覆写数据**（E4）；覆写后 `v1` 与 `v2` 双方均变成 `-25293` 无法静默读取（E5）。若单条 Bundle 路径出现任何一次“读失败按空集合处理”的缺陷，**所有账号凭据会一次性静默清库**。
- **每次更新丢弃旧分区表（实测 E8，高危）**：即便用户已点「始终允许」（E7），`ItemImpl::updateSSGroup` 在每次 `SecItemUpdate` 时仍会重建数据组并丢弃旧构建的分区条目，使上一版本丧失可读性；OAuth2 refresh token 常规轮换频繁触发全量 `SecItemUpdate`，放大写冲突并破坏回滚可读性。
- **真实体积上限达 1.25 MiB 而非 512 KiB**：`crates/maild/src/account_catalog.rs` 已存在第三角色 `oauth_refresh` 且单条上限 **`MAX_OAUTH_SECRET_BYTES = 16,384` B**（加上独立 SMTP 密码 `4,096` B 为每账号 20 KiB，64 账号达 **`1,280 KiB` / `1.25 MiB`**）。实测 1.25 MiB Keychain 条目读取需 `51 ms`、更新需 `61 ms`（64 账号 OAuth 轮换搬运约 `80 MiB`）；相比之下，基于现有 `ring`（HKDF-SHA256 + AES-256-GCM）的本地 Vault 在 16 KiB 下解密 `0.07 ms` / 原子落盘 `8.9 ms`，在 1.25 MiB 下解密 `1.3 ms` / 落盘 `12.9 ms`（138 次位翻转/截断测试 0 次被误接受，`40/40` 次 `kill -9` 写入中断零损坏）。
- **会话中途锁钥匙串导致 OAuth RT 丢失**：`crates/maild/src/oauth.rs` 在服务端签发新 refresh token（并可能作废旧 token）后必须立刻持久化；方案 1 在会话中途遇钥匙串锁定时写回必然失败并丢弃新 RT。
- **「允许（Allow Once）」退化回 O(N)**：用户未点「始终允许」而点「允许」时，方案 1 后续读取与刷新仍反复触碰 Keychain（除非将全部明文凭据常驻内存，违背 ADR-0015 §5）。
- **无法移植到 Windows**：Windows `CREDENTIALW` 结构体单条凭据上限为 **`2,560` 字节**，连单条 4,096 B 密码都无法容纳，更不可能容纳全账号 Bundle。

#### 2. 否决方案 3（其他系统机制）

- **Data Protection Keychain**：Apple TN3137 要求带配置文件（Provisioning Profile）授权的 Keychain Access Group entitlement，ad-hoc 签名不可用；待采用正式 Developer ID 后可作为独立迁移再评估。
- **「允许所有应用」开放 ACL**：实测 **E3** 证明 `SecurityServerAcl::validate` 在通过普通 ACL 后仍执行 `validatePartition`，按 `cdhash:` 拦截并返回 `-25293`。
- **冻结独立 Helper 二进制持有凭据**：虽然永不重建的 Helper 能保持固定 `cdhash`，但无法以密码学方式鉴权 ad-hoc 调用方身份，等价于向同用户任意进程开放所有邮箱密码。
- **本地自签名稳定证书**：实测仍写入 `cdhash:` 分区 ACL（`partitionIdForProcess` 仅对 Apple 签发证书链返回 `teamid:`），跨构建仍弹窗。

## 决策

采纳**方案 2（单安装 add-only 32 字节根密钥 KEK + 受管私有目录整文件 AEAD 加密 `credentials.vault`）**，保持 `accounts.toml` **v3 不变**，不新增任何外部 crate 依赖。

### 1. Add-Only 32 字节根密钥（KEK）模型

- **独立 Keychain 服务名**：在 [`brand.toml`](../../brand.toml) 新增 `vault_key_service = "featherpost.account.vault-key.v1"`（派生为 `maild_brand::VAULT_KEY_SERVICE`），与旧服务名 `featherpost.account.credentials.v1` 彻底隔离，防止旧版 `v0.6.0-preview.5` 的孤儿凭据清理扫描误触 KEK。
- **按代码身份隔离的副本账号名**：每份 KEK 副本以 `<kek_id>/<owner_tag>` 存入本地用户文件型 Keychain（严禁设置 `kSecAttrSynchronizable`，拒绝跨搜索列表的歧义多匹配）：
  - `kek_id`：128 位 CSPRNG 随机数（32 位小写十六进制；Vault 文件头存原始 16 字节）；
  - `owner_tag`：16 位小写十六进制。运行时通过 `SecCodeCopySelf` 与 `SecCodeCopySigningInformation(kSecCSDynamicInformation)` 计算：若存在非空 `kSecCodeInfoTeamIdentifier`，取 `SHA-256(SecCodeCopyDesignatedRequirement 字节)` 前 16 位 hex；否则（ad-hoc 构建）取 `SHA-256(kSecCodeInfoUnique / cdhash)` 前 16 位 hex。同一套规则无缝覆盖 ad-hoc 与 Developer ID。
- **结构性禁止 `SecItemUpdate`**：KEK 模块（`crates/maild/src/credential_kek.rs`）**只暴露** `add_copy`、`read_copy`、`delete_copy`、`list_copies`（静默属性查询，含修改时间 `mdat`）与 `current_owner_tag`，**模块内严禁存在任何 `SecItemUpdate` 调用或符号**。借助实测 **E9**（`SecItemAdd` 冲突返回 `-25299` 且保持原项完好），从结构上彻底消灭 E4 跨构建静默覆写与 E8 分区表丢失风险。
- **解锁与按构建副本复制流程**（在单线程 `CredentialWorker` 上串行执行）：
  1. 从 `credentials.vault` 固定头偏移 `12..28` 读取 `kek_id`，静默调用 `list_copies(kek_id)`（实测 E2，零弹窗）；
  2. 若存在当前 `owner_tag` 的本构建副本，**仅读取该副本**；若读取失败立即停止，绝不回退尝试其他副本；
  3. 否则仅读取**最近修改的 1 份**异构建副本（即 ad-hoc 升级时的**唯一 1 次弹窗**）；
  4. 用该 32 字节 KEK 打开并验签 `credentials.vault` 证明密钥匹配，随后静默 `add_copy` 写入当前 `owner_tag` 副本并读回校验（实测 E10）；
  5. **保留最近 1 份上一构建副本**以支持单步无弹窗回滚，对其余更早的过期副本做尽力删除（忽略 `-25244`）。
  - 即使升级时用户仅点击「允许（Allow Once）」而非「始终允许」，本构建在解锁后已通过 `add_copy` 持有自己的副本，同版本再次启动依然保持 **0 弹窗**。

### 2. 整文件 AEAD 加密保险库（`credentials.vault`）

- **文件位置与目录契约**：由受管 `accounts.toml` 严格派生同目录兄弟文件 `credentials.vault`（`AppPaths.credentials_vault_file`，当前品牌默认位于 `~/Library/Application Support/featherpost/credentials.vault`）。空安装不创建文件；显式 `--config` / `FEATHERPOST_CONFIG` 或开发态 bare daemon 不激活该路径。**保持 `accounts.toml` `format_version = 3` 不变**。
- **文件安全与原子发布**：从 `account_catalog.rs` 抽出共享模块 `crates/maild/src/atomic_file.rs`，沿用相同私有文件纪律——当前 UID 拥有、普通文件、单硬链接、无符号链接穿越、Unix 权限 `0600`、私有 `0700` 父目录；同目录 `O_NOFOLLOW` 独占随机临时文件 → 全量写入 → `sync_all` → 原子 `rename` → 父目录 `sync_dir`（区分 `rename` 前失败与 `PostRenameSyncFailed`）。写者由 `CatalogLock`（跨进程独占）与单线程 `CredentialWorker`（进程内串行）保护。
- **v1 二进制线格式（零明文键索引、上限 4 MiB）**：

```text
magic(8 = "FPVAULT1") || version(u16 BE = 1) || suite(u16 BE = 1) || kek_id(16B) || seq(u64 BE) || salt(32B CSPRNG) || ct_len(u32 BE) || ciphertext || tag(16B)
```

- **零明文 Header**：文件头**不包含**任何账户 ID、角色名、revision 或条目列表；未解锁前复用 PR #97 已落地的 Studio 凭据三态（Vault 存在且静默 `list_copies` 副本数 `> 0` 时返回 `unknown`；Vault 不存在或 `list_copies` 成功确认副本数为 `0` 时返回 `missing`），解锁或写入成功后一次性填充内存中的已认证键集合。
- **密码学原语（零新增 crate）**：全部复用现有 `ring`、`getrandom` 与 `zeroize`：
  - 每次写入（包括失败重试）均由 `getrandom` 生成全新 32 字节随机 `salt`；
  - 派生一次性文件密钥：`HKDF-SHA256(salt, ikm = KEK(32B), info = b"featherpost.vault.file-key.v1" || kek_id(16B))` → 32 字节 `AES-256-GCM` 密钥；
  - 使用全零 12 字节 nonce（因每次写入密钥唯一），**将 `ciphertext` 之前的全部 72 字节头部（`magic..ct_len`）作为 AAD 整体认证**；
  - 未知 `magic`、`version` 或 `suite` 一律 fail-closed，绝不重写或清理磁盘文件。
- **紧凑二进制明文记录（防 serde 堆残留）**：明文主体不采用 JSON 字符串，而是紧凑二进制流，全部在 `Zeroizing` 缓冲中编解码并在使用后立即清零：
  - 布局：`count(u32 BE)` + 严格按 `attr` 字典序升序、去重的记录序列：`{ attr_len(u16 BE), attr(UTF-8), flags(u8), legacy_mdat(i64 BE), migrated_launch(16B), secret_len(u32 BE), secret(bytes) }`；
  - 硬上限与校验：文件总长 `<= 4 MiB`，记录数 `<= 384`，单条秘密 `secret_len <= MAX_OAUTH_SECRET_BYTES`（`16,384` B），零尾随字节，任何重复、越界、乱序或校验失败在返回数据前整体拒绝。

### 3. 显式安全契约（对 ADR-0015 §§5–6 的规范性修订）

> **规范性条款**：在 macOS 上，受管邮件账户凭据（密码与 OAuth2 refresh token）经由整文件 AEAD 加密存储于受管私有配置目录下的 `credentials.vault`（`0600`），仅其随机 256 位根密钥（KEK）以 add-only 条目形式存放于本地文件型 Keychain（服务名 `featherpost.account.vault-key.v1`）。解锁会话期间，32 字节 KEK 可驻留在 `CredentialWorker` 的可清零内存中，并在进程退出、显式锁定、锁屏或系统休眠时立即调用 `lock_session()` 清零；各账户的密码与 OAuth2 refresh token 仍保持按需短生命周期解密并尽快清零，不常驻内存，亦不进入 `accounts.toml`、SQLite、日志、崩溃标注或任何 API 响应。

- **坦诚的安全权衡**：
  - 一次授权或进程内存失陷将覆盖全部账户（方案 1 与方案 2 的共性）；且 KEK 泄露可解密此后同一 KEK 加密的后续 Vault 快照。
  - 磁盘或备份上的 `credentials.vault` 虽允许同用户进程在无 Keychain 弹窗的情况下复制密文或观察文件体积/mtime，但在缺乏 Keychain KEK 时无法还原任何明文凭据；同时受 `0600` 权限与私有目录边界保护。
  - 常规 OAuth2 refresh token 轮换在会话已解锁后无需再次访问 Keychain，消除会话中途锁钥匙串导致的已轮换 RT 丢失问题。
- **进程级粘性 KEK 失败（Sticky Failure）**：
  - Keychain 返回 `-128`（`UserCanceled`）或 `-25293`（`AuthDenied`）时，在全进程范围内对**所有账户**立即锁存失败态，阻止第 2..N 次连环弹窗；
  - 仅在用户显式触发同步、重连、重新授权或更新凭据调用 `user_retry()`（覆盖密码账户与 OAuth2 账户全部入口）后才清除粘性态并恢复尝试；
  - 钥匙串锁定或不可交互（`-25308` / `-25291` → `Unavailable`）按正常退避共享单飞重试，绝不将凭据误判为 `missing`。

### 4. 零数据丢失懒迁移状态机与同版本第 2 次启动清理

#### 4.1 懒迁移状态机（`S0 -> S1 -> S2 -> S3`）

- **核心不变量**：`accounts.toml` 引用的每一条逻辑凭据（含 `incoming`、`outgoing` 与 `oauth_refresh`），在任意崩溃、强杀、磁盘满或用户取消点，至少在 `legacy` Keychain 或已认证 `credentials.vault` 之一中完整持久化。
- **懒迁移策略**：升级至本设计后的首次启动不弹出侵入式批量向导；`MigratingStore::load` 对已启用账户按需迁移（仅触发与 `preview.5` 相同的一次性 N 次授权），休眠/禁用账户或独立 SMTP 密码留待首次启用/发信（或设置页显式补迁入口）时再迁。
- **四阶段转移**：

| 状态 | `credentials.vault` | Legacy Keychain | 语义与崩溃/取消结果 |
| --- | --- | --- | --- |
| **S0** | 无 | 有 | 未迁移；任意失败无副作用，重试仍读 legacy |
| **S1** | 写入中 | 有 | 读 legacy 并原子发布 Vault；`rename` 原子性保证崩溃落点非 S0 即 S2 |
| **S2** | 有 | 有 | 双存在：优先读 Vault，记录 `migrated_launch` 与 `legacy_mdat`；若曾回退旧版且旧版就地刷新了 OAuth RT 致 `mdat > legacy_mdat`，优先读 legacy 并重新迁入 Vault |
| **S3** | 有 | 已删 | 迁移完成，仅 Vault 权威 |

- **部分取消示例**：用户共有 3 个账户，批准 1、2 后在第 3 个弹窗点击取消 → 1、2 已安全落盘 Vault，3 标记需授权且旧条目原封不动；下次启动静默读取 KEK，仅对第 3 个弹 1 次完成收口。
- **KEK 创建顺序**：先 `add_copy` 写入 KEK 并读回验证，再原子发布引用该 `kek_id` 的 `credentials.vault`；中间崩溃仅留下未被引用的 KEK 副本，所有 legacy 条目完好无损。

#### 4.2 同版本第 2 次启动安全清理（受 E6 / E7 物理约束）

- **必须与迁移同版本发布**：实测 **E6** 证明“后续的新 ad-hoc 构建”删除老构建的 legacy 条目会遭 macOS 拒绝并返回 **`-25244`**，唯有在迁移当版获得「始终允许」的**同一构建**具备删除权限（实测 **E7**）。因此迁移逻辑与清理逻辑必须在**同一个预览版**交付，绝不可推迟到下一个版本。
- **两段安全阀（`S2 -> S3`）**：绝不在首次迁移当次启动删旧，而是在**同一构建的第 2 次及之后启动**且启动加载稳定后（`after_startup_settled`），同时满足以下三条件才删除对应 legacy 条目：
  1. 该条目在本次启动中已从 `credentials.vault` 通过 AEAD 验签读取；
  2. 记录中的 `migrated_launch` 与本次启动 ID 不同（证明至少跨过一次干净重启）；
  3. legacy 条目当前修改时间仍等于迁移时记录的 `legacy_mdat`（防止误删回滚后被旧版更新过的较新凭据）。
- **`-25244` 兜底处理**：若用户迁移时仅点了「允许（Allow Once）」导致 `SecItemDelete` 返回 `-25244`：
  - 条目仍被 `accounts.toml` 引用时：**保留原条目不动**（不放大风险）；
  - 条目已不再被任何 profile 引用（账户已移除或密码/代次已轮换）时：利用实测 **E4** 执行 **1 字节覆写抹密**，清除旧秘密内容（**严禁**对任何仍被引用的键执行该操作）。
- **孤儿凭据延迟裁剪**：`sweep_orphan_credentials()` 继续保留全部防误删守卫（目录存在、非空、完整枚举、规范键），且持有 `mutation_lock` 期间绝不触发 KEK 解锁；Vault 内孤儿键先进入内存待裁剪列表，待下一次已认证打开/写入时执行裁剪，且 `save(key)` 必须将 `key` 从待裁剪列表中移出（避免崩溃残留 revision `n+1` 在下次编辑复用同一 revision 时被误删）。

### 5. 孤儿 Vault 恢复契约（`credentials.vault.orphaned`）

- 若 `credentials.vault` 存在，但**成功执行**的静默 `list_copies(kek_id)` 确认 KEK 副本数为 **`0`**（例如用户重置了钥匙串、或仅恢复应用数据目录而未恢复钥匙串）：
  - **严禁**自动生成新 KEK 覆盖现有 `credentials.vault`；
  - 将账户凭据状态汇报为 `missing`（`needs_credentials`），引导用户恢复钥匙串或重新输入凭据；
  - 仅当用户显式保存新凭据时，守护进程才将无法打开的旧文件重命名为同目录的 `credentials.vault.orphaned`（仅保留 1 份，防止静默丢弃），再创建全新 KEK 与 `credentials.vault`。
- 钥匙串处于锁定（`-25308`）、拒绝（`-25293`）或取消（`-128`）状态时，绝不视为副本数为 0，也绝不触发 `credentials.vault.orphaned` 归档。

### 6. 保持不变的不变量与未来演进

- **零明文泄漏与零明文回退**：秘密永不进入 `accounts.toml`、SQLite、日志或 API 响应；Vault/KEK 不可用时 fail-closed，永不回退 TOML 明文。
- **零新增依赖（ADR-0050 依赖预算）**：不修改 `Cargo.toml` / `Cargo.lock`，`cargo tree --offline --locked -p maild -e normal | wc -l` 保持 **`<= 464`**（当前精确 `464`）。
- **既有逻辑键与事务顺序不变**：`<account-id>/<incoming|outgoing>/<revision>` 与 `<account-id>/oauth_refresh/<credential_generation>` 命名、revision staging 顺序（先持久化新凭据 → 原子发布 `accounts.toml` → 切换 runtime → 删除旧 revision）与 `disk_may_reference_staged` 回滚语义全部沿用，仅将底层持久化目标由单条 Keychain item 替换为 `credentials.vault`。
- **平滑过渡至 0 弹窗 Developer ID**：未来切入 Apple Developer ID / `Apple Development` 签名后，首个签名版读旧 ad-hoc KEK 副本弹 1 次并按 `SHA-256(designated_requirement)` 写入稳定副本，后续同 Team ID 与匹配 Designated Requirement 的每次升级均为 **0 弹窗**。
- **Windows 可移植性**：Vault 编解码与 `VaultStore<K: KekProvider>` 保持平台中立；未来实现 Windows Credential Manager 仅需为 `KekProvider` 存入 32 字节 KEK（远低于 `CREDENTIALW` 2,560 字节上限），跨平台加密与恢复语义完全复用。

## 实施切片与验收门禁

1. **PR 1（纯基础模块，零生产行为变更）**：新增 `brand.toml` `vault_key_service` 与 `sync-brand.sh` 派生；`maild-paths` 派生 `credentials_vault_file`；抽出 `atomic_file.rs`；实现 `credential_kek.rs`（`KekProvider`、`MacosKekProvider`、`MemoryKekProvider`，零 `SecItemUpdate`）与 `credential_vault.rs`（`FPVAULT1` 编解码、AEAD、单测与隔离 `HOME` `0x200` 钥匙串 `#[ignore]` 回归），不接入生产 `platform_store_for()`。
2. **PR 2（ADR-0053 切换与迁移）**：接入 `MigratingStore`、按构建 KEK 副本、进程级粘性失败、`user_retry()` 全入口（含密码与 OAuth 账户）、延迟孤儿裁剪与全套故障注入单测。
3. **PR 3（同版本清理与文档，必须与 PR 2 同预览版发布）**：第 2 次启动 `legacy_mdat` 校验清理、未引用条目 `-25244` 1 字节覆写抹密、运维/恢复/测试文档与 Release Notes（提示用户“本次升级为最后一次按账号逐一授权，后续预览版升级只需 1 次”）。
4. **发布硬门禁（人工真机双升级验收）**：在**独立隔离的 macOS 用户账户**上执行 `v0.6.0-preview.5`（3 账号）→ 升级版 #1（验证一次性 N 次授权 + 同版重启 0 弹窗 + 第 2 次启动清理）→ 升级版 #2（验证 **严格 1 次弹窗**，覆盖 Always Allow / Allow Once / Cancel / Deny / 锁定钥匙串），核对 `securityd` 统一日志，同时确认 `cargo tree --offline --locked -p maild -e normal == 464` 且 ADR-0041 `footprint_bench` 与冷启动无回退。完整验收清单见 [`../testing/README.md`](../testing/README.md) 与 [`../../packaging/macos/README.md`](../../packaging/macos/README.md)。

## 回滚（修订 ADR-0015「回滚」节）

- **在 Vault 版本之间单步回滚**：因新构建保留最近 1 份上一构建 KEK 副本，单步回滚回上一个 Vault 构建为 **0 弹窗**（更早版本为 1 次弹窗）。
- **清理前（S2）回滚回 `v0.6.0-preview.5`**：`accounts.toml` 仍为 v3 且 legacy Keychain 条目仍在，旧版可继续使用；若期间在 Vault 版中轮换过 OAuth2 refresh token，可能需要重新授权；再次升级回 Vault 版时，若旧版更新了某条 legacy 项使 `mdat > legacy_mdat`，Vault 版会自动识别并重新迁入最新值。
- **清理后（S3）回滚回 `v0.6.0-preview.5`**：旧版无法读取 `credentials.vault`，账户安全进入 `needs_credentials`，不丢失邮件与配置；用户在旧版重输凭据会推进 `accounts.toml` revision，再次升级回 Vault 版时新 revision 会自然迁入，无错配风险。
- **自动删除边界修订**：允许在迁移副本经同一构建跨两次启动验证（且 `legacy_mdat` 一致）后自动删除对应的旧 `featherpost.account.credentials.v1` 条目；对于已弃用且删除返回 `-25244` 的未引用旧条目，允许执行 1 字节覆写抹密。除上述条件外，任何回滚、配置损坏或 KEK 缺失场景均**严禁**自动删除或覆盖 `accounts.toml`、`credentials.vault` 或 Keychain 项。

## 后果

- **收益**：在零新增依赖、零 `accounts.toml` schema 升级、零明文回退与零热路径明文索引的前提下，将 macOS ad-hoc 预览版跨版本升级弹窗从 O(N) 降至 **1 次**，同版本重启（含 Allow Once）降至 **0 次**，消除 OAuth 轮换遇锁丢 token 与 E4 静默清库风险，并为 Developer ID 0 弹窗与 Windows 凭据存储铺平道路。
- **代价**：新增 Vault 加密编解码与 `atomic_file.rs` 持久层代码；解锁会话期间内存持有 32 字节 KEK；首次迁入本设计的过渡版本仍不可避免触发一次性 N 次旧条目授权，且旧条目清理必须随同一预览版交付。
