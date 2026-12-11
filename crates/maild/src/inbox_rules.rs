//! inbox_rules：最小扁平收件箱规则引擎与 `inbox_rules.toml` 侧车持久化（ADR-0052）。
//!
//! 纪律逐条对齐 `plugin_state.toml` / `reading_policy.toml`：
//! - 活动配置同目录 `inbox_rules.toml`，`0600` 权限、单硬链接、拒符号链接、64 KiB 上限；
//! - 未知 `format_version` 或损坏文件 fail-closed（读返回空规则、写拒绝且**绝不覆盖**磁盘）；
//! - 临时文件 + fsync + 原子 rename + 父目录 fsync；
//! - 内存态用 `RwLock<InboxRulesState>` 缓存已编译匹配器（`< 16 KiB`），匹配热路径零 SQLite 锁；
//! - 发件人/域名匹配一律通过 `mailparse::addrparse` 提取首个 `SingleInfo.addr`（防显示名伪造）。

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use cordis::Service;
use mailparse::MailAddr;
use serde::{Deserialize, Serialize};

use crate::pending::MessageFlag;
use crate::store::Store;

/// 侧车文件名（活动配置同目录）。
pub const INBOX_RULES_FILE: &str = "inbox_rules.toml";
const FORMAT_VERSION: u64 = 1;
const MAX_RULES_BYTES: u64 = 64 * 1024;
/// 单进程允许的规则条数上限。
pub const MAX_INBOX_RULES: usize = 100;
/// 规则 ID 最大字节数。
pub const MAX_RULE_ID_BYTES: usize = 64;
/// 规则匹配模式最大字节数。
pub const MAX_PATTERN_BYTES: usize = 256;
/// 规则作用域账户名最大字节数。
pub const MAX_ACCOUNT_BYTES: usize = 128;
/// 规则目标文件夹名最大字节数（与 API `MAX_FOLDER_NAME_BYTES` 一致）。
pub const MAX_FOLDER_BYTES: usize = 512;
const MAX_DOMAIN_BYTES: usize = 253;
/// 单次安全收件箱回填（backfill）的硬上限（按最新邮件优先）。
pub const MAX_BACKFILL_BATCH: usize = 500;

/// 匹配维度（无正则、零 ReDoS）。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuleMatchKind {
    /// 精确匹配发件人地址（小写 `local@domain`，来自 `mailparse::addrparse`）。
    Sender,
    /// 精确域名或子域匹配（`host == pat || host.ends_with(".{pat}")`）。
    Domain,
    /// 主题大小写不敏感子串匹配。
    SubjectContains,
}

/// 规则动作（First-Match-Wins）。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum RuleAction {
    MarkRead,
    Archive,
    MoveToFolder { folder: String },
    MuteNotify,
}

fn default_enabled() -> bool {
    true
}

/// 单条扁平收件箱规则。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxRule {
    pub id: String,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    pub match_kind: RuleMatchKind,
    pub pattern: String,
    pub action: RuleAction,
}

/// 规则集合快照（含乐观并发 `revision`）。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxRulesSnapshot {
    pub revision: u64,
    pub rules: Vec<InboxRule>,
}

/// 磁盘侧车形态。
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    format_version: u64,
    #[serde(default)]
    revision: u64,
    #[serde(default)]
    rules: Vec<InboxRule>,
}

/// 规则写入/校验错误。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboxRulesError {
    Invalid(String),
    Conflict { current_revision: u64 },
    Unavailable(String),
    Io(String),
}

impl std::fmt::Display for InboxRulesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(reason) => f.write_str(reason),
            Self::Conflict { current_revision } => {
                write!(f, "收件箱规则版本冲突（当前 revision = {current_revision}）")
            }
            Self::Unavailable(reason) => write!(f, "收件箱规则文件停摆: {reason}"),
            Self::Io(reason) => write!(f, "收件箱规则写入失败: {reason}"),
        }
    }
}

impl std::error::Error for InboxRulesError {}

#[derive(Clone, Debug)]
struct CompiledRule {
    enabled: bool,
    account: Option<String>,
    match_kind: RuleMatchKind,
    /// 对于 `Sender` / `Domain` 为已规范化小写串；对于 `SubjectContains` 为预转小写的匹配串。
    pattern_lower: String,
    action: RuleAction,
}

impl CompiledRule {
    fn from_normalized(rule: &InboxRule) -> Self {
        let pattern_lower = match rule.match_kind {
            RuleMatchKind::Sender | RuleMatchKind::Domain => rule.pattern.clone(),
            RuleMatchKind::SubjectContains => rule.pattern.to_lowercase(),
        };
        Self {
            enabled: rule.enabled,
            account: rule.account.clone(),
            match_kind: rule.match_kind,
            pattern_lower,
            action: rule.action.clone(),
        }
    }

    fn matches(&self, account: &str, sender_addr: Option<&str>, subject_lower: Option<&str>) -> bool {
        if let Some(ref scoped) = self.account {
            if scoped != account {
                return false;
            }
        }
        match self.match_kind {
            RuleMatchKind::Sender => sender_addr.is_some_and(|addr| addr == self.pattern_lower),
            RuleMatchKind::Domain => sender_addr
                .and_then(domain_of_addr)
                .is_some_and(|host| domain_matches(host, &self.pattern_lower)),
            RuleMatchKind::SubjectContains => {
                subject_lower.is_some_and(|subj| subj.contains(&self.pattern_lower))
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
struct CompiledInboxRules {
    revision: u64,
    rules: Vec<InboxRule>,
    compiled: Vec<CompiledRule>,
}

impl CompiledInboxRules {
    fn new(revision: u64, rules: Vec<InboxRule>) -> Self {
        let compiled = rules.iter().map(CompiledRule::from_normalized).collect();
        Self {
            revision,
            rules,
            compiled,
        }
    }

    fn match_first(&self, account: &str, sender: &str, subject: &str) -> Option<RuleAction> {
        if self.compiled.is_empty() {
            return None;
        }
        let mut sender_addr: Option<Option<String>> = None;
        let mut subject_lower: Option<String> = None;

        for rule in &self.compiled {
            if !rule.enabled {
                continue;
            }
            if let Some(ref scoped) = rule.account {
                if scoped != account {
                    continue;
                }
            }
            let matched = match rule.match_kind {
                RuleMatchKind::Sender | RuleMatchKind::Domain => {
                    let addr = sender_addr
                        .get_or_insert_with(|| extract_sender_addr(sender))
                        .as_deref();
                    rule.matches(account, addr, None)
                }
                RuleMatchKind::SubjectContains => {
                    let subj = subject_lower.get_or_insert_with(|| subject.to_lowercase());
                    rule.matches(account, None, Some(subj.as_str()))
                }
            };
            if matched {
                return Some(rule.action.clone());
            }
        }
        None
    }
}

enum InboxRulesState {
    Ready(CompiledInboxRules),
    /// 磁盘文件损坏/未来版本/权限不安全：读返回空规则、写拒绝且绝不覆盖磁盘文件。
    Unavailable(String),
}

/// 收件箱扁平规则服务：内存 `RwLock<CompiledInboxRules>` 零 SQLite 锁匹配 + 0600 原子落盘。
pub struct InboxRulesService {
    path: Option<PathBuf>,
    state: RwLock<InboxRulesState>,
}

impl Service for InboxRulesService {
    fn name(&self) -> &'static str {
        "inbox.rules"
    }
}

impl InboxRulesService {
    /// 纯内存模式（供未配置文件路径的单测与临时实例使用）。
    pub fn ephemeral() -> Self {
        Self {
            path: None,
            state: RwLock::new(InboxRulesState::Ready(CompiledInboxRules::default())),
        }
    }

    /// 从磁盘加载 `inbox_rules.toml`；文件不存在 → 空 Ready（首次安装不制造状态文件）。
    pub fn open(path: PathBuf) -> Self {
        let state = match load_file(&path) {
            Ok((revision, rules)) => {
                InboxRulesState::Ready(CompiledInboxRules::new(revision, rules))
            }
            Err(reason) => {
                eprintln!(
                    "[maild/inbox_rules] {} 无法加载，收件箱规则停摆（读返回空、写拒绝、文件不覆盖）: {reason}",
                    path.display()
                );
                InboxRulesState::Unavailable(reason)
            }
        };
        Self {
            path: Some(path),
            state: RwLock::new(state),
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 服务是否处于可用态（未因侧车损坏而停摆）。
    pub fn is_ready(&self) -> bool {
        matches!(&*self.state.read().unwrap(), InboxRulesState::Ready(_))
    }

    /// 写入是否会持久化到磁盘（挂载了路径且未停摆）。
    pub fn is_persisted(&self) -> bool {
        self.path.is_some() && self.is_ready()
    }

    /// 读取当前规则快照。停摆时返回空规则、`revision = 0`。
    pub fn snapshot(&self) -> InboxRulesSnapshot {
        match &*self.state.read().unwrap() {
            InboxRulesState::Ready(compiled) => InboxRulesSnapshot {
                revision: compiled.revision,
                rules: compiled.rules.clone(),
            },
            InboxRulesState::Unavailable(_) => InboxRulesSnapshot::default(),
        }
    }

    /// 热路径匹配：零 SQLite 锁、First-Match-Wins。停摆时返回 `None`。
    pub fn match_first(&self, account: &str, sender: &str, subject: &str) -> Option<RuleAction> {
        match &*self.state.read().unwrap() {
            InboxRulesState::Ready(compiled) => compiled.match_first(account, sender, subject),
            InboxRulesState::Unavailable(_) => None,
        }
    }

    /// 原子校验并替换整组规则；支持乐观并发 `expected_revision` 检查。
    pub fn set_rules(
        &self,
        rules: Vec<InboxRule>,
        expected_revision: Option<u64>,
    ) -> Result<InboxRulesSnapshot, InboxRulesError> {
        let normalized = validate_rules(&rules).map_err(InboxRulesError::Invalid)?;
        let mut guard = self.state.write().unwrap();
        let current_revision = match &*guard {
            InboxRulesState::Ready(compiled) => compiled.revision,
            InboxRulesState::Unavailable(reason) => {
                return Err(InboxRulesError::Unavailable(reason.clone()));
            }
        };
        if let Some(expected) = expected_revision {
            if expected != current_revision {
                return Err(InboxRulesError::Conflict { current_revision });
            }
        }
        let next_revision = current_revision.saturating_add(1);
        if let Some(ref path) = self.path {
            save_file(path, next_revision, &normalized).map_err(InboxRulesError::Io)?;
        }
        *guard = InboxRulesState::Ready(CompiledInboxRules::new(next_revision, normalized.clone()));
        Ok(InboxRulesSnapshot {
            revision: next_revision,
            rules: normalized,
        })
    }
}

/// 侧车文件路径（活动配置同目录）。
pub fn rules_path_for(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .join(INBOX_RULES_FILE)
}

/// 从 RFC 5322 `From` 头提取首个 `SingleInfo.addr` 并转小写（防显示名伪造）。
///
/// 例如 `"boss@corp.com" <spam@evil.test>` 只会返回 `Some("spam@evil.test")`。
pub fn extract_sender_addr(sender: &str) -> Option<String> {
    let trimmed = sender.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = mailparse::addrparse(trimmed).ok()?;
    for entry in parsed.iter() {
        match entry {
            MailAddr::Single(info) => {
                let addr = info.addr.trim();
                if is_plausible_extracted_addr(addr) {
                    return Some(addr.to_ascii_lowercase());
                }
            }
            MailAddr::Group(group) => {
                for info in &group.addrs {
                    let addr = info.addr.trim();
                    if is_plausible_extracted_addr(addr) {
                        return Some(addr.to_ascii_lowercase());
                    }
                }
            }
        }
    }
    None
}

fn is_plausible_extracted_addr(addr: &str) -> bool {
    let Some((local, domain)) = addr.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !addr.chars().any(char::is_whitespace)
}

fn domain_of_addr(addr_lower: &str) -> Option<&str> {
    let (_, domain) = addr_lower.split_once('@')?;
    if domain.is_empty() || domain.contains('@') {
        return None;
    }
    Some(domain)
}

fn domain_matches(host_lower: &str, pattern_lower: &str) -> bool {
    if host_lower == pattern_lower {
        return true;
    }
    host_lower.len() > pattern_lower.len()
        && host_lower.ends_with(pattern_lower)
        && host_lower.as_bytes()[host_lower.len() - pattern_lower.len() - 1] == b'.'
}

/// 单条规则匹配（同时用于实时投递与历史回填，确保零语义漂移）。
pub fn matches_rule(rule: &InboxRule, account: &str, sender: &str, subject: &str) -> bool {
    let Ok(normalized) = validate_rule(rule) else {
        return false;
    };
    let compiled = CompiledRule::from_normalized(&normalized);
    matches_compiled(&compiled, account, sender, subject)
}

fn matches_compiled(rule: &CompiledRule, account: &str, sender: &str, subject: &str) -> bool {
    if let Some(ref scoped) = rule.account {
        if scoped != account {
            return false;
        }
    }
    match rule.match_kind {
        RuleMatchKind::Sender | RuleMatchKind::Domain => {
            let addr = extract_sender_addr(sender);
            rule.matches(account, addr.as_deref(), None)
        }
        RuleMatchKind::SubjectContains => {
            let subj = subject.to_lowercase();
            rule.matches(account, None, Some(subj.as_str()))
        }
    }
}

/// 校验并规范化一整组规则（条数上限、ID 唯一性与字符集、每条规则语法与安全不变量）。
pub fn validate_rules(rules: &[InboxRule]) -> Result<Vec<InboxRule>, String> {
    if rules.len() > MAX_INBOX_RULES {
        return Err(format!("规则数量超过 {MAX_INBOX_RULES} 条上限"));
    }
    let mut seen_ids = HashSet::with_capacity(rules.len());
    let mut normalized = Vec::with_capacity(rules.len());
    for rule in rules {
        let item = validate_rule(rule)?;
        if !seen_ids.insert(item.id.clone()) {
            return Err(format!("规则 id 重复: {}", item.id));
        }
        normalized.push(item);
    }
    Ok(normalized)
}

/// 校验并规范化单条规则。
pub fn validate_rule(rule: &InboxRule) -> Result<InboxRule, String> {
    if rule.id.is_empty()
        || rule.id.len() > MAX_RULE_ID_BYTES
        || !rule
            .id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(format!(
            "规则 id 无效（仅允许 1..={MAX_RULE_ID_BYTES} 字节 ASCII [A-Za-z0-9_-]）: {:?}",
            rule.id
        ));
    }

    let account = match &rule.account {
        Some(raw) => {
            if raw.chars().any(char::is_control) {
                return Err("规则 account 不能包含控制字符".into());
            }
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.len() > MAX_ACCOUNT_BYTES {
                return Err(format!(
                    "规则 account 长度必须在 1..={MAX_ACCOUNT_BYTES} 字节内"
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };

    if rule.pattern.chars().any(char::is_control) {
        return Err("规则 pattern 不能包含控制字符".into());
    }
    let trimmed_pattern = rule.pattern.trim();
    if trimmed_pattern.is_empty() || trimmed_pattern.len() > MAX_PATTERN_BYTES {
        return Err(format!(
            "规则 pattern 长度必须在 1..={MAX_PATTERN_BYTES} 字节内"
        ));
    }

    let pattern = match rule.match_kind {
        RuleMatchKind::Sender => validate_sender_pattern(trimmed_pattern)?,
        RuleMatchKind::Domain => validate_domain_pattern(trimmed_pattern)?,
        RuleMatchKind::SubjectContains => trimmed_pattern.to_string(),
    };

    let action = match &rule.action {
        RuleAction::MarkRead => RuleAction::MarkRead,
        RuleAction::Archive => RuleAction::Archive,
        RuleAction::MuteNotify => RuleAction::MuteNotify,
        RuleAction::MoveToFolder { folder } => {
            if account.is_none() {
                return Err("move_to_folder 规则必须指定具体 account".into());
            }
            if folder.chars().any(char::is_control) {
                return Err("目标文件夹名不能包含控制字符".into());
            }
            if folder.trim().is_empty() || folder.len() > MAX_FOLDER_BYTES {
                return Err(format!(
                    "目标文件夹名必须是非空且不超过 {MAX_FOLDER_BYTES} 字节的字符串"
                ));
            }
            if folder.trim().eq_ignore_ascii_case("INBOX") {
                return Err("目标文件夹不能为 INBOX（防止自移动循环）".into());
            }
            RuleAction::MoveToFolder {
                folder: folder.clone(),
            }
        }
    };

    Ok(InboxRule {
        id: rule.id.clone(),
        enabled: rule.enabled,
        account,
        match_kind: rule.match_kind,
        pattern,
        action,
    })
}

fn validate_sender_pattern(trimmed: &str) -> Result<String, String> {
    let lower = trimmed.to_ascii_lowercase();
    if lower.chars().any(char::is_whitespace) {
        return Err(format!("发件人地址不能包含空白字符: {trimmed:?}"));
    }
    let Some((local, domain)) = lower.split_once('@') else {
        return Err(format!("发件人地址必须为 local@domain 形态: {trimmed:?}"));
    };
    if local.is_empty() || domain.is_empty() || domain.contains('@') {
        return Err(format!("发件人地址必须恰好包含一个 `@`: {trimmed:?}"));
    }
    if local.len() > 64 || !local.is_ascii() {
        return Err(format!("发件人地址本地部分无效: {trimmed:?}"));
    }
    validate_hostname(domain)?;
    Ok(lower)
}

fn validate_domain_pattern(trimmed: &str) -> Result<String, String> {
    let stripped = trimmed
        .strip_prefix('@')
        .or_else(|| trimmed.strip_prefix('.'))
        .unwrap_or(trimmed);
    let lower = stripped.to_ascii_lowercase();
    validate_hostname(&lower)?;
    Ok(lower)
}

fn validate_hostname(host: &str) -> Result<(), String> {
    if host.is_empty() || host.len() > MAX_DOMAIN_BYTES {
        return Err(format!("域名长度无效: {host:?}"));
    }
    if !host.contains('.') {
        return Err(format!("域名必须包含 `.`（禁止裸顶级域）: {host:?}"));
    }
    if host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return Err(format!("域名格式无效: {host:?}"));
    }
    for label in host.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(format!("域名包含非法字符或标签: {host:?}"));
        }
    }
    Ok(())
}

// —— 安全收件箱回填（仅限 inbox、Rust 侧同源匹配、单批上限 500） ——

/// `previewInboxRuleBackfill` 结果。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BackfillPreview {
    pub matched: usize,
    pub cap: usize,
    pub truncated: bool,
}

/// `applyInboxRuleBackfill` 结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BackfillApplyResult {
    pub matched: usize,
    pub queued: usize,
    pub unchanged: usize,
    pub remaining: usize,
    pub truncated: bool,
    pub archive_unavailable: bool,
    /// 实际入队了写操作的账户名列表（供调用方唤醒写队列并广播 `MailboxChanged`）。
    pub affected_accounts: Vec<String>,
}

struct BackfillScan {
    total_matched: usize,
    /// 最多 `MAX_BACKFILL_BATCH` 条最新匹配项 `(account, folder, uid)`。
    batch: Vec<(String, String, String)>,
}

fn scan_matching_inbox_messages(
    store: &Store,
    normalized_rule: &InboxRule,
) -> Result<BackfillScan, rusqlite::Error> {
    let compiled = CompiledRule::from_normalized(normalized_rule);
    let only_unseen = matches!(normalized_rule.action, RuleAction::MarkRead);
    let mut total_matched = 0usize;
    let mut batch: Vec<(String, String, String)> = Vec::new();

    store.scan_inbox_messages(
        normalized_rule.account.as_deref(),
        only_unseen,
        |account, folder, uid, sender, subject| {
            if matches_compiled(&compiled, account, sender, subject) {
                total_matched += 1;
                if batch.len() < MAX_BACKFILL_BATCH {
                    batch.push((account.to_string(), folder.to_string(), uid.to_string()));
                }
            }
        },
    )?;

    Ok(BackfillScan {
        total_matched,
        batch,
    })
}

/// 预览单条规则对现有收件箱邮件的命中数（只读、零副作用）。
pub fn preview_backfill(
    store: &Store,
    rule: &InboxRule,
) -> Result<BackfillPreview, InboxRulesError> {
    let normalized = validate_rule(rule).map_err(InboxRulesError::Invalid)?;
    if matches!(normalized.action, RuleAction::MuteNotify) {
        return Ok(BackfillPreview {
            matched: 0,
            cap: MAX_BACKFILL_BATCH,
            truncated: false,
        });
    }
    let scan = scan_matching_inbox_messages(store, &normalized)
        .map_err(|error| InboxRulesError::Io(format!("扫描收件箱失败: {error}")))?;
    Ok(BackfillPreview {
        matched: scan.total_matched,
        cap: MAX_BACKFILL_BATCH,
        truncated: scan.total_matched > MAX_BACKFILL_BATCH,
    })
}

/// 对现有收件箱邮件执行单批安全回填（最多 [`MAX_BACKFILL_BATCH`] 条最新邮件）。
pub fn apply_backfill(
    store: &Store,
    rule: &InboxRule,
    now: u64,
) -> Result<BackfillApplyResult, InboxRulesError> {
    let normalized = validate_rule(rule).map_err(InboxRulesError::Invalid)?;
    if matches!(normalized.action, RuleAction::MuteNotify) {
        return Ok(BackfillApplyResult::default());
    }
    let scan = scan_matching_inbox_messages(store, &normalized)
        .map_err(|error| InboxRulesError::Io(format!("扫描收件箱失败: {error}")))?;
    let matched = scan.total_matched;
    let remaining = matched.saturating_sub(scan.batch.len());
    let truncated = remaining > 0;

    if scan.batch.is_empty() {
        return Ok(BackfillApplyResult {
            matched,
            queued: 0,
            unchanged: 0,
            remaining,
            truncated,
            archive_unavailable: false,
            affected_accounts: Vec::new(),
        });
    }

    // 按 (account, folder) 分组批量入队，保持单事务内高效提交。
    let mut grouped: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (account, folder, uid) in scan.batch {
        grouped.entry((account, folder)).or_default().push(uid);
    }

    let mut queued = 0usize;
    let mut unchanged = 0usize;
    let mut archive_unavailable = false;
    let mut affected_accounts_set: HashSet<String> = HashSet::new();

    for ((account, folder), uids) in grouped {
        match &normalized.action {
            RuleAction::MarkRead => {
                let receipt = store
                    .queue_flag_receipt(&account, &folder, &uids, MessageFlag::Seen, true, now)
                    .map_err(|error| InboxRulesError::Io(format!("回填入队失败: {error}")))?;
                if !receipt.queued_uids.is_empty() {
                    queued += receipt.queued_uids.len();
                    affected_accounts_set.insert(account);
                }
                unchanged += receipt.unchanged_uids.len();
            }
            RuleAction::Archive => {
                let archive = store
                    .find_present_archive_folder(&account)
                    .map_err(|error| InboxRulesError::Io(format!("查询归档文件夹失败: {error}")))?;
                match archive {
                    Some(target) if target != folder => {
                        let receipt = store
                            .queue_move_receipt(&account, &folder, &uids, &target, now)
                            .map_err(|error| {
                                InboxRulesError::Io(format!("归档回填入队失败: {error}"))
                            })?;
                        if !receipt.queued_uids.is_empty() {
                            queued += receipt.queued_uids.len();
                            affected_accounts_set.insert(account);
                        }
                        unchanged += receipt.unchanged_uids.len();
                    }
                    _ => {
                        archive_unavailable = true;
                        unchanged += uids.len();
                    }
                }
            }
            RuleAction::MoveToFolder { folder: target } => {
                let present = store
                    .is_folder_present(&account, target)
                    .map_err(|error| InboxRulesError::Io(format!("校验目标文件夹失败: {error}")))?;
                if present && target != &folder {
                    let receipt = store
                        .queue_move_receipt(&account, &folder, &uids, target, now)
                        .map_err(|error| {
                            InboxRulesError::Io(format!("移动回填入队失败: {error}"))
                        })?;
                    if !receipt.queued_uids.is_empty() {
                        queued += receipt.queued_uids.len();
                        affected_accounts_set.insert(account);
                    }
                    unchanged += receipt.unchanged_uids.len();
                } else {
                    unchanged += uids.len();
                }
            }
            RuleAction::MuteNotify => unreachable!("handled above"),
        }
    }

    let mut affected_accounts: Vec<String> = affected_accounts_set.into_iter().collect();
    affected_accounts.sort();

    Ok(BackfillApplyResult {
        matched,
        queued,
        unchanged,
        remaining,
        truncated,
        archive_unavailable,
        affected_accounts,
    })
}

// —— 磁盘加载与原子发布 ——

fn load_file(path: &Path) -> Result<(u64, Vec<InboxRule>), String> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok((0, Vec::new())),
        Err(error) => return Err(format!("不可检查: {error}")),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err("类型无效（符号链接或非普通文件）".into());
    }
    crate::plugin_state::check_owned_file(&metadata)?;
    let bytes = std::fs::read(path).map_err(|error| format!("不可读取: {error}"))?;
    if bytes.len() as u64 > MAX_RULES_BYTES {
        return Err(format!("超过 {MAX_RULES_BYTES} 字节上限"));
    }
    let text = String::from_utf8(bytes).map_err(|_| "不是有效的 UTF-8".to_string())?;
    let file: RulesFile = toml::from_str(&text).map_err(|error| format!("解析失败: {error}"))?;
    if file.format_version != FORMAT_VERSION {
        return Err(format!(
            "未来 format_version {}（当前支持 {FORMAT_VERSION}）",
            file.format_version
        ));
    }
    let rules = validate_rules(&file.rules)?;
    Ok((file.revision, rules))
}

fn save_file(path: &Path, revision: u64, rules: &[InboxRule]) -> Result<(), String> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| format!("规则文件路径缺少父目录: {path:?}"))?;
    let file = RulesFile {
        format_version: FORMAT_VERSION,
        revision,
        rules: rules.to_vec(),
    };
    let body = toml::to_string_pretty(&file).map_err(|error| format!("序列化失败: {error}"))?;
    if body.len() as u64 > MAX_RULES_BYTES {
        return Err(format!("序列化后超过 {MAX_RULES_BYTES} 字节上限"));
    }
    let temp = parent.join(format!(
        ".{INBOX_RULES_FILE}.tmp-{}",
        crate::plugin_identity::generate_token()
    ));
    let result = crate::plugin_state::publish_atomically(&temp, path, body.as_bytes());
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::MailMessage;
    use crate::folders::FolderRole;

    fn secure_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn write_rules_file(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join(INBOX_RULES_FILE);
        std::fs::write(&path, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        path
    }

    fn sample_rule(
        id: &str,
        account: Option<&str>,
        match_kind: RuleMatchKind,
        pattern: &str,
        action: RuleAction,
    ) -> InboxRule {
        InboxRule {
            id: id.into(),
            enabled: true,
            account: account.map(str::to_string),
            match_kind,
            pattern: pattern.into(),
            action,
        }
    }

    #[test]
    fn validation_matrix_rejects_invalid_and_normalizes_valid_rules() {
        // 合法发件人规则：去空白并转小写。
        let r = validate_rule(&sample_rule(
            "rule_1",
            None,
            RuleMatchKind::Sender,
            "  Alice@Example.COM ",
            RuleAction::MarkRead,
        ))
        .unwrap();
        assert_eq!(r.pattern, "alice@example.com");

        // 合法域名规则：剥离单个前导 @ 或 . 并转小写。
        let d1 = validate_rule(&sample_rule(
            "d1",
            None,
            RuleMatchKind::Domain,
            "@News.Example.COM",
            RuleAction::Archive,
        ))
        .unwrap();
        assert_eq!(d1.pattern, "news.example.com");
        let d2 = validate_rule(&sample_rule(
            "d2",
            None,
            RuleMatchKind::Domain,
            ".example.org",
            RuleAction::MuteNotify,
        ))
        .unwrap();
        assert_eq!(d2.pattern, "example.org");

        // 拒绝裸 TLD。
        for bad_tld in ["com", "cn", "@com", ".org", "localhost"] {
            assert!(
                validate_rule(&sample_rule(
                    "bad_tld",
                    None,
                    RuleMatchKind::Domain,
                    bad_tld,
                    RuleAction::Archive,
                ))
                .is_err(),
                "must reject bare TLD: {bad_tld}"
            );
        }

        // 拒绝 MoveToFolder 缺少 account。
        assert!(validate_rule(&sample_rule(
            "no_acc",
            None,
            RuleMatchKind::Domain,
            "example.com",
            RuleAction::MoveToFolder {
                folder: "Receipts".into(),
            },
        ))
        .is_err());

        // 拒绝 MoveToFolder 目标为 INBOX（大小写不敏感）。
        for inbox in ["INBOX", "inbox", " InBoX "] {
            assert!(
                validate_rule(&sample_rule(
                    "self_loop",
                    Some("acc"),
                    RuleMatchKind::Domain,
                    "example.com",
                    RuleAction::MoveToFolder {
                        folder: inbox.into(),
                    },
                ))
                .is_err(),
                "must reject INBOX target: {inbox}"
            );
        }

        // 拒绝非法 id / 重复 id / 超过 100 条规则。
        assert!(validate_rule(&sample_rule(
            "bad id!",
            None,
            RuleMatchKind::SubjectContains,
            "hello",
            RuleAction::MuteNotify,
        ))
        .is_err());
        assert!(validate_rule(&sample_rule(
            "",
            None,
            RuleMatchKind::SubjectContains,
            "hello",
            RuleAction::MuteNotify,
        ))
        .is_err());
        assert!(validate_rule(&sample_rule(
            "ctrl",
            None,
            RuleMatchKind::SubjectContains,
            "hello\nworld",
            RuleAction::MuteNotify,
        ))
        .is_err());

        let dup = vec![
            sample_rule(
                "same",
                None,
                RuleMatchKind::SubjectContains,
                "a",
                RuleAction::MarkRead,
            ),
            sample_rule(
                "same",
                None,
                RuleMatchKind::SubjectContains,
                "b",
                RuleAction::Archive,
            ),
        ];
        assert!(validate_rules(&dup).is_err());

        let too_many: Vec<InboxRule> = (0..=MAX_INBOX_RULES)
            .map(|i| {
                sample_rule(
                    &format!("r_{i}"),
                    None,
                    RuleMatchKind::SubjectContains,
                    "promo",
                    RuleAction::MuteNotify,
                )
            })
            .collect();
        assert!(validate_rules(&too_many).is_err());
    }

    #[test]
    fn spoof_resistant_sender_and_subdomain_matching() {
        let sender_rule = sample_rule(
            "boss",
            None,
            RuleMatchKind::Sender,
            "boss@corp.com",
            RuleAction::MuteNotify,
        );
        let domain_rule = sample_rule(
            "corp",
            None,
            RuleMatchKind::Domain,
            "corp.com",
            RuleAction::Archive,
        );

        // 显示名伪造绝不能命中！
        let spoofed = "\"boss@corp.com\" <spam@evil.test>";
        assert!(!matches_rule(&sender_rule, "acc", spoofed, "hi"));
        assert!(!matches_rule(&domain_rule, "acc", spoofed, "hi"));

        // 真实地址精确命中 & 子域命中，但相似后缀不误伤。
        assert!(matches_rule(
            &sender_rule,
            "acc",
            "\"Big Boss\" <BOSS@CORP.COM>",
            "hi"
        ));
        assert!(matches_rule(
            &domain_rule,
            "acc",
            "Alert <no-reply@mail.corp.com>",
            "hi"
        ));
        assert!(matches_rule(&domain_rule, "acc", "info@corp.com", "hi"));
        assert!(!matches_rule(
            &domain_rule,
            "acc",
            "phish@evilcorp.com",
            "hi"
        ));
    }

    #[test]
    fn first_match_wins_and_respects_enabled_and_account_scope() {
        let svc = InboxRulesService::ephemeral();
        svc.set_rules(
            vec![
                InboxRule {
                    id: "disabled".into(),
                    enabled: false,
                    account: None,
                    match_kind: RuleMatchKind::Domain,
                    pattern: "example.com".into(),
                    action: RuleAction::Archive,
                },
                sample_rule(
                    "work_only",
                    Some("work"),
                    RuleMatchKind::Domain,
                    "example.com",
                    RuleAction::MoveToFolder {
                        folder: "Alerts".into(),
                    },
                ),
                sample_rule(
                    "global_mark_read",
                    None,
                    RuleMatchKind::Domain,
                    "example.com",
                    RuleAction::MarkRead,
                ),
                sample_rule(
                    "subject_fallback",
                    None,
                    RuleMatchKind::SubjectContains,
                    "weekly",
                    RuleAction::MuteNotify,
                ),
            ],
            Some(0),
        )
        .unwrap();

        assert_eq!(
            svc.match_first("work", "bot@sub.example.com", "Weekly Report"),
            Some(RuleAction::MoveToFolder {
                folder: "Alerts".into()
            })
        );
        assert_eq!(
            svc.match_first("personal", "bot@sub.example.com", "Weekly Report"),
            Some(RuleAction::MarkRead)
        );
        assert_eq!(
            svc.match_first("personal", "other@elsewhere.org", "WEEKLY Digest"),
            Some(RuleAction::MuteNotify)
        );
        assert_eq!(svc.match_first("personal", "other@elsewhere.org", "Hello"), None);
    }

    #[test]
    fn revision_conflict_and_atomic_disk_roundtrip() {
        let dir = secure_dir();
        let path = dir.path().join(INBOX_RULES_FILE);
        let svc = InboxRulesService::open(path.clone());
        assert!(svc.is_ready());
        assert!(svc.is_persisted());
        assert_eq!(svc.snapshot().revision, 0);
        assert!(!path.exists(), "未写入前不制造状态文件");

        let rules = vec![sample_rule(
            "r1",
            None,
            RuleMatchKind::SubjectContains,
            "newsletter",
            RuleAction::Archive,
        )];
        // 错 revision 拒绝。
        assert_eq!(
            svc.set_rules(rules.clone(), Some(5)),
            Err(InboxRulesError::Conflict {
                current_revision: 0
            })
        );
        assert!(!path.exists());

        let snap = svc.set_rules(rules.clone(), Some(0)).unwrap();
        assert_eq!(snap.revision, 1);
        assert_eq!(snap.rules, rules);
        assert!(path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt as _;
            let mode = std::fs::symlink_metadata(&path).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // 重载保持一致。
        let reopened = InboxRulesService::open(path);
        assert!(reopened.is_ready());
        assert_eq!(reopened.snapshot(), snap);
    }

    #[test]
    fn fail_closed_on_future_version_corrupt_perms_or_symlink_without_overwriting() {
        // 1. 未来 format_version
        let dir = secure_dir();
        let path = write_rules_file(dir.path(), "format_version = 99\nrevision = 3\n");
        let svc = InboxRulesService::open(path.clone());
        assert!(!svc.is_ready());
        assert!(!svc.is_persisted());
        assert!(svc.snapshot().rules.is_empty());
        assert!(matches!(
            svc.set_rules(Vec::new(), None),
            Err(InboxRulesError::Unavailable(_))
        ));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "format_version = 99\nrevision = 3\n",
            "停摆绝不覆盖磁盘文件"
        );

        // 2. 未知字段（deny_unknown_fields）
        let dir2 = secure_dir();
        let path2 = write_rules_file(
            dir2.path(),
            "format_version = 1\nrevision = 1\nextra_field = true\n",
        );
        assert!(!InboxRulesService::open(path2).is_ready());

        // 3. 权限过宽 & 符号链接（Unix）
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let dir3 = secure_dir();
            let path3 = write_rules_file(dir3.path(), "format_version = 1\nrevision = 0\n");
            std::fs::set_permissions(&path3, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(!InboxRulesService::open(path3).is_ready());

            let dir4 = secure_dir();
            let target = dir4.path().join("real.toml");
            std::fs::write(&target, "format_version = 1\nrevision = 0\n").unwrap();
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
            let link = dir4.path().join(INBOX_RULES_FILE);
            std::os::unix::fs::symlink(&target, &link).unwrap();
            assert!(!InboxRulesService::open(link).is_ready());
        }
    }

    #[test]
    fn backfill_scans_inbox_only_and_enforces_500_cap() {
        let store = Store::open("").unwrap();
        store
            .upsert_folder("acc", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        store
            .upsert_folder("acc", "Archive", "Archive", Some(FolderRole::Archive))
            .unwrap();
        store
            .upsert_folder("acc", "Sent", "Sent", Some(FolderRole::Sent))
            .unwrap();

        // 505 封收件箱匹配邮件（sort_at 递增，验证按最新 500 封优先处理）+ 1 封 Sent 匹配 + 1 封伪造显示名。
        for i in 1..=505u64 {
            store
                .insert_message(&MailMessage {
                    account: "acc".into(),
                    folder: "INBOX".into(),
                    uid: i.to_string(),
                    sender: "Promo <deals@shop.test>".into(),
                    subject: format!("Offer #{i}"),
                    received_at: 1_700_000_000 + i,
                    sort_at: 1_700_000_000 + i,
                    ..Default::default()
                })
                .unwrap();
        }
        // Sent 里的匹配邮件绝不被回填扫描。
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "Sent".into(),
                uid: "9001".into(),
                sender: "deals@shop.test".into(),
                subject: "Sent copy".into(),
                received_at: 1_700_010_000,
                sort_at: 1_700_010_000,
                ..Default::default()
            })
            .unwrap();
        // 显示名伪造绝不被回填扫描命中。
        store
            .insert_message(&MailMessage {
                account: "acc".into(),
                folder: "INBOX".into(),
                uid: "9002".into(),
                sender: "\"deals@shop.test\" <spoof@other.test>".into(),
                subject: "Spoof".into(),
                received_at: 1_700_010_001,
                sort_at: 1_700_010_001,
                ..Default::default()
            })
            .unwrap();

        let rule = sample_rule(
            "archive_shop",
            Some("acc"),
            RuleMatchKind::Domain,
            "shop.test",
            RuleAction::Archive,
        );
        let preview = preview_backfill(&store, &rule).unwrap();
        assert_eq!(preview.matched, 505);
        assert_eq!(preview.cap, MAX_BACKFILL_BATCH);
        assert!(preview.truncated);

        let first = apply_backfill(&store, &rule, 1_700_020_000).unwrap();
        assert_eq!(first.matched, 505);
        assert_eq!(first.queued, 500);
        assert_eq!(first.unchanged, 0);
        assert_eq!(first.remaining, 5);
        assert!(first.truncated);
        assert!(!first.archive_unavailable);
        assert_eq!(first.affected_accounts, vec!["acc"]);

        // 第二批处理剩余 5 封（UID 1..=5），不再截断。
        let second = apply_backfill(&store, &rule, 1_700_020_001).unwrap();
        assert_eq!(second.matched, 5);
        assert_eq!(second.queued, 5);
        assert_eq!(second.remaining, 0);
        assert!(!second.truncated);

        // MuteNotify 永远 0 回填。
        let mute_rule = sample_rule(
            "mute_shop",
            Some("acc"),
            RuleMatchKind::Domain,
            "shop.test",
            RuleAction::MuteNotify,
        );
        let mp = preview_backfill(&store, &mute_rule).unwrap();
        assert_eq!(mp.matched, 0);
        assert!(!mp.truncated);
    }

    #[test]
    fn backfill_mark_read_skips_seen_and_archive_without_folder_degrades_safely() {
        let store = Store::open("").unwrap();
        store
            .upsert_folder("no_arch", "INBOX", "INBOX", Some(FolderRole::Inbox))
            .unwrap();
        // 已读 1 封、未读 1 封。
        store
            .insert_message(&MailMessage {
                account: "no_arch".into(),
                folder: "INBOX".into(),
                uid: "1".into(),
                sender: "news@digest.test".into(),
                subject: "Already read".into(),
                seen: true,
                received_at: 1_700_000_001,
                sort_at: 1_700_000_001,
                ..Default::default()
            })
            .unwrap();
        store
            .insert_message(&MailMessage {
                account: "no_arch".into(),
                folder: "INBOX".into(),
                uid: "2".into(),
                sender: "news@digest.test".into(),
                subject: "Unread".into(),
                seen: false,
                received_at: 1_700_000_002,
                sort_at: 1_700_000_002,
                ..Default::default()
            })
            .unwrap();

        let mark_rule = sample_rule(
            "mr",
            Some("no_arch"),
            RuleMatchKind::Domain,
            "digest.test",
            RuleAction::MarkRead,
        );
        assert_eq!(preview_backfill(&store, &mark_rule).unwrap().matched, 1);
        let mr = apply_backfill(&store, &mark_rule, 1_700_000_100).unwrap();
        assert_eq!(mr.matched, 1);
        assert_eq!(mr.queued, 1);
        assert!(!mr.archive_unavailable);

        // 缺少归档文件夹：不入队、不造文件夹、显式报告 archive_unavailable。
        let arch_rule = sample_rule(
            "arch",
            Some("no_arch"),
            RuleMatchKind::Domain,
            "digest.test",
            RuleAction::Archive,
        );
        let ar = apply_backfill(&store, &arch_rule, 1_700_000_200).unwrap();
        assert_eq!(ar.matched, 2);
        assert_eq!(ar.queued, 0);
        assert_eq!(ar.unchanged, 2);
        assert!(ar.archive_unavailable);
        assert!(ar.affected_accounts.is_empty());
        assert!(store.find_present_archive_folder("no_arch").unwrap().is_none());

        // MoveToFolder 目标文件夹不存在：跳过且不入队注定失败的 pending_ops。
        let move_rule = sample_rule(
            "mv",
            Some("no_arch"),
            RuleMatchKind::Domain,
            "digest.test",
            RuleAction::MoveToFolder {
                folder: "DeletedFolder".into(),
            },
        );
        let mv = apply_backfill(&store, &move_rule, 1_700_000_300).unwrap();
        assert_eq!(mv.matched, 2);
        assert_eq!(mv.queued, 0);
        assert_eq!(mv.unchanged, 2);
        assert!(mv.affected_accounts.is_empty());
    }
}
